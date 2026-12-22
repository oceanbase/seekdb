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

//! Describe a complete supported tree before execution. Slots are consumed
//! bottom-up, while the physical plan remains borrowed for measurement.
mod expressions;
mod format;

use super::Access;
use crate::{rows::BindingId, session::ReadPlan};
use executor::plan::{
    AggregateExpr, Inner, InnerReuse, JoinMethod, JoinOutput, PhysicalNode, PrimaryKeySelection,
    PrimaryScan, ScanAccess,
};
use expressions::{Relation, Slots};

type Node = PhysicalNode<BindingId, catalog::Oid>;

#[derive(Default)]
pub(super) struct Origins(Vec<Relation>);

impl Origins {
    pub fn capture(&mut self, scan: &codegen::ScanTable<BindingId>) {
        if self.0.iter().any(|r| r.id == scan.handle) {
            return;
        }
        if let Some(mut relation) = Relation::capture(scan) {
            // Flattening a subquery may expose the same range name twice.
            // The display name belongs to the binding, including its slots.
            let mut suffix = 0;
            let alias = &relation.alias;
            let mut name = alias.clone();
            while self.0.iter().any(|r| r.alias == name) {
                suffix += 1;
                name = format!("{alias}_{suffix}");
            }
            relation.alias = name;
            self.0.push(relation);
        }
    }
}

enum Operator<'a> {
    Scan(&'a Relation, &'a str),
    Result,
    Limit,
    Aggregate {
        hashed: bool,
        groups: Vec<String>,
    },
    Hash,
    Join {
        kind: &'static str,
        keys: Vec<String>,
        residual: Vec<String>,
        unique: bool,
    },
}

#[derive(Clone, Copy)]
enum Source<'a> {
    Node(&'a Node),
    InnerBuild(&'a Node),
    Unavailable,
}

#[derive(Clone, Copy)]
struct Id(usize);

#[derive(Clone, Copy)]
enum Runtime {
    NotRequested,
    Unavailable,
    NeverExecuted,
    Measured {
        rows: f64,
        loops: u64,
        removed: Option<f64>,
    },
}

impl Runtime {
    fn measured(rows: u64, loops: u64, removed: Option<u64>) -> Self {
        if loops == 0 {
            return Self::Unavailable;
        }
        let average = |n: u64| n as f64 / loops as f64;
        Self::Measured {
            rows: average(rows),
            loops,
            removed: removed.map(average),
        }
    }
}

struct Step<'a> {
    op: Operator<'a>,
    source: Source<'a>,
    children: Vec<Id>,
    filter: Vec<String>,
    filtered_by: Option<&'a Node>,
    output: Vec<String>,
    runtime: Runtime,
    fallbacks: u64,
}

pub(super) struct Description<'a> {
    steps: Vec<Step<'a>>,
    verbose: bool,
}

// A display step may absorb a forwarding projection or a scan filter.
// Keep the actual input width even when a hidden slot has no public name.
struct Input {
    id: Id,
    slots: Slots,
}

