// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Measure the retained physical plan before execution or EXPLAIN rendering.
use super::CompiledQuery;
use crate::rows::BindingId;
use catalog_types::Oid;
use physical_plan::{
    AggregateExpr, GatherMode, IndexSearch, Inner, JoinMethod, KeyArgument, Operator,
    PhysicalPlan, PrimaryScan, ProbeKind, Projection, ProjectionItem, RowBound, ScalarOutput,
    ScalarProbe, ScanAccess, SubqueryTest, Transition, TransitionPhase, TupleSearch, WindowInput,
    WindowValue,
};
use physical_expr::{ExpressionGroup, PhysicalExpr, WorkspaceLayout};
use sql_types::{RowLayout, SqlType};
use std::collections::HashSet;
use std::sync::Arc;

/// Estimate the retained plan's inline storage and owned buffers. Used counts live
/// elements and allocated includes spare capacity. Opaque scalar data uses
/// the existing conservative retained-byte charge for both, with shared
/// expression subtrees counted once. Excludes planner scratch space, allocator
/// overhead, catalog caches, and rows supplied by execution.
#[derive(Default, Clone, Copy)]
pub(crate) struct PlanningMemory {
    pub used_bytes: usize,
    pub allocated_bytes: usize,
}

impl std::ops::AddAssign for PlanningMemory {
    fn add_assign(&mut self, other: Self) {
        self.used_bytes += other.used_bytes;
        self.allocated_bytes += other.allocated_bytes;
    }
}

type Node = Operator<BindingId, Oid>;

#[derive(Default)]
pub(crate) struct PlanStorage<'a> {
    pub(crate) totals: PlanningMemory,
    // Every referenced Arc stays alive throughout this traversal.
    shared: HashSet<*const ()>,
    pending: Vec<&'a Node>,
}

impl CompiledQuery<BindingId, Oid> {
    pub(crate) fn planning_memory(&self) -> PlanningMemory {
        let mut storage = PlanStorage::default();
        storage.fixed(size_of_val(self));
        storage.fixed(self.parameter_types.len() * size_of::<(usize, SqlType)>());
        for column in storage.vector(&self.columns) {
            storage.vector(&column.schema);
            storage.vector(&column.table);
            storage.vector(&column.original_table);
            storage.vector(&column.name);
            storage.vector(&column.original_name);
        }
        storage.plan(&self.plan);
        if let Some(ctes) = &self.retained_ctes {
            for (_, plan) in storage.vector(ctes) {
                storage.plan(plan);
            }
        }
        while let Some(node) = storage.pending.pop() {
            storage.node(node);
        }
        storage.totals
    }
}

impl<'a> PlanStorage<'a> {
    pub(crate) fn fixed(&mut self, bytes: usize) {
        self.totals.used_bytes += bytes;
        self.totals.allocated_bytes += bytes;
    }

    pub(crate) fn vector<'b, T>(&mut self, items: &'b Vec<T>) -> &'b [T] {
        self.totals.used_bytes += size_of_val(items.as_slice());
        self.totals.allocated_bytes += items.capacity() * size_of::<T>();
        items
    }

    fn layout(&mut self, layout: &RowLayout) {
        self.totals.used_bytes += size_of_val(layout.columns());
        self.totals.allocated_bytes += layout.heap_bytes();
    }

    fn shared<T>(&mut self, value: &Arc<T>) -> bool {
        let first = self.shared.insert(Arc::as_ptr(value).cast());
        if first {
            self.fixed(size_of::<T>());
        }
        first
    }

    fn shared_layout(&mut self, layout: &Arc<RowLayout>) {
        if self.shared(layout) {
            self.layout(layout);
        }
    }

    pub(crate) fn expression(&mut self, expr: &PhysicalExpr) {
        let bytes = expr
            .retained_bytes_if(&mut |child| self.shared.insert(std::ptr::from_ref(child).cast()));
        self.fixed(bytes);
    }

    pub(crate) fn expressions(&mut self, expressions: &Vec<Arc<PhysicalExpr>>) {
        for expr in self.vector(expressions) {
            self.expression(expr);
        }
    }

    pub(crate) fn workspace_layout(&mut self, layout: &WorkspaceLayout) {
        let (used, allocated) = layout.heap_usage();
        self.totals.used_bytes += used;
        self.totals.allocated_bytes += allocated;
    }

    pub(crate) fn expression_group(&mut self, group: &ExpressionGroup) {
        let (used, allocated) = group.heap_usage();
        self.totals.used_bytes += used;
        self.totals.allocated_bytes += allocated;
        for expr in group {
            self.expression(expr);
        }
    }

    // Each container accounts for its inline elements, including the root
    // node of any embedded plan. Only boxed children need a separate charge.
    fn plan(&mut self, plan: &'a PhysicalPlan<BindingId, Oid>) {
        self.layout(&plan.output);
        self.pending.push(&plan.root);
    }

    fn boxed_node(&mut self, node: &'a Node) {
        self.fixed(size_of_val(node));
        self.pending.push(node);
    }

    fn inner(&mut self, inner: &'a Inner<BindingId, Oid>) {
        if let Inner::Query(plan) = inner {
            self.fixed(size_of_val(plan.as_ref()));
            self.plan(plan);
        }
    }

    fn probes(&mut self, probes: &'a Vec<ScalarProbe<BindingId, Oid>>) {
        for probe in self.vector(probes) {
            self.pending.push(&probe.input);
            match &probe.kind {
                ProbeKind::Scalar(ScalarOutput::Layout(layout))
                | ProbeKind::Exists(Some(layout)) => self.layout(layout),
                ProbeKind::Row(types) => {
                    self.vector(types);
                }
                ProbeKind::RowTest {
                    comparison, output, ..
                } => {
                    self.expression(comparison);
                    if let Some(layout) = output {
                        self.fixed(size_of_val(layout.as_ref()));
                        self.layout(layout);
                    }
                }
                ProbeKind::IntegerLookup { key, .. } => self.expression(key),
                _ => {}
            }
        }
    }

    fn node(&mut self, node: &'a Node) {
        use Operator::*;
        if let Some(child) = node.unary_input() {
            self.boxed_node(child);
        }
        match node {
            OneRow | BindOuter { .. } | ScalarSubquery { .. } | Limit { .. } | Images { .. } => {}
            Scan { access, .. } => self.scan(access),
            Filter { predicates, .. } => self.expression_group(predicates),
            ProjectSet { targets, .. } => self.expressions(targets),
            Projection { expressions, .. } => self.projection(expressions),
            ValueRows { children } | Append { children } => {
                let children = self.vector(children);
                self.pending.extend(children);
            }
            Values { rows } => {
                for row in self.vector(rows) {
                    self.expression_group(row);
                }
            }
            FunctionScan { functions, .. } => {
                for function in self.vector(functions) {
                    self.expression(&function.expression);
                }
            }
            Sample { percent, seed, .. } => {
                self.expression(percent);
                if let Some(seed) = seed {
                    self.expression(seed);
                }
            }
            Recursive {
                predicates,
                expressions,
                traversal,
                ..
            } => {
                self.expressions(predicates);
                self.expressions(expressions);
                if let Some(traversal) = traversal {
                    self.fixed(size_of_val(traversal.as_ref()));
                    if let Some((key, _)) = &traversal.search {
                        self.fixed(key.heap_bytes());
                    }
                    if let Some(cycle) = &traversal.cycle {
                        self.fixed(cycle.key.heap_bytes());
                        self.fixed(cycle.marked.retained_payload_bytes());
                        self.fixed(cycle.unmarked.retained_payload_bytes());
                    }
                }
            }
            Gather {
                splits, keys, mode, ..
            } => {
                self.vector(splits);
                self.vector(keys);
                if let GatherMode::Partitions { owners, .. } = mode {
                    self.vector(owners);
                }
            }
            LockRows { marks, .. } => self.fixed(size_of_val(marks.as_ref())),
            Page {
                count,
                offset,
                ties,
                ..
            } => {
                for bound in std::iter::once(count).chain(offset) {
                    if let RowBound::Expression(expr) = bound {
                        self.expression(expr);
                    }
                }
                if let Some((layout, keys)) = ties {
                    self.shared_layout(layout);
                    self.vector(keys);
                }
            }
            MergeAppend {
                input_layout, keys, ..
            }
            | Sort {
                input_layout, keys, ..
            }
            | SetOp {
                input_layout, keys, ..
            }
            | Distinct {
                input_layout, keys, ..
            } => {
                if let MergeAppend { children, .. } = node {
                    self.fixed(size_of_val(children.as_ref()));
                    self.pending.extend(children.iter());
                }
                self.shared_layout(input_layout);
                self.vector(keys);
            }
            ScalarApply { outer, probes } => {
                self.boxed_node(outer);
                self.probes(probes);
            }
            SubqueryFilter {
                outer,
                inner,
                predicates,
                test,
                ..
            } => {
                self.boxed_node(outer);
                self.inner(inner);
                self.expression_group(predicates);
                match test {
                    SubqueryTest::Exists { local, .. } => {
                        self.vector(local);
                    }
                    SubqueryTest::Quantified {
                        comparison,
                        text,
                        numeric_probe,
                        ..
                    } => {
                        self.expression(comparison);
                        if let Some((expr, _)) = numeric_probe {
                            self.expression(expr);
                        }
                        if let Some(text) = text {
                            for (expr, _) in self.vector(&text.keys) {
                                self.expression(expr);
                            }
                        }
                    }
                }
            }
            Join {
                outer,
                inner,
                method,
                condition,
            } => {
                self.boxed_node(outer);
                self.inner(inner);
                self.probes(&condition.on_probes);
                self.expression_group(&condition.predicates);
                self.join_keys(method);
            }
            IndexNestedLoopJoin(join) => {
                self.boxed_node(&join.outer);
                self.probes(&join.condition.on_probes);
                self.expression_group(&join.condition.predicates);
            }
            Aggregate {
                input_layout,
                keys,
                sets,
                expressions,
                ..
            } => {
                self.shared_layout(input_layout);
                self.vector(keys);
                for set in self.vector(sets) {
                    self.vector(&set.order);
                }
                self.aggregates(expressions);
            }
            WindowAggregates {
                input_layout,
                partition,
                peers,
                conditions,
                ..
            }
            | WindowRows {
                input_layout,
                partition,
                peers,
                conditions,
                ..
            } => {
                self.shared_layout(input_layout);
                self.vector(partition);
                self.vector(peers);
                self.vector(&conditions.stop);
                self.vector(&conditions.recheck);
                if let WindowAggregates {
                    expressions,
                    outputs,
                    ..
                } = node
                {
                    self.vector(outputs);
                    self.aggregates(expressions);
                } else if let WindowRows { outputs, frame, .. } = node {
                    for (_, output) in self.vector(outputs) {
                        self.window_value(output);
                    }
                    if let Some(frame) = frame {
                        self.fixed(size_of_val(frame.as_ref()));
                        self.vector(&frame.outputs);
                        self.aggregates(&frame.expressions);
                    }
                }
            }
        }
    }

    fn window_value(&mut self, output: &WindowValue) {
        let (value, default) = match output {
            WindowValue::First(value) | WindowValue::Last(value) | WindowValue::Nth(value, _) => {
                (value, None)
            }
            WindowValue::Offset { value, default, .. } => (value, default.as_ref()),
            _ => return,
        };
        for input in std::iter::once(value).chain(default) {
            if let WindowInput::Deferred { expression, .. } = input {
                self.expression(expression);
            }
        }
    }

    fn projection(&mut self, projection: &Projection) {
        if let Projection::Expressions { items, layout, .. } = projection {
            self.workspace_layout(layout);
            for item in self.vector(items) {
                match item {
                    ProjectionItem::Compute { expr, .. } => self.expression(expr),
                    ProjectionItem::Constant(value) => self.fixed(value.retained_payload_bytes()),
                    ProjectionItem::Forward(_) => {}
                }
            }
        }
    }

    fn join_keys(&mut self, method: &JoinMethod) {
        use JoinMethod::*;
        match method {
            PartitionLoop { ranges, .. } => {
                self.vector(ranges);
            }
            ParameterizedHash { inner, .. } => self.expression(inner),
            Hash { outer, .. } => {
                self.vector(outer);
            }
            HashPairs { keys, .. }
            | Merge { keys }
            | MergeDescending { keys }
            | MergeFromRight { keys }
            | HashRightSemi { keys, .. } => {
                self.vector(keys);
            }
            OrderedFull { keys, descending } => {
                self.vector(keys);
                self.vector(descending);
            }
            MergeUsing { left, right } => {
                self.vector(left);
                self.vector(right);
            }
            RecordMerge { fields, .. } => {
                self.vector(fields);
            }
            NestedLoop { .. } | RecordHash { .. } | ConstantFull { .. }
            | CountedHash { .. } | MergeRightAnti { .. } => {}
        }
    }

    fn aggregates(&mut self, expressions: &Vec<AggregateExpr>) {
        for expr in self.vector(expressions) {
            let mut current = expr;
            while let AggregateExpr::Ordered {
                call, keys, layout, ..
            } = current
            {
                self.fixed(size_of_val(call.as_ref()));
                self.vector(keys);
                self.layout(layout);
                current = call;
            }
            match current {
                AggregateExpr::Grouping(slots) => {
                    self.vector(slots);
                }
                AggregateExpr::ArrayAgg { order, .. } => {
                    self.vector(order);
                }
                AggregateExpr::User { order, program, .. } => {
                    self.vector(order);
                    self.transition(program);
                }
                AggregateExpr::SharedFinal { program, .. }
                | AggregateExpr::Extremum {
                    phase: TransitionPhase::Splittable(program),
                    ..
                } => self.transition(program),
                AggregateExpr::OrderedSet(call) => {
                    self.fixed(size_of_val(call.as_ref()));
                    self.expressions(&call.direct);
                    self.vector(&call.group_slots);
                    self.vector(&call.order);
                }
                _ => {}
            }
        }
    }

    fn transition(&mut self, mut program: &Arc<Transition>) {
        while self.shared(program) {
            self.fixed(program.initial.retained_payload_bytes());
            self.expression(&program.step);
            if let Some(expr) = &program.inverse {
                self.expression(expr);
            }
            if let Some(expr) = &program.finish {
                self.expression(expr);
            }
            let TransitionPhase::Splittable(next) = &program.phase else {
                break;
            };
            program = next;
        }
    }

    fn tuple(&mut self, search: &TupleSearch) {
        for value in self.vector(&search.bound) {
            self.fixed(value.retained_payload_bytes());
        }
    }

    fn scan(&mut self, access: &ScanAccess<Oid>) {
        match access {
            ScanAccess::Table(PrimaryScan::Serial(_)) => {}
            ScanAccess::Table(PrimaryScan::Point(keys)) => {
                for key in self.vector(keys) {
                    if let KeyArgument::Value(value) = key {
                        self.fixed(value.retained_payload_bytes());
                    }
                }
            }
            ScanAccess::Table(PrimaryScan::ParallelRanges(ranges)) => {
                self.fixed(size_of_val(ranges.as_ref()))
            }
            ScanAccess::Secondary { key, .. } => match key {
                IndexSearch::Endpoint(endpoint) => {
                    self.vector(&endpoint.prefix);
                }
                IndexSearch::OuterAny(slots)
                | IndexSearch::OuterCoalesce(slots)
                | IndexSearch::OuterBitmapKeys(slots)
                | IndexSearch::OuterTuple { slots, .. } => {
                    self.vector(slots);
                }
                IndexSearch::Point(value) => self.fixed(value.retained_payload_bytes()),
                IndexSearch::Tuple(search) => self.tuple(search),
                _ => {}
            },
            ScanAccess::BitmapOr(paths) => {
                for (_, search) in self.vector(paths) {
                    self.tuple(search);
                }
            }
            ScanAccess::BitmapProbes { paths, .. } => {
                for (_, expr) in self.vector(paths) {
                    self.expression(expr);
                }
            }
            ScanAccess::Fulltext(search) => {
                self.vector(&search.index_name);
                self.fixed(size_of_val(search.search.as_ref()));
            }
            ScanAccess::Ann(search) => {
                self.vector(&search.index_name);
                self.fixed(size_of_val(search.vector.as_ref()));
            }
        }
    }
}