enum Task<'a> {
    Visit(&'a Node),
    Table(&'a BindingId, Source<'a>),
    Finish(&'a Node),
}

impl<'a> Description<'a> {
    // Every supported explicit node is instrumented by instantiate.
    // Implicit operations must provide their own evidence of execution.
    pub fn attach(&mut self, metrics: &executor::PlanMetrics) {
        for step in &mut self.steps {
            step.runtime = match step.source {
                Source::Unavailable => Runtime::Unavailable,
                Source::InnerBuild(owner) => match metrics.get(owner) {
                    None => Runtime::NeverExecuted,
                    Some(s) => match s.hash {
                        Some(h) if h.fallbacks == 0 => {
                            Runtime::measured(h.build_rows, h.attempts, None)
                        }
                        // Partial build reads do not cover subsequent rescans.
                        _ => Runtime::Unavailable,
                    },
                },
                Source::Node(node) => {
                    if matches!(step.op, Operator::Join { .. }) {
                        step.fallbacks = metrics
                            .get(node)
                            .and_then(|s| s.hash)
                            .map_or(0, |h| h.fallbacks);
                    }
                    match metrics.get(step.filtered_by.unwrap_or(node)) {
                        Some(s) => Runtime::measured(s.rows, s.loops, s.rows_removed),
                        None => Runtime::NeverExecuted,
                    }
                }
            };
        }
    }

    fn push(
        &mut self,
        op: Operator<'a>,
        source: Source<'a>,
        children: Vec<Id>,
        slots: Slots,
    ) -> Input {
        let id = Id(self.steps.len());
        self.steps.push(Step {
            op,
            source,
            children,
            filter: Vec::new(),
            filtered_by: None,
            output: Vec::new(),
            runtime: Runtime::NotRequested,
            fallbacks: 0,
        });
        Input { id, slots }
    }

    pub fn build(
        access: &Access<'_>,
        plan: &'a ReadPlan,
        origins: &'a Origins,
        verbose: bool,
    ) -> Option<Self> {
        if plan.retained_ctes.is_some() || plan.expanded || origins.0.is_empty() {
            return None;
        }
        let mut result = Self {
            steps: Vec::new(),
            verbose,
        };
        let mut todo = vec![Task::Visit(plan.root())];
        let mut inputs = Vec::new();
        use PhysicalNode::*;
        while let Some(task) = todo.pop() {
            // Bound the first slice, including expansion into JSON and
            // repeated expression labels. Larger trees keep the old path.
            if todo.len() > 64 || result.steps.len() > 128 {
                return None;
            }
            match task {
                Task::Table(id, source) => inputs.push(result.scan(access, origins, id, source)?),
                Task::Visit(node) => match node {
                    Scan {
                        table,
                        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
                    } => todo.push(Task::Table(table, Source::Node(node))),
                    Projection { input, .. }
                    | Filter { input, .. }
                    | Aggregate { input, .. }
                    | Limit { input, .. } => {
                        todo.push(Task::Finish(node));
                        todo.push(Task::Visit(input));
                    }
                    Join {
                        outer,
                        inner,
                        method: JoinMethod::Hash { .. } | JoinMethod::HashPairs { .. },
                        condition,
                    } if !condition.lateral
                        && condition.parent_width == 0
                        && condition.on_probes.is_empty()
                        && condition.reuse == InnerReuse::Scan =>
                    {
                        todo.push(Task::Finish(node));
                        todo.push(match inner {
                            Inner::Query(query) => Task::Visit(&query.root),
                            Inner::Table(id) => Task::Table(
                                id,
                                if matches!(
                                    node,
                                    Join {
                                        method: JoinMethod::Hash { .. },
                                        ..
                                    }
                                ) {
                                    Source::InnerBuild(node)
                                } else {
                                    Source::Unavailable
                                },
                            ),
                        });
                        todo.push(Task::Visit(outer));
                    }
                    Scan { .. }
                    | Join { .. }
                    | Gather { .. }
                    | Recursive { .. }
                    | Sample { .. }
                    | BindOuter { .. }
                    | FunctionScan { .. }
                    | ValueRows { .. }
                    | Append { .. }
                    | MergeAppend { .. }
                    | OneRow
                    | Values { .. }
                    | Images { .. }
                    | ScalarApply { .. }
                    | ScalarSubquery { .. }
                    | ProjectSet { .. }
                    | Sort { .. }
                    | SetOp { .. }
                    | Distinct { .. }
                    | WindowAggregates { .. }
                    | WindowRows { .. }
                    | LockRows { .. }
                    | Page { .. }
                    | SubqueryFilter { .. }
                    | IndexNestedLoopJoin(_) => return None,
                },
                Task::Finish(node) => {
                    let input = inputs.pop()?;
                    let output = if matches!(node, Join { .. }) {
                        result.join(access, node, inputs.pop()?, input)?
                    } else {
                        result.unary(node, input)?
                    };
                    inputs.push(output);
                }
            }
        }
        let [root] = inputs.as_slice() else {
            return None;
        };
        if root.slots.len() != plan.columns().len() || root.slots.iter().any(Option::is_none) {
            return None;
        }
        Some(result)
    }

    fn scan(
        &mut self,
        access: &Access<'_>,
        origins: &'a Origins,
        id: &BindingId,
        source: Source<'a>,
    ) -> Option<Input> {
        let relation = origins.0.iter().find(|r| r.id == *id)?;
        let binding = access.binding(id).ok()?;
        let table = &binding.table;
        // The scan renderer needs a physical input. If constraints or a
        // constant filter removed it, let the empty-plan renderer describe it.
        if binding.leaves().next().is_none()
            || table.is_partitioned()
            || table.has_descendants()
            || table.has_row_security()
            || table.name != relation.name
        {
            return None;
        }
        let slots = relation.slots(self.verbose || origins.0.len() > 1);
        let schema = if table.is_temporary() {
            "pg_temp"
        } else {
            relation.schema.as_str()
        };
        let input = self.push(Operator::Scan(relation, schema), source, vec![], slots);
        if self.verbose {
            let output = if origins.0.len() == 1 {
                &relation.columns
            } else {
                &input.slots
            };
            // A projection can be authorized for a subset of a table.
            // Do not expand it to all columns under VERBOSE.
            let columns = relation
                .ids
                .iter()
                .zip(output)
                .filter_map(|(&id, label)| label.as_ref().map(|_| id))
                .collect::<Vec<_>>();
            if access
                .resolver()
                .ok()?
                .can_read_columns(id.version.oid, &columns)
                .ok()?
            {
                self.steps[input.id.0].output = output.iter().flatten().cloned().collect();
            }
        }
        Some(input)
    }

    fn unary(&mut self, node: &'a Node, input: Input) -> Option<Input> {
        use PhysicalNode::*;
        let verbose = self.verbose;
        Some(match node {
            Projection { expressions, .. } => {
                let (slots, computed) = expressions::project(expressions, input.slots)?;
                let out = if computed {
                    self.push(Operator::Result, Source::Node(node), vec![input.id], slots)
                } else {
                    Input {
                        id: input.id,
                        slots,
                    }
                };
                if verbose && !out.slots.is_empty() {
                    self.steps[out.id.0].output =
                        out.slots.iter().cloned().collect::<Option<_>>()?;
                }
                out
            }
            Filter {
                predicates,
                input: child,
            } => {
                let step = &mut self.steps[input.id.0];
                if !step.filter.is_empty()
                    || !matches!(
                        step.op,
                        Operator::Scan(..) | Operator::Join { .. } | Operator::Aggregate { .. }
                    )
                {
                    return None;
                }
                let slots = match (&step.op, child.as_ref()) {
                    (Operator::Scan(relation, _), Scan { .. }) if !verbose => &relation.columns,
                    _ => &input.slots,
                };
                step.filter = expressions::predicates(predicates, slots)?;
                step.filtered_by = Some(node);
                input
            }
            Limit { .. } => self.push(
                Operator::Limit,
                Source::Node(node),
                vec![input.id],
                input.slots,
            ),
            Aggregate {
                keys,
                sets,
                expressions,
                hashed,
                ..
            } if sets.is_empty() => {
                let slot = |i: scalar::InputSlot| input.slots.get(i.0)?.clone();
                let groups = keys
                    .iter()
                    .map(|key| slot(key.slot))
                    .collect::<Option<_>>()?;
                let slots = expressions
                    .iter()
                    .map(|e| {
                        Some(Some(match e {
                            AggregateExpr::Call(call) if call.is_row_count() => {
                                "count(*)".to_owned()
                            }
                            AggregateExpr::CountAll => "count(*)".to_owned(),
                            AggregateExpr::Count(s) => format!("count({})", slot(*s)?),
                            AggregateExpr::GroupKey(s) => slot(*s)?,
                            AggregateExpr::Sum { slot: s, .. } => {
                                format!("sum({})", slot(*s)?)
                            }
                            _ => return None,
                        }))
                    })
                    .collect::<Option<_>>()?;
                let out = self.push(
                    Operator::Aggregate {
                        hashed: *hashed,
                        groups,
                    },
                    Source::Node(node),
                    vec![input.id],
                    slots,
                );
                if verbose && !out.slots.is_empty() {
                    self.steps[out.id.0].output =
                        out.slots.iter().cloned().collect::<Option<_>>()?;
                }
                out
            }
            _ => return None,
        })
    }

    fn join(
        &mut self,
        access: &Access<'_>,
        node: &'a Node,
        mut left: Input,
        right: Input,
    ) -> Option<Input> {
        let PhysicalNode::Join {
            outer,
            inner,
            method,
            condition,
        } = node
        else {
            return None;
        };
        let (pairs, build_left) = match method {
            JoinMethod::Hash { outer, inner } => {
                let [key] = outer.as_slice() else { return None };
                (vec![(*key, *inner)], false)
            }
            JoinMethod::HashPairs {
                keys,
                build_left,
                widths,
            } if *widths == (left.slots.len(), right.slots.len()) => (keys.clone(), *build_left),
            _ => return None,
        };
        let mut keys = Vec::new();
        for (l, r) in &pairs {
            let a = left.slots.get(l.0)?.as_ref()?;
            let b = right.slots.get(r.0)?.as_ref()?;
            keys.push(if build_left {
                format!("({b} = {a})")
            } else {
                format!("({a} = {b})")
            });
        }
        if keys.is_empty() {
            return None;
        }
        let width = left.slots.len();
        left.slots.extend(right.slots);
        let residual = expressions::residual(&condition.predicates, &left.slots, width, &pairs)?;
        if matches!(condition.output, JoinOutput::Semi | JoinOutput::Anti) {
            left.slots.truncate(width);
        }
        let kind = crate::select::hash_pair_type(
            condition.output,
            condition.left_nulls.is_some(),
            build_left,
        );
        let (probe, build) = if build_left {
            (right.id, left.id)
        } else {
            (left.id, right.id)
        };
        // Only unprojected table inputs have catalog slots in scan order.
        let direct = if build_left {
            matches!(outer.as_ref(), PhysicalNode::Scan { .. })
        } else {
            matches!(inner, Inner::Table(_))
        };
        let unique = if let Operator::Scan(relation, _) = self.steps[build.0].op {
            if self.verbose && direct {
                let columns = pairs
                    .iter()
                    .map(|(a, b)| {
                        relation
                            .ids
                            .get(if build_left { a.0 } else { b.0 })
                            .copied()
                    })
                    .collect::<Option<Vec<_>>>()?;
                access
                    .resolver()
                    .ok()?
                    .strict_join_key(relation.id.version.oid, false, &columns)
                    .ok()?
            } else {
                false
            }
        } else {
            false
        };
        let hash = self.push(Operator::Hash, Source::Unavailable, vec![build], Vec::new());
        if self.verbose {
            self.steps[hash.id.0].output = self.steps[build.0].output.clone();
        }
        Some(self.push(
            Operator::Join {
                kind,
                keys,
                residual,
                unique,
            },
            Source::Node(node),
            vec![probe, hash.id],
            left.slots,
        ))
    }
}
