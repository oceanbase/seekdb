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

//! Bind input slots and build physical projections, aggregates and set operations.

mod expression;
mod grouped_window;
pub use expression::PhysicalExprBuilder;
pub use expression::PlanBuildError;
mod set;
pub(super) use set::{set_groups, project_set_output, finish_set, build_set_values};

use physical_plan::{
    AggregateExpr, FulltextSearch, Operator, PhysicalPlan, Projection, SortKey as PhysicalSortKey, PrimaryScan,
    ScanAccess,
};
use sql_types::{ColumnDesc, Oid, RowLayout};
use query::{
    Expr, SortKey, Predicate, TargetEntry,
};
use super::access::AccessStrategy;
mod projection;
mod aggregate_order;
mod group_parameters;
use projection::share_projection;
use sql_types::SqlType;
use std::collections::BTreeMap;
use std::sync::Arc;

pub(super) struct PlannedBlock<'sql, T, I> {
    pub plan: PhysicalPlan<T, I>,
    pub parameter_types: BTreeMap<usize, SqlType>,
    pub output_columns: Vec<query::TargetEntry<'sql>>,
}

pub(super) struct LockInput {
    pub source: physical_plan::LockSource,
    pub components: Vec<(usize, SqlType)>,
}

#[derive(Default)]
pub(super) struct ProjectionSpec<'sql> {
    pub final_outputs: Vec<usize>,
    pub(super) group_parameters: Vec<Expr>,
    pub(super) user_aggregates: BTreeMap<(Oid,Vec<Oid>,bool),Arc<physical_plan::Transition>>,
    pub(super) definitions: BTreeMap<Oid, sql_types::postgres::routines::AggregateDefinition>,
    pub projection: Vec<TargetEntry<'sql>>,
    pub filter: Vec<Predicate>,
    pub having: Vec<Predicate>,
    pub group_keys: Vec<SortKey>,
    pub dependent_keys: Vec<usize>,
    /// Ordered input expressions, including any keys following GROUP BY.
    pub group_path: Vec<Expr>,
    pub group_sequence: Vec<usize>,
    pub fixed_group: bool,
    pub hash_record: bool,
    pub group_sets: Vec<Vec<usize>>,
    pub order: Vec<SortKey>,
    pub distinct: bool,
    pub hash_distinct: bool,
    /// A projected equality constrained to a single value by the input.
    pub fixed_distinct: Option<usize>,
    pub hash_group: bool,
    pub set_member: bool,
    pub distinct_on: usize,
    pub requested_order: usize,
    /// Positions in the grouping prefix supplied in order by the input.
    pub input_order: Vec<usize>,
    pub window_presorted: bool,
    pub target_observer: Option<super::TargetObserver>,
    pub presort_aggregates: bool,
    pub lock: Option<(Vec<LockInput>, physical_plan::LockPolicy)>,
}

impl<'sql> ProjectionSpec<'sql> {
    // Resolve GROUP BY ordinals before deciding which subqueries form
    // grouping keys. Those probes must still see each individual input row.
    pub(super) fn resolve_aggregates<C: super::PlanCatalog>(&mut self, catalog: &C) -> Result<(), C::Error> {
        self.presort_aggregates = catalog.presorted_aggregate_enabled();
        self.target_observer = catalog.target_observer();
        let targets = self.group_parameters.iter().chain(self.projection.iter().map(|t| &t.expression))
            .chain(self.order.iter().map(|key| &key.expression));
        let mut result = Ok(());
        let mut register = |function: query::ProcedureRef, arguments: &[Expr], moving: bool| {
            if result.is_err() {return;}
            if sql_types::postgres::builtins::procedure::signature(function.oid).is_none() {
                let Some(input) = arguments.iter().map(Expr::sql_type).collect::<Option<Vec<_>>>() else {
                    result = Err(PlanBuildError::Unsupported.into());
                    return;
                };
                let key = (function.oid,input.iter().map(|ty| ty.oid()).collect(),moving);
                if let std::collections::btree_map::Entry::Vacant(entry) = self.user_aggregates.entry(key) {
                    result = catalog.user_aggregate(function.oid,&input,moving).map(|def| {entry.insert(def);});
                }
                return;
            }
            if !self.definitions.contains_key(&function.oid) && result.is_ok() {
                result = catalog.aggregate(function).map(|def| { self.definitions.insert(function.oid, def); });
            }
        };
        for target in targets.clone().filter(|target| target.contains_window()) {
            target.visit_window_inputs(&mut |expr| {
                if let Expr::Window(w) = expr {
                    if sql_types::postgres::builtins::procedure::signature(w.function.oid)
                        .is_none_or(|s| s.kind == sql_types::postgres::routines::ProcedureKind::Aggregate)
                    {
                        register(w.function,&w.arguments,moving_window(w));
                    }
                }
            });
        }
        visit_group_inputs(&[], targets, &self.having, |expr| {
            if let Expr::Aggregate(agg) = expr {
                if let Some(function) = agg.function { register(function,&agg.arguments,false); }
            }
        });
        result
    }

    pub(super) fn groups_expanded_rows(&self) -> bool {
        self.group_keys.iter().any(|key| {
            self.group_target(&key.expression).ok().flatten()
                .map_or(&key.expression, |item| &item.expression).contains_set_returning_call()
        })
    }

    fn group_target(&self, key: &Expr) -> Result<Option<&TargetEntry<'sql>>, PlanBuildError> {
        match key {
            Expr::OutputRef { index, .. } =>
                self.projection.get(index.0).map(Some).ok_or(PlanBuildError::Unsupported),
            expression => Ok(self.projection.iter().find(|entry| entry.expression == *expression)),
        }
    }

    /// A scalar subquery outside an aggregate reads one result per group,
    /// including the single group produced by COUNT over an empty input.
    pub(super) fn group_probe_ids(&self) -> Result<std::collections::BTreeSet<usize>, PlanBuildError> {
        let mut ids = std::collections::BTreeSet::new();
        if !self.having.is_empty() || !self.group_keys.is_empty()
            || self.group_parameters.iter().any(Expr::contains_aggregate)
            || self.projection.iter().any(|t| t.expression.contains_aggregate()) {
            let mut keys = Vec::with_capacity(self.group_keys.len());
            for key in &self.group_keys {
                let target = self.group_target(&key.expression)?;
                keys.push(target.map_or(&key.expression, |t| &t.expression).clone());
            }
            let targets = self.projection.iter().map(|t| &t.expression);
            visit_group_inputs(&keys, targets, &self.having, |expr| {
                if let Expr::Subquery { index, .. } = expr {
                    if !keys.contains(expr) {
                        ids.insert(*index);
                    }
                }
            });
        }
        Ok(ids)
    }
}

fn visit_group_inputs<'a>(
    keys: &[Expr],
    targets: impl Iterator<Item = &'a Expr>,
    having: &[Predicate],
    mut visit: impl FnMut(&Expr),
) {
    for target in targets {
        target.visit_group_inputs(keys, &mut visit);
    }
    for predicate in having {
        predicate.any_child(|expr| {
            expr.visit_group_inputs(keys, &mut visit);
            false
        });
    }
}

pub(super) fn scan_access<I>(access: AccessStrategy<I>) -> ScanAccess<I> {
    match access {
        AccessStrategy::Base(access) => ScanAccess::Table(PrimaryScan::Serial(access)),
        AccessStrategy::Point(args) => ScanAccess::Table(PrimaryScan::Point(args)),
        AccessStrategy::Index { storage, value } => ScanAccess::Secondary { index: storage, key: value },
        AccessStrategy::ParallelScan => ScanAccess::Table(PrimaryScan::ParallelRanges(Box::new([i64::MIN..=-1, 0..=i64::MAX]))),
        AccessStrategy::Fulltext { index, matched, output } => ScanAccess::Fulltext(FulltextSearch {
            index_id: index.id,
            index_version: index.version,
            output_column: output,
            index_name: index.name,
            search: matched.search,
        }),
    }
}

fn apply_limit<T, I>(node: Operator<T, I>, limit: crate::RowLimit) -> Operator<T, I> {
    if limit.count.is_none() && limit.offset == 0 {
        return node;
    }
    Operator::Limit {
        input: Box::new(node),
        count: limit.count.unwrap_or(u64::MAX),
        offset: limit.offset,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AggregateFunction {
    Grouping, Count, Sum, Average, Statistic, ScalarTransition, Min, Max, BoolAnd, BoolOr, Every, ArrayAgg, JsonAgg, StringAgg, JsonObjectAgg,
}

fn moving_window(window:&query::Window) -> bool {
    use sql_types::query::{FrameBound,FrameExclusion};
    window.frame.start != FrameBound::UnboundedPreceding
        && window.frame.exclusion == FrameExclusion::NoOthers
        && !window.arguments.iter().any(Expr::is_volatile)
        && !window.filter.as_deref().is_some_and(Expr::is_volatile)
}

fn json_structured(argument: &Expr) -> bool {
    matches!(argument, Expr::Call { function: query::Function::JsonRecord { .. }, .. })
        || argument.sql_type().is_some_and(|ty| ty.is_composite() || ty.oid().is_true_array())
}

fn aggregate_kind(oid: Oid) -> Result<AggregateFunction, PlanBuildError> {
    use sql_types::postgres::builtins::procedure::*;
    use AggregateFunction::*;
    Ok(match oid {
        COUNT_STAR | COUNT_ANY => Count,
        AVG_INT2 | AVG_INT4 | AVG_INT8 | AVG_INTERVAL | AVG_NUMERIC | AVG_FLOAT4 | AVG_FLOAT8 => Average,
        VAR_POP_FLOAT4 | VAR_POP_FLOAT8 | VAR_SAMP_FLOAT4 | VAR_SAMP_FLOAT8 | VARIANCE_FLOAT4
        | VARIANCE_FLOAT8 | STDDEV_POP_FLOAT4 | STDDEV_POP_FLOAT8 | STDDEV_SAMP_FLOAT4 | STDDEV_SAMP_FLOAT8
        | STDDEV_FLOAT4 | STDDEV_FLOAT8 | REGR_COUNT | REGR_SXX | REGR_SYY
        | REGR_SXY | REGR_AVGX | REGR_AVGY | REGR_R2 | REGR_SLOPE
        | REGR_INTERCEPT | COVAR_POP | COVAR_SAMP | CORR => Statistic,
        RANGE_AGG | MULTIRANGE_AGG | RANGE_INTERSECT_AGG | MULTIRANGE_INTERSECT_AGG |
        ANY_VALUE | BIT_AND_INT2 | BIT_OR_INT2 | BIT_XOR_INT2
        | BIT_AND_INT4 | BIT_OR_INT4 | BIT_XOR_INT4
        | BIT_AND_INT8 | BIT_OR_INT8 | BIT_XOR_INT8
        | BIT_AND_BIT | BIT_OR_BIT | BIT_XOR_BIT => ScalarTransition,
        VAR_POP_INT8 | VAR_POP_INT4 | VAR_POP_INT2 |
        VAR_SAMP_INT8 | VAR_SAMP_INT4 | VAR_SAMP_INT2 |
        VARIANCE_INT8 | VARIANCE_INT4 | VARIANCE_INT2 |
        STDDEV_POP_INT8 | STDDEV_POP_INT4 | STDDEV_POP_INT2 |
        STDDEV_SAMP_INT8 | STDDEV_SAMP_INT4 | STDDEV_SAMP_INT2 |
        STDDEV_INT8 | STDDEV_INT4 | STDDEV_INT2 |
        VARIANCE_NUMERIC | STDDEV_NUMERIC | VAR_SAMP_NUMERIC | STDDEV_SAMP_NUMERIC | VAR_POP_NUMERIC | STDDEV_POP_NUMERIC => Statistic,
        SUM_INT2 | SUM_INT4 | SUM_INT8 | SUM_NUMERIC | SUM_MONEY | SUM_INTERVAL | SUM_FLOAT4 | SUM_FLOAT8 => Sum,
        ARRAY_AGG | ARRAY_AGG_ARRAY => ArrayAgg,
        STRING_AGG | STRING_AGG_BYTEA => StringAgg,
        BOOL_AND => BoolAnd,
        BOOL_OR => BoolOr,
        EVERY => Every,
        oid if json_aggregate(oid).is_some_and(|j| j.object) => JsonObjectAgg,
        oid if json_aggregate(oid).is_some() => JsonAgg,
        _ => return Err(PlanBuildError::Unsupported),
    })
}

pub(super) fn build_scalar_subquery<'sql, T, I>(
    spec: ProjectionSpec<'sql>, limit: crate::RowLimit, child: PlannedBlock<'sql, T, I>,
) -> Result<PlannedBlock<'sql, T, I>, PlanBuildError> {
    let Some(value) = child.plan.output.column(0).filter(|_| child.plan.output.len() == 1) else {
        return Err(PlanBuildError::Unsupported);
    };
    if !matches!(spec.projection.as_slice(), [TargetEntry { expression: Expr::Subquery { .. }, .. }]) {
        let input = Operator::ScalarSubquery { replaces_minmax: false, input: Box::new(child.plan.root),result_type:value.sql_type.clone() };
        let mut plan = project_query(spec, PhysicalExprBuilder::new(&[]).with_scalars(1), input, limit)?;
        plan.parameter_types.extend(child.parameter_types);
        return Ok(plan);
    }
    let projection = spec.projection;
    let mut source = &child.plan.root;
    while let Operator::Projection { input, .. } = source {
        source = input;
    }
    let nullable = value.nullable || !matches!(source, Operator::OneRow);
    let mut plan = Operator::ScalarSubquery { replaces_minmax: false, input: Box::new(child.plan.root), result_type:value.sql_type.clone() };
    if limit.count == Some(0) || limit.offset != 0 {
        plan = apply_limit(plan, limit);
    }
    let layout = RowLayout::new(vec![ColumnDesc { nullable, ..value.clone() }]);
    Ok(PlannedBlock { plan: PhysicalPlan { root: plan, output: layout }, parameter_types: child.parameter_types, output_columns: projection })
}

// Explicit ORDER BY keys lead, followed by every unused argument.
fn distinct_keys(aggregate: &query::Aggregate, start: usize) -> Result<Vec<PhysicalSortKey>, PlanBuildError> {
    let mut keys = Vec::with_capacity(aggregate.arguments.len());
    for order in &aggregate.order {
        let i = aggregate.arguments.iter().position(|arg| arg == &order.expression)
            .ok_or(PlanBuildError::Unsupported)?;
        keys.push(PhysicalSortKey {
            comparison: order.comparison, slot: physical_expr::InputSlot(start + i),
            descending: order.descending, nulls_first: order.nulls_first,
        });
    }
    for i in 0..aggregate.arguments.len() {
        let slot = physical_expr::InputSlot(start + i);
        if !keys.iter().any(|key| key.slot == slot) {
            keys.push(PhysicalSortKey { comparison: Default::default(), slot, descending: false, nulls_first: false });
        }
    }
    Ok(keys)
}

// Share the filter result with the aggregate step and skip evaluation of
// both arguments and ordering expressions for rejected input rows.
fn filtered_value(
    condition: &Arc<physical_expr::PhysicalExpr>,
    value: Arc<physical_expr::PhysicalExpr>,
) -> Result<Arc<physical_expr::PhysicalExpr>, physical_expr::Error> {
    let ty = value.result_type().clone();
    physical_expr::PhysicalExpr::try_new(physical_expr::PhysicalExprKind::Case {
        selector: None, arms: vec![(condition.clone(), value)], otherwise: None, text_type: None,
    }, ty)
}

fn sum_expression(
    slot: physical_expr::InputSlot, input: &sql_types::SqlType, result: sql_types::SqlType,
) -> Result<AggregateExpr, PlanBuildError> {
    if result.is_dynamic_numeric() && input.is_decimal() {
        Ok(AggregateExpr::NumericSum(slot))
    } else if input.is_integer() && (result == Oid::INT8.sql_type() || result.is_decimal()) {
        Ok(AggregateExpr::Sum { slot, result_type: result })
    } else {
        Err(PlanBuildError::Unsupported)
    }
}

/// Calls with matching partition and order keys can share a sorted stream.
struct WindowGroup<'a> {
    frame: Option<&'a query::Window>,
    partition: &'a [Expr],
    order: &'a [SortKey],
    rows: Vec<(physical_expr::InputSlot, &'a query::Window)>,
    aggregates: Vec<(physical_expr::InputSlot, &'a query::Window)>,
}

// Equality with a partition key makes this ordering term constant for
// the sort, but not dispensable as an input to a RANGE offset comparison.
fn partition_constant(key:&Expr, partition:&[Expr], filters:&[Predicate]) -> bool {
    if !matches!(key,Expr::Column(_)) { return false; }
    if partition.contains(key) { return true; }
    filters.iter().any(|test| {
        let Predicate::Compare {left,right,operator,..}=test else {return false};
        crate::access::key_comparison(*operator) == Some(query::Comparison::Eq)
            && [left,right].iter().all(|e| matches!(e,Expr::Column(_))
                && e.sql_type().is_some_and(|t|t.is_signed_integer()))
            && ((left==key && partition.contains(right)) || (right==key && partition.contains(left)))
    })
}

// First occurrence wins. Preserve projection order among equal keys and
// among keys absent from the requested ordering.
pub(super) fn group_sequence(count: usize, preferred: impl Iterator<Item = usize>) -> Vec<usize> {
    let mut seen = vec![false; count];
    let mut sequence = Vec::with_capacity(count);
    for index in preferred.chain(0..count) {
        if !seen[index] {
            seen[index] = true;
            sequence.push(index);
        }
        if sequence.len() == count {
            break;
        }
    }
    sequence
}

fn order_group_keys(
    keys: &[PhysicalSortKey], slots: &[&Expr], path: &[Expr],
) -> Vec<PhysicalSortKey> {
    let preferred = path.iter().flat_map(|expr| {
        keys.iter().enumerate().filter_map(move |(i, key)| (slots[key.slot.0] == expr).then_some(i))
    });
    group_sequence(keys.len(), preferred).into_iter().map(|i| keys[i]).collect()
}

// Preserve input slots while projecting the dependent values from one
// representative row. They never participate in comparisons or hashing.
fn remove_dependent_keys(aggregates: &mut [AggregateExpr], keys: &mut Vec<PhysicalSortKey>, dependent: &[usize]) {
    for expr in aggregates {
        if let AggregateExpr::GroupKey(slot) = expr {
            if dependent.contains(&slot.0) {
                *expr = AggregateExpr::Dependent(*slot);
            }
        }
    }
    keys.retain(|key| !dependent.contains(&key.slot.0));
}

fn matching_order(available: &[PhysicalSortKey], requested: &[PhysicalSortKey]) -> usize {
    available.iter().zip(requested).take_while(|(a, b)|
        a.slot == b.slot && a.descending == b.descending && a.nulls_first == b.nulls_first
    ).count()
}

// Window specifications with a common prefix must see the same peer order.
// Plan the most specific first, giving the final ORDER BY keys the lowest
// reference numbers so they are sorted last.
fn order_windows<'a>(windows: &mut [WindowGroup<'a>], spec: &'a ProjectionSpec<'_>) {
    if windows.len() < 2 { return; }
    let mut refs = Vec::<&Expr>::new();
    for key in &spec.order {
        let expr = match &key.expression {
            Expr::OutputRef { index, .. } => {
                let Some(item) = spec.projection.get(index.0) else { continue };
                &item.expression
            }
            expr => expr,
        };
        if !refs.contains(&expr) { refs.push(expr); }
    }
    for group in windows.iter() {
        for expr in group.partition.iter().chain(group.order.iter().map(|key| &key.expression)) {
            if !refs.contains(&expr) { refs.push(expr); }
        }
    }
    windows.sort_by_cached_key(|group| {
        let mut keys = Vec::new();
        let partition = group.partition.iter().map(|expr| (expr, false, false));
        let order = group.order.iter().map(|key| (&key.expression, key.descending, key.nulls_first));
        for (expr, descending, nulls_first) in partition.chain(order) {
            let id = refs.iter().position(|item| *item == expr).expect("registered window key");
            if !keys.iter().any(|&(index, _, _)| index == id) {
                keys.push((id, descending, nulls_first));
            }
        }
        std::cmp::Reverse(keys)
    });
}

pub(super) fn project_query<'sql, T, I>(
    query: ProjectionSpec<'sql>,
    bindings: PhysicalExprBuilder<'_>,
    input: Operator<T, I>,
    limit: crate::RowLimit,
) -> Result<PlannedBlock<'sql, T, I>, PlanBuildError> {
    project_with_probes(query, bindings, input, limit, Vec::new())
}

pub(super) fn project_with_probes<'sql, T, I>(
    query: ProjectionSpec<'sql>,
    mut bindings: PhysicalExprBuilder<'_>,
    input: Operator<T, I>,
    limit: crate::RowLimit,
    group_probes: Vec<(usize, physical_plan::ScalarProbe<T, I>)>,
) -> Result<PlannedBlock<'sql, T, I>, PlanBuildError> {
    if grouped_window::needed(&query) {
        return grouped_window::project(query, bindings, input, limit, group_probes);
    }
    let filter: Vec<_> = query.filter.iter()
        .map(|p| bindings.predicate(p))
        .collect::<Result<_, _>>()?;
    let mut slots = Vec::with_capacity(query.projection.len());
    let mut slot_expressions = Vec::with_capacity(query.projection.len());
    let mut columns = Vec::with_capacity(query.projection.len());
    let mut output = Vec::with_capacity(query.projection.len());
    let mut ordering = None;
    let mut aggregates = Vec::new();
    let mut sources = query.target_observer.as_ref().map(|_| Vec::new());
    let mut windows = Vec::<WindowGroup>::new();
    let mut group_keys = Vec::new();
    for key in &query.group_keys {
        // AggregateExpr::GroupKey forwards this value to the result. A key
        // written as an expression needs the same declaration as an alias.
        let target = query.group_target(&key.expression)?;
        let (expression, column) = match target {
            Some(entry) => (&entry.expression, target_column(entry)?),
            None => (&key.expression, output_column(&key.expression)?),
        };
        let slot = physical_expr::InputSlot(slots.len());
        group_keys.push(PhysicalSortKey { comparison: key.comparison, slot, descending: key.descending, nulls_first: key.nulls_first });
        slots.push(bindings.expression(expression)?);
        slot_expressions.push(expression);
        columns.push(column);
    }
    let has_aggregate = query.group_parameters.iter().any(Expr::contains_aggregate)
        || query.projection.iter().any(|t| t.expression.contains_aggregate());
    let needs_projection = (has_aggregate || !group_keys.is_empty() || !query.group_sets.is_empty()) && query.projection.iter().any(|t| {
        !matches!(t.expression, Expr::Aggregate(_)) && !slot_expressions.contains(&&t.expression)
    });
    // A grouped ORDER BY can reference an unselected group key. Forward it
    // through the aggregate, then discard it after sorting, like a plain sort.
    let has_set = query
        .projection
        .iter()
        .any(|item| item.expression.contains_set_returning_call());
    let project_windows = query.projection.iter().any(|item| {
        (has_set || !matches!(item.expression, Expr::Window(_)))
            && item.expression.contains_window()
    });
    if project_windows && (has_aggregate || !group_keys.is_empty() || !query.having.is_empty() || query.lock.is_some()) {
        return Err(PlanBuildError::Unsupported);
    }
    let mut hidden_keys = Vec::new();
    let grouped_input = has_aggregate || !group_keys.is_empty() || !query.group_sets.is_empty()
        || !query.having.is_empty();
    if !query.distinct && (grouped_input || project_windows) {
        for order in &query.order {
            let key = &order.expression;
            if !matches!(key, Expr::OutputRef { .. }) && !query.projection.iter().any(|t| &t.expression == key)
                && !hidden_keys.contains(&key)
            {
                hidden_keys.push(key);
            }
        }
    }
    // Keep the hash group's identity in the tuple through the upper sort.
    // Only the consumer of the sorted stream sees the visible prefix.
    if query.hash_group && !query.order.is_empty() && !query.distinct && !project_windows
        && query.group_sets.is_empty()
    {
        for group in &query.group_keys {
            let key = &group.expression;
            if matches!(key, Expr::OutputRef { .. }) { continue; }
            if !query.projection.iter().any(|t| &t.expression == key) && !hidden_keys.contains(&key) {
                hidden_keys.push(key);
            }
        }
    }
    // A volatile result that is not a sort key must run in output order.
    // Let grouping produce the non-volatile keys first, followed by inputs
    // needed only to evaluate the delayed expressions.
    let delay_group = !query.order.is_empty() && !query.distinct && !project_windows
        && query.input_order.is_empty() && query.group_parameters.is_empty()
        && group_probes.is_empty() && query.having.is_empty()
        && query.projection.iter().any(|t| t.expression.is_volatile());
    let grouped = if project_windows {
        let targets = query.projection.iter().map(|t| &t.expression).chain(hidden_keys.iter().copied());
        let mut keys = Vec::new();
        for target in targets.clone() {
            target.visit_window_inputs(&mut |expr| keys.push(expr.clone()));
        }
        Some(bindings.group_projection(keys, targets, &[], &[])?)
    } else if needs_projection || !query.having.is_empty() || !hidden_keys.is_empty() || !query.group_parameters.is_empty() {
        let keys = slot_expressions.iter().map(|key| (*key).clone()).collect();
        let targets = query.projection.iter().map(|t| &t.expression).chain(hidden_keys.iter().copied());
        let ids = group_probes.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        let targets = query.group_parameters.iter().chain(targets);
        let mut targets = targets.enumerate().collect::<Vec<_>>();
        if delay_group {
            targets.sort_by_key(|(_, expr)| expr.is_volatile());
        }
        let (inputs, mut projected, tests) = bindings.group_projection(
            keys, targets.iter().map(|(_, expr)| *expr), &query.having, &ids)?;
        if delay_group {
            let mut restored = projected.clone();
            for ((position, _), expr) in targets.into_iter().zip(projected) {
                restored[position] = expr;
            }
            projected = restored;
        }
        projected.drain(..query.group_parameters.len());
        Some((inputs, projected, tests))
    } else {
        None
    };
    for item in &query.projection {
        output.push(target_column(item)?);
    }
    let visible_width = output.len();
    for key in &hidden_keys {
        output.push(output_column(key)?);
    }
    let targets = match &grouped {
        Some((inputs, _, _)) => inputs.iter().collect::<Vec<_>>(),
        None => query.projection.iter().map(|t| &t.expression).collect(),
    };
    let target_count = targets.len();
    let retained = slot_expressions[..group_keys.len()].iter().enumerate()
        .filter_map(|(i,e)| (!query.dependent_keys.contains(&i)).then_some(*e)).collect::<Vec<_>>();
    let chosen = if query.presort_aggregates && query.group_sets.is_empty() {
        aggregate_order::choose(&targets, &retained)
    } else { Vec::new() };
    let mut aggregate_order = chosen.as_slice();
    // A shared sort key is needed if any consumer accepts the row. One
    // unfiltered consumer makes the key unconditional.
    let mut order_filters = Some(Vec::new());
    let mut filter_count = 0;
    let mut distinct_order = None;
    let mut transitions: Vec<(&query::Aggregate, usize)> = Vec::new();
    for (idx,target) in targets.into_iter().enumerate() {
        let descriptor=if grouped.is_some(){output_column(target)?}else{output[idx].clone()};
        let mut condition = None;
        let (expression,column) = match target {
            Expr::Window(expression) => {
                use sql_types::postgres::builtins::procedure as proc;
                let positional = matches!(expression.function.oid,
                    proc::ROW_NUMBER | proc::RANK | proc::DENSE_RANK | proc::PERCENT_RANK |
                    proc::CUME_DIST | proc::NTILE | proc::LAG | proc::LAG_OFFSET | proc::LAG_DEFAULT |
                    proc::LEAD | proc::LEAD_OFFSET | proc::LEAD_DEFAULT);
                let frame = (expression.frame_written && !positional).then_some(expression.as_ref());
                let spec = &expression.specification;
                let slot = physical_expr::InputSlot(slots.len());
                let index = windows.iter().position(|group|
                    group.partition == spec.partition && group.order == spec.order
                    && group.frame.map(|w| (w.frame, &w.frame_offsets)) == frame.map(|w| (w.frame, &w.frame_offsets)))
                    .unwrap_or_else(|| {
                        windows.push(WindowGroup {
                            frame,
                            partition: &spec.partition, order: &spec.order, rows: Vec::new(), aggregates: Vec::new(),
                        });
                        windows.len() - 1
                    });
                let group = &mut windows[index];
                if positional || matches!(expression.function.oid, proc::FIRST_VALUE | proc::LAST_VALUE | proc::NTH_VALUE) {
                    group.rows.push((slot, expression));
                } else {
                    group.aggregates.push((slot, expression));
                }
                // The window operator fills this output slot after sorting.
                slots.push(physical_expr::PhysicalExpr::constant(
                    values::ScalarValue::NULL,
                    descriptor.sql_type.clone(),
                ));
                columns.push(descriptor);
                slot_expressions.push(target);
                continue;
            }
            Expr::Aggregate(aggregate) => {
                if let (Some(sources), Some(proc)) = (&mut sources, aggregate.function) {
                    sources.push((aggregates.len(), proc.oid, aggregate, slots.len()));
                }
                if let Some(kind) = aggregate.function.and_then(|f| sql_types::postgres::builtins::procedure::ordered_set(f.oid)) {
                    let keys = &slot_expressions[..group_keys.len()];
                    let (inputs, direct, _) = bindings.group_projection(
                        keys.iter().map(|e| (*e).clone()).collect(), aggregate.arguments.iter(), &[], &[],
                    )?;
                    let group_slots = inputs.iter().map(|arg| {
                        keys.iter().zip(&group_keys)
                            .find_map(|(expr, key)| (*expr == arg).then_some(key.slot))
                            .ok_or(PlanBuildError::Unsupported)
                    }).collect::<Result<_, _>>()?;
                    let filter = if let Some(test) = &aggregate.filter {
                        let slot = physical_expr::InputSlot(slots.len());
                        let predicate = bindings.expression(test)?.with_memo_slot(filter_count);
                        filter_count += 1;
                        condition = Some(predicate.clone());
                        slots.push(predicate);
                        columns.push(output_column(test)?);
                        slot_expressions.push(test);
                        Some(slot)
                    } else { None };
                    let start = physical_expr::InputSlot(slots.len());
                    let mut order = Vec::new();
                    for key in &aggregate.order {
                        let mut col = output_column(&key.expression)?;
                        let mut value = bindings.expression(&key.expression)?;
                        if let Some(test) = &condition {
                            value = filtered_value(test, value)?;
                            col.nullable = true;
                        }
                        order.push(PhysicalSortKey { comparison: key.comparison, slot: physical_expr::InputSlot(slots.len()),
                            descending: key.descending, nulls_first: key.nulls_first });
                        slots.push(value);
                        columns.push(col);
                        slot_expressions.push(&key.expression);
                    }
                    let element = columns.get(start.0).ok_or(PlanBuildError::Unsupported)?.sql_type.oid();
                    let multiple = direct.first().is_some_and(|e| e.result_type().oid() == Oid::FLOAT8_ARRAY);
                    aggregates.push(AggregateExpr::OrderedSet(Box::new(physical_plan::OrderedSetCall {
                        kind, direct, group_slots, element, multiple, start, order, filter,
                    })));
                    continue;
                }
                if let Some(proc) = aggregate.function.filter(|p| !query.definitions.contains_key(&p.oid)) {
                    let types = aggregate.arguments.iter().map(|arg| Ok(output_column(arg)?.sql_type.oid()))
                        .collect::<Result<Vec<_>,PlanBuildError>>()?;
                    let key = (proc.oid,types,false);
                    let program = query.user_aggregates.get(&key).ok_or(PlanBuildError::Unsupported)?.clone();
                    // Final functions receive a read-only state. Share only if
                    // both calls feed the same inputs in the same order.
                    if !target.is_volatile() {
                        let shared = transitions.iter().find(|(prev, index)| {
                            let Some(AggregateExpr::User { program: prior, .. }) = aggregates.get(*index) else {
                                return false;
                            };
                            program.step_oid == prior.step_oid && program.state_oid == prior.state_oid
                                && program.initial == prior.initial && aggregate.arguments == prev.arguments
                                && aggregate.order == prev.order && aggregate.filter == prev.filter
                                && aggregate.distinct == prev.distinct
                        });
                        if let Some(&(_, source)) = shared {
                            aggregates.push(AggregateExpr::SharedFinal { source, program });
                            continue;
                        }
                        transitions.push((aggregate, aggregates.len()));
                    }
                    let filter = if let Some(test) = &aggregate.filter {
                        let slot = physical_expr::InputSlot(slots.len());
                        let predicate = bindings.expression(test)?.with_memo_slot(filter_count);
                        filter_count += 1;
                        condition = Some(predicate.clone());
                        slots.push(predicate);
                        columns.push(output_column(test)?);
                        slot_expressions.push(test);
                        Some(slot)
                    } else { None };
                    let slot = physical_expr::InputSlot(slots.len());
                    for arg in &aggregate.arguments {
                        let mut column = output_column(arg)?;
                        let mut value = bindings.expression(arg)?;
                        if let Some(test) = &condition {
                            value = filtered_value(test,value)?;
                            column.nullable = true;
                        }
                        slots.push(value);
                        columns.push(column);
                        slot_expressions.push(arg);
                    }
                    let mut order = Vec::new();
                    for key in &aggregate.order {
                        let index = if let Some(i) = aggregate.arguments.iter().position(|arg| arg == &key.expression) {
                            slot.0 + i
                        } else {
                            let index = slots.len();
                            let mut column = output_column(&key.expression)?;
                            let mut value = bindings.expression(&key.expression)?;
                            if let Some(test) = &condition {
                                value = filtered_value(test, value)?;
                                column.nullable = true;
                            }
                            slots.push(value);
                            columns.push(column);
                            slot_expressions.push(&key.expression);
                            index
                        };
                        order.push(PhysicalSortKey {
                            comparison: key.comparison,
                            slot: physical_expr::InputSlot(index), descending: key.descending, nulls_first: key.nulls_first,
                        });
                    }
                    if aggregate.distinct {
                        for i in 0..program.arity {
                            let arg = physical_expr::InputSlot(slot.0 + i);
                            if !order.iter().any(|key| key.slot == arg) {
                                order.push(PhysicalSortKey { comparison: sql_types::query::SortComparison::Default,slot: arg, descending: false, nulls_first: false});
                            }
                        }
                    }
                    let presorted = query.presort_aggregates && query.group_sets.is_empty()
                        && aggregate_order::request(aggregate, &retained)
                            .is_some_and(|order| chosen.starts_with(&order));
                    if presorted && !aggregate.distinct {
                        order.clear();
                    }
                    aggregates.push(AggregateExpr::User {
                        program, slot, filter, order, distinct: aggregate.distinct, presorted,
                    });
                    continue;
                }
                let kind = match aggregate.function {
                    None => AggregateFunction::Grouping,
                    Some(proc) => {
                        let def = query.definitions.get(&proc.oid).ok_or(PlanBuildError::Unsupported)?;
                        if let Some(max) = sql_types::postgres::builtins::procedure::extremum(def.transition) {
                            if !def.transition_strict || def.initial_value.is_some() || def.final_function != Oid::INVALID {
                                return Err(PlanBuildError::Unsupported);
                            }
                            if max { AggregateFunction::Max } else { AggregateFunction::Min }
                        } else {
                            aggregate_kind(proc.oid)?
                        }
                    }
                };
                let filter_slot = if let Some(test) = &aggregate.filter {
                    let slot = physical_expr::InputSlot(slots.len());
                    let predicate = bindings.expression(test)?.with_memo_slot(filter_count);
                    filter_count += 1;
                    condition = Some(predicate.clone());
                    slots.push(predicate);
                    columns.push(output_column(test)?);
                    slot_expressions.push(test);
                    Some(slot)
                } else { None };
                // A single presorted count can stream. Other builtins
                // deduplicate complete tuples before their ordinary call.
                let presorted_count = kind == AggregateFunction::Count && query.presort_aggregates && chosen.is_empty()
                    && distinct_order.is_none() && aggregate.order.iter()
                        .all(|key| key.comparison == sql_types::query::SortComparison::Default);
                let presorted = query.presort_aggregates && query.group_sets.is_empty()
                    && aggregate_order::request(aggregate, &retained)
                        .is_some_and(|order| chosen.starts_with(&order));
                if (aggregate.distinct || (!aggregate.order.is_empty() && !presorted))
                    && !presorted_count && kind != AggregateFunction::ArrayAgg
                {
                    let start = physical_expr::InputSlot(slots.len());
                    let first = physical_expr::InputSlot(0);
                    let call = match (kind, aggregate.arguments.len()) {
                        (AggregateFunction::Count, 1) => AggregateExpr::Count(first),
                        (AggregateFunction::JsonAgg, 1) | (AggregateFunction::JsonObjectAgg, 2) => {
                            // Sort this call's tuples only. A shared sort would reorder
                            // siblings without ORDER BY and expose filtered-out rows.
                            let kind = aggregate.function.and_then(|f| sql_types::postgres::builtins::procedure::json_aggregate(f.oid))
                                .ok_or(PlanBuildError::Unsupported)?;
                            AggregateExpr::JsonAgg {
                                kind, key: kind.object.then_some(first), slot: physical_expr::InputSlot(usize::from(kind.object)),
                                filter: None, distinct: false,
                                structured: !kind.object && json_structured(&aggregate.arguments[0]),
                            }
                        }
                        (AggregateFunction::StringAgg, 2) => AggregateExpr::StringAgg {
                            slot: first, delimiter: physical_expr::InputSlot(1),
                        },
                        (AggregateFunction::Min | AggregateFunction::Max | AggregateFunction::BoolAnd
                            | AggregateFunction::BoolOr | AggregateFunction::Every, 1) =>
                            AggregateExpr::Extremum {slot: first, maximum: matches!(kind,
                                AggregateFunction::Max | AggregateFunction::BoolOr)},
                        (_, 0) => return Err(PlanBuildError::Unsupported),
                        (_, arity) => {
                            let proc = aggregate.function.ok_or(PlanBuildError::Unsupported)?;
                            let def = query.definitions.get(&proc.oid).ok_or(PlanBuildError::Unsupported)?;
                            AggregateExpr::Call(physical_plan::AggregateCall::with_arguments(
                                def.clone(), first, arity).ok_or(PlanBuildError::Unsupported)?)
                        }
                    };
                    let mut keys = if aggregate.distinct {
                        distinct_keys(aggregate, start.0)?
                    } else { Vec::new() };
                    for input in &aggregate.arguments {
                        let mut value = bindings.expression(input)?;
                        let mut column = output_column(input)?;
                        if let Some(test) = &condition {
                            value = filtered_value(test, value)?;
                            column.nullable = true;
                        }
                        slots.push(value);
                        columns.push(column);
                        slot_expressions.push(input);
                    }
                    if !aggregate.distinct {
                        for key in &aggregate.order {
                            let index = if let Some(i) = aggregate.arguments.iter().position(|arg| arg == &key.expression) {
                                start.0 + i
                            } else {
                                let index = slots.len();
                                let mut value = bindings.expression(&key.expression)?;
                                let mut column = output_column(&key.expression)?;
                                if let Some(test) = &condition {
                                    value = filtered_value(test, value)?;
                                    column.nullable = true;
                                }
                                slots.push(value);
                                columns.push(column);
                                slot_expressions.push(&key.expression);
                                index
                            };
                            keys.push(PhysicalSortKey { comparison: key.comparison, slot: physical_expr::InputSlot(index),
                                descending: key.descending, nulls_first: key.nulls_first });
                        }
                    }
                    let layout = sql_types::RowLayout::new(columns[start.0..].to_vec());
                    aggregates.push(AggregateExpr::Ordered {
                        distinct: aggregate.distinct, presorted,
                        call: Box::new(call), start, keys, filter: filter_slot, layout,
                    });
                    continue;
                }
                // A second independent ordering needs its own sort. Image
                // comparisons also need their operator during deduplication.
                let local_distinct = aggregate.distinct && kind == AggregateFunction::ArrayAgg
                    && (!query.presort_aggregates || !chosen.is_empty() || distinct_order.is_some() ||
                        aggregate.order.iter().any(|key| key.comparison != sql_types::query::SortComparison::Default));
                if aggregate.distinct && !local_distinct && matches!(kind, AggregateFunction::ArrayAgg | AggregateFunction::Count) {
                    let keys = distinct_keys(aggregate, slots.len())?;
                    if distinct_order.replace(keys).is_some() {
                        return Err(PlanBuildError::Unsupported);
                    }
                } else if !presorted && !aggregate.order.is_empty() && kind != AggregateFunction::ArrayAgg {
                    // One input sort can serve aggregates requiring the same
                    // order. Conflicting orders need per-aggregate sorting.
                    if !aggregate_order.is_empty() && aggregate_order != aggregate.order.as_slice() {
                        return Err(PlanBuildError::Unsupported);
                    }
                    aggregate_order = &aggregate.order;
                    match (&mut order_filters, &condition) {
                        (Some(filters), Some(test)) => filters.push(test.clone()),
                        (_, None) => order_filters = None,
                        _ => {}
                    }
                }
                let slot = physical_expr::InputSlot(slots.len());
                if matches!(kind, AggregateFunction::Count | AggregateFunction::Sum | AggregateFunction::Average | AggregateFunction::Statistic | AggregateFunction::ScalarTransition)
                    && !aggregate.distinct && !(condition.is_some() && aggregate.arguments.is_empty()) {
                    let proc = aggregate.function.ok_or(PlanBuildError::Unsupported)?;
                    let def = query.definitions.get(&proc.oid).ok_or(PlanBuildError::Unsupported)?;
                    let call = if matches!(def.result_type, Oid::ANY_RANGE | Oid::ANY_MULTIRANGE) {
                        let [input] = aggregate.arguments.as_slice() else { return Err(PlanBuildError::Unsupported) };
                        physical_plan::AggregateCall::range(def, slot, &output_column(input)?.sql_type)
                    } else {
                        physical_plan::AggregateCall::with_arguments(def.clone(), slot, aggregate.arguments.len())
                            .filter(|_| def.result_type == descriptor.sql_type.oid() || def.result_type == Oid::ANYELEMENT)
                    };
                    if let Some(call) = call {
                        aggregates.push(AggregateExpr::Call(call));
                        for input in &aggregate.arguments {
                            let value = bindings.expression(input)?;
                            let mut desc = output_column(input)?;
                            if let Some(test) = &condition {
                                slots.push(filtered_value(test, value)?);
                                desc.nullable = true;
                            } else {
                                slots.push(value);
                            }
                            columns.push(desc);
                            slot_expressions.push(input);
                        }
                        continue;
                    }
                }
                let argument = match (kind, aggregate.arguments.as_slice()) {
                    (AggregateFunction::Grouping, arguments) => {
                        let members = arguments.iter().map(|argument| {
                            slot_expressions[..group_keys.len()].iter().position(|key| *key == argument)
                                .map(physical_expr::InputSlot).ok_or(PlanBuildError::Unsupported)
                        }).collect::<Result<Vec<_>, _>>()?;
                        aggregates.push(AggregateExpr::Grouping(members));
                        continue;
                    }
                    (AggregateFunction::Count, []) => {
                        if let Some(test) = condition {
                            let value = physical_expr::PhysicalExpr::constant(values::ScalarValue::boolean(true), Oid::BOOL.sql_type());
                            slots.push(filtered_value(&test, value)?);
                            columns.push(ColumnDesc::new(Oid::BOOL.sql_type(), true));
                            slot_expressions.push(target);
                            aggregates.push(AggregateExpr::Count(slot));
                            continue;
                        }
                        aggregates.push(AggregateExpr::CountAll);
                        continue;
                    }
                    (AggregateFunction::Count, [argument]) => {
                        if aggregate.distinct {
                            aggregates.push(AggregateExpr::CountDistinct(slot));
                        } else {
                            aggregates.push(AggregateExpr::Count(slot));
                        }
                        argument
                    }
                    // With false < true, the null-skipping extrema implement
                    // conjunction and disjunction, including empty groups.
                    (AggregateFunction::Min | AggregateFunction::Max | AggregateFunction::BoolAnd
                        | AggregateFunction::Every | AggregateFunction::BoolOr, [argument]) => {
                        aggregates.push(AggregateExpr::Extremum {
                            slot, maximum: matches!(kind, AggregateFunction::Max | AggregateFunction::BoolOr),
                        });
                        argument
                    }
                    (AggregateFunction::JsonAgg, [argument]) => {
                        let kind = aggregate.function.and_then(|f| sql_types::postgres::builtins::procedure::json_aggregate(f.oid))
                            .ok_or(PlanBuildError::Unsupported)?;
                        aggregates.push(AggregateExpr::JsonAgg {
                            kind, slot, key: None, filter: filter_slot, distinct: aggregate.distinct,
                            structured: json_structured(argument),
                        });
                        argument
                    }
                    (AggregateFunction::ArrayAgg, [argument]) => {
                        let element = argument.sql_type().map(|t| t.oid())
                            .filter(|oid| oid.array_type().is_some() || oid.is_true_array())
                            .ok_or(PlanBuildError::Unsupported)?;
                        let mut order = Vec::new();
                        if local_distinct {
                            let slot = physical_expr::InputSlot(slots.len());
                            for key in &aggregate.order {
                                order.push(PhysicalSortKey { comparison: key.comparison, slot,
                                    descending: key.descending, nulls_first: key.nulls_first });
                            }
                            if order.is_empty() {
                                order.push(PhysicalSortKey { comparison: Default::default(), slot,
                                    descending: false, nulls_first: false });
                            }
                        } else if !aggregate.distinct && !presorted {
                            for key in &aggregate.order {
                                let slot = physical_expr::InputSlot(slots.len());
                                let expr = bindings.expression(&key.expression)?;
                                let mut column = output_column(&key.expression)?;
                                if let Some(test) = &condition {
                                    slots.push(filtered_value(test, expr)?);
                                    column.nullable = true;
                                } else {
                                    slots.push(expr);
                                }
                                columns.push(column);
                                slot_expressions.push(&key.expression);
                                order.push(PhysicalSortKey { comparison: key.comparison, slot, descending: key.descending, nulls_first: key.nulls_first });
                            }
                        }
                        aggregates.push(AggregateExpr::ArrayAgg {
                            slot: physical_expr::InputSlot(slots.len()), element, order, filter: filter_slot, distinct: aggregate.distinct,
                        });
                        argument
                    }
                    (AggregateFunction::StringAgg | AggregateFunction::JsonObjectAgg, [first, second]) => {
                        let next = physical_expr::InputSlot(slot.0 + 1);
                        aggregates.push(if kind == AggregateFunction::StringAgg {
                            AggregateExpr::StringAgg { slot, delimiter: next }
                        } else {
                            AggregateExpr::JsonAgg {
                                kind: aggregate.function.and_then(|f| sql_types::postgres::builtins::procedure::json_aggregate(f.oid))
                                    .ok_or(PlanBuildError::Unsupported)?,
                                slot: next, key: Some(slot), filter: filter_slot, distinct: aggregate.distinct, structured: false,
                            }
                        });
                        let mut column = output_column(first)?;
                        let mut input = bindings.expression(first)?;
                        if let Some(test) = &condition {
                            input = filtered_value(test, input)?;
                            column.nullable = true;
                        }
                        columns.push(column);
                        slots.push(input);
                        slot_expressions.push(first);
                        second
                    }
                    (AggregateFunction::Sum, [argument]) => {
                        aggregates.push(sum_expression(slot, &output_column(argument)?.sql_type, descriptor.sql_type)?);
                        argument
                    }
                    _ => return Err(PlanBuildError::Unsupported),
                };
                (argument, output_column(argument)?)
            }
            expression if !group_keys.is_empty() => {
                let slot = slot_expressions[..group_keys.len()].iter().zip(&columns)
                    .position(|(key, column)| *key == expression && column.sql_type == descriptor.sql_type)
                    .ok_or(PlanBuildError::Unsupported)?;
                aggregates.push(AggregateExpr::GroupKey(physical_expr::InputSlot(slot)));
                continue;
            }
            expression => (expression, descriptor),
        };
        let value = bindings.expression(expression)?;
        if let Some(test) = condition {
            slots.push(filtered_value(&test, value)?);
            columns.push(ColumnDesc { nullable: true, ..column });
        } else {
            slots.push(value);
            columns.push(column);
        }
        slot_expressions.push(expression);
    }
    if !aggregates.is_empty() && (aggregates.len() != target_count || !windows.is_empty()) {
        return Err(PlanBuildError::Unsupported);
    }
    if aggregates.is_empty() && !group_keys.is_empty() && query.group_sets.is_empty() {
        // Even when the final projection references no keys, the group
        // boundary must emit one row per distinct tuple before projection.
        aggregates.push(AggregateExpr::GroupKey(group_keys[0].slot));
    } else if (!query.having.is_empty() || !query.group_sets.is_empty()) && aggregates.is_empty() {
        // A constant projection or HAVING still needs one row per group,
        // including an empty grouping set over an empty input.
        aggregates.push(AggregateExpr::CountAll);
    }
    let mut has_hidden_columns = output.len() > visible_width;
    if !query.order.is_empty() || query.distinct {
        let mut keys = Vec::new();
        for order in &query.order {
            let projected = match &order.expression {
                Expr::OutputRef { index, .. } if index.0 < visible_width => Some(index.0),
                expression => query.projection.iter().map(|item| &item.expression)
                    .chain(hidden_keys.iter().copied()).position(|item| item == expression),
            };
            let slot = if let Some(slot) = projected {
                slot
            } else {
                if (query.distinct && query.distinct_on == 0) || !aggregates.is_empty() {
                    return Err(PlanBuildError::Unsupported);
                }
                let slot = slots.len();
                let expression = &order.expression;
                let program = bindings.expression(expression)?;
                slots.push(program);
                slot_expressions.push(expression);
                columns.push(output_column(&order.expression)?);
                has_hidden_columns = true;
                slot
            };
            keys.push(PhysicalSortKey { comparison: order.comparison, slot: physical_expr::InputSlot(slot), descending: order.descending, nulls_first: order.nulls_first });
        }
        if query.distinct && query.distinct_on == 0 {
            for slot in 0..output.len() {
                if !keys.iter().any(|key| key.slot.0 == slot) {
                    keys.push(PhysicalSortKey { comparison: sql_types::query::SortComparison::Default, slot: physical_expr::InputSlot(slot), descending: false, nulls_first: false });
                }
            }
        }
        ordering = Some(keys);
    }
    order_windows(&mut windows, &query);
    let window_sources = query.target_observer.as_ref().map(|observe| {
        let slots = windows.iter().flat_map(|group| group.rows.iter().chain(&group.aggregates))
            .map(|(slot, window)| (*slot, window.function.oid, window.reference.clone())).collect::<Vec<_>>();
        (observe, slots)
    });
    let mut window_plans = Vec::new();
    // The window specifications outlive all groups. A slot only needs the
    // original key for comparison, including across groups.
    let mut window_keys: Vec<(&Expr, usize)> = Vec::new();
    for group in windows {
        if !group_keys.is_empty() || !aggregates.is_empty() {
            return Err(PlanBuildError::Unsupported);
        }
        let columns_before = slots.len();
        // Volatile values are evaluated at the candidate row on each
        // lookup. The default is only evaluated for a missing target.
        let mut deferred = Vec::with_capacity(group.rows.len());
        for (_, window) in &group.rows {
            let mut defer = |arg: &Expr, ignore_nulls| {
                let expression = projection::rebase(bindings.expression(arg)?, &mut slots, &mut columns)?;
                Ok::<_, PlanBuildError>(physical_plan::WindowInput::Deferred { expression, ignore_nulls })
            };
            let value = window.arguments.first()
                .filter(|arg| arg.is_volatile() && window.function.oid != sql_types::postgres::builtins::procedure::NTILE)
                .map(|arg| defer(arg, window.ignore_nulls)).transpose()?;
            let default = window.arguments.get(2).map(|arg| defer(arg, false)).transpose()?;
            deferred.push((value, default));
        }
        let mut compile_key = |expression, descending, nulls_first| {
            let slot = if let Some(slot) = crate::key_output(&query.projection, expression) {
                slot
            } else if let Some((_, slot)) = window_keys.iter().find(|(key, _)| *key == expression) {
                *slot
            } else {
                let slot = slots.len();
                slots.push(bindings.expression(expression)?);
                columns.push(output_column(expression)?);
                if !expression.is_volatile() {
                    window_keys.push((expression, slot));
                }
                slot
            };
            Ok::<_, PlanBuildError>(PhysicalSortKey { comparison: sql_types::query::SortComparison::Default, slot: physical_expr::InputSlot(slot), descending, nulls_first })
        };
        let partition = group.partition.iter().map(|expression| compile_key(expression, false, false))
            .collect::<Result<Vec<_>, _>>()?;
        let mut keys = partition.clone();
        for order in group.order {
            keys.push(compile_key(&order.expression, order.descending, order.nulls_first)?);
        }
        let peers = keys[partition.len()..].to_vec();
        let redundant = group.order.iter().rev().take_while(|key|
            partition_constant(&key.expression,group.partition,&query.filter)).count();
        keys.truncate(keys.len()-redundant);
        let mut rows = Vec::with_capacity(group.rows.len());
        for ((slot, window), (deferred_value, default)) in group.rows.into_iter().zip(deferred) {
            use physical_plan::{WindowInput, WindowValue};
            use sql_types::postgres::builtins::procedure as proc;
            let mut argument = |index| {
                let arg = window.arguments.get(index).ok_or(PlanBuildError::Unsupported)?;
                Ok::<_, PlanBuildError>(compile_key(arg, false, false)?.slot)
            };
            let streaming = !window.ignore_nulls && deferred_value.is_none();
            let value = || match deferred_value {
                Some(input) => Ok(input),
                None => argument(0).map(|slot| WindowInput::Column { slot, ignore_nulls: window.ignore_nulls }),
            };
            let operation = match window.function.oid {
                proc::ROW_NUMBER => WindowValue::RowNumber,
                proc::RANK => WindowValue::Rank,
                proc::DENSE_RANK => WindowValue::DenseRank,
                proc::PERCENT_RANK => WindowValue::PercentRank,
                proc::CUME_DIST => WindowValue::CumeDist,
                proc::NTILE => WindowValue::Ntile(argument(0)?),
                proc::FIRST_VALUE => WindowValue::First(value()?),
                proc::LAST_VALUE => WindowValue::Last(value()?),
                proc::NTH_VALUE => WindowValue::Nth(value()?, argument(1)?),
                proc::LAG if streaming => WindowValue::Lag(argument(0)?),
                oid @ (proc::LAG | proc::LEAD | proc::LEAD_OFFSET | proc::LEAD_DEFAULT | proc::LAG_OFFSET | proc::LAG_DEFAULT) => {
                    WindowValue::Offset {
                        value: value()?,
                        offset: window.arguments.get(1).map(|_| argument(1)).transpose()?,
                        default,
                        lead: matches!(oid, proc::LEAD | proc::LEAD_OFFSET | proc::LEAD_DEFAULT),
                    }
                }
                _ => return Err(PlanBuildError::Unsupported),
            };
            rows.push((slot, operation));
        }
        let mut frame = if let Some(window) = group.frame {
            let mut offsets = [None, None];
            for (slot, offset) in offsets.iter_mut().zip(&window.frame_offsets) {
                if let Some(offset) = offset {
                    if offset.interval_unit.is_some() { return Err(PlanBuildError::Unsupported); }
                    *slot = Some(compile_key(&offset.value, false, false)?.slot);
                }
            }
            Some(Box::new(physical_plan::WindowFrame {
                unit: window.frame.unit,
                start: window.frame.start,
                end: window.frame.end,
                exclusion: window.frame.exclusion,
                offsets,
                expressions: Vec::new(),
                outputs: Vec::new(),
            }))
        } else { None };
        let mut expressions = Vec::with_capacity(group.aggregates.len());
        let mut outputs = Vec::with_capacity(group.aggregates.len());
        for (output, window) in group.aggregates {
            let json = sql_types::postgres::builtins::procedure::json_aggregate(window.function.oid);
            if json.is_some() || !query.definitions.contains_key(&window.function.oid) {
                let mut condition = None;
                let filter = if let Some(test) = &window.filter {
                    let slot = physical_expr::InputSlot(slots.len());
                    let predicate = bindings.expression(test)?.with_memo_slot(filter_count);
                    filter_count += 1;
                    condition = Some(predicate.clone());
                    slots.push(predicate);
                    columns.push(output_column(test)?);
                    Some(slot)
                } else {None};
                let slot = physical_expr::InputSlot(slots.len());
                for arg in &window.arguments {
                    let mut column = output_column(arg)?;
                    let mut value = bindings.expression(arg)?;
                    if let Some(test) = &condition {
                        value = filtered_value(test, value)?;
                        column.nullable = true;
                    }
                    slots.push(value);
                    columns.push(column);
                }
                if let Some(kind) = json {
                    if window.arguments.len() != 1 + usize::from(kind.object) { return Err(PlanBuildError::Unsupported); }
                    expressions.push(AggregateExpr::JsonAgg {
                        kind, key: kind.object.then_some(slot), slot: physical_expr::InputSlot(slot.0 + usize::from(kind.object)),
                        filter, distinct: false,
                        structured: !kind.object && json_structured(&window.arguments[0]),
                    });
                } else {
                    let types = window.arguments.iter().map(|arg| Ok(output_column(arg)?.sql_type.oid()))
                        .collect::<Result<Vec<_>,PlanBuildError>>()?;
                    let key = (window.function.oid,types,moving_window(window));
                    let program = query.user_aggregates.get(&key).ok_or(PlanBuildError::Unsupported)?.clone();
                    expressions.push(AggregateExpr::User {program,slot,filter,order: Vec::new(),distinct:false,presorted:false});
                }
                outputs.push(output);
                continue;
            }
            let def = query.definitions.get(&window.function.oid).ok_or(PlanBuildError::Unsupported)?;
            let function = match sql_types::postgres::builtins::procedure::extremum(def.transition) {
                Some(true) => AggregateFunction::Max,
                Some(false) => AggregateFunction::Min,
                None => aggregate_kind(window.function.oid)?,
            };
            let expr = if function == AggregateFunction::StringAgg {
                let [value, delimiter] = window.arguments.as_slice() else { return Err(PlanBuildError::Unsupported); };
                let slot = physical_expr::InputSlot(slots.len());
                for argument in [value, delimiter] {
                    slots.push(bindings.expression(argument)?);
                    columns.push(output_column(argument)?);
                }
                AggregateExpr::StringAgg { slot, delimiter: physical_expr::InputSlot(slot.0 + 1) }
            } else if let [value] = window.arguments.as_slice() {
                let slot = physical_expr::InputSlot(slots.len());
                let column = output_column(value)?;
                let expr = match function {
                    AggregateFunction::Count => AggregateExpr::Count(slot),
                    AggregateFunction::ArrayAgg => AggregateExpr::ArrayAgg {
                        slot, element: column.sql_type.oid(), order: Vec::new(), filter: None, distinct: false,
                    },
                    AggregateFunction::Sum => {
                        if let Some(call) = physical_plan::AggregateCall::new(def.clone(), Some(slot)) {
                            AggregateExpr::Call(call)
                        } else {
                            sum_expression(slot, &column.sql_type, columns[output.0].sql_type.clone())?
                        }
                    }
                    AggregateFunction::ScalarTransition if matches!(def.result_type,Oid::ANY_RANGE|Oid::ANY_MULTIRANGE) =>
                        AggregateExpr::Call(physical_plan::AggregateCall::range(&def,slot,&column.sql_type).ok_or(PlanBuildError::Unsupported)?),
                    AggregateFunction::Average | AggregateFunction::Statistic | AggregateFunction::ScalarTransition => AggregateExpr::Call(
                        physical_plan::AggregateCall::new(def.clone(), Some(slot)).ok_or(PlanBuildError::Unsupported)?
                    ),
                    AggregateFunction::Min | AggregateFunction::Max | AggregateFunction::Every
                    | AggregateFunction::BoolAnd | AggregateFunction::BoolOr => AggregateExpr::Extremum {
                        slot, maximum: matches!(function, AggregateFunction::Max | AggregateFunction::BoolOr),
                    },
                    _ => return Err(PlanBuildError::Unsupported),
                };
                slots.push(bindings.expression(value)?);
                columns.push(column);
                expr
            } else if function == AggregateFunction::Count && window.arguments.is_empty() {
                AggregateExpr::CountAll
            } else {
                return Err(PlanBuildError::Unsupported);
            };
            expressions.push(expr);
            outputs.push(output);
        }
        has_hidden_columns |= slots.len() != columns_before;
        // A default RANGE frame needs the same peer boundary as the
        // positional functions in this group. Use one partition and pass.
        if frame.is_none() && !expressions.is_empty() && !rows.is_empty() {
            use sql_types::query::{FrameBound, FrameUnit};
            frame = Some(Box::new(physical_plan::WindowFrame {
                unit: FrameUnit::Range,
                start: FrameBound::UnboundedPreceding,
                end: FrameBound::CurrentRow,
                exclusion: Default::default(),
                offsets: [None, None],
                expressions: Vec::new(),
                outputs: Vec::new(),
            }));
        }
        if let Some(frame) = &mut frame {
            frame.expressions = std::mem::take(&mut expressions);
            frame.outputs = std::mem::take(&mut outputs);
        }
        window_plans.push((rows, expressions, outputs, partition, peers, keys, frame));
    }
    // Reorder comparisons only. Aggregate arguments and output references
    // still address the original projection slots.
    let path = &query.group_path;
    if !query.group_sequence.is_empty() {
        group_keys = query.group_sequence.iter().map(|&i| group_keys[i]).collect();
    } else if !path.is_empty() {
        group_keys = order_group_keys(&group_keys, &slot_expressions, path);
    }
    if !query.hash_group && !query.dependent_keys.is_empty() && query.group_sets.is_empty()
        && !aggregates.iter().any(|a| matches!(a, AggregateExpr::Grouping(_) | AggregateExpr::OrderedSet(_)))
    {
        remove_dependent_keys(&mut aggregates, &mut group_keys, &query.dependent_keys);
    }
    let mut group_order = group_keys.clone();
    // Sort within each group so DISTINCT needs just the previous value,
    // leaving the full stream intact for ordinary aggregates.
    if let Some(keys) = distinct_order {
        if !aggregate_order.is_empty() {
            return Err(PlanBuildError::Unsupported);
        }
        group_order.extend(keys);
    }
    let order_condition = match order_filters {
        Some(mut filters) if filters.len() == 1 => filters.pop(),
        Some(filters) if !filters.is_empty() => Some(physical_expr::PhysicalExpr::try_new(
            physical_expr::PhysicalExprKind::Or(filters), Oid::BOOL.sql_type(),
        )?),
        _ => None,
    };
    for key in aggregate_order {
        // A filtered argument may have been replaced with NULL in its slot.
        let reusable = (filter_count == 0).then(|| slot_expressions.iter().position(|e| **e == key.expression)).flatten();
        let slot = if let Some(test) = &order_condition {
            let slot = physical_expr::InputSlot(slots.len());
            slots.push(filtered_value(test, bindings.expression(&key.expression)?)?);
            columns.push(ColumnDesc { nullable: true, ..output_column(&key.expression)? });
            slot
        } else if let Some(i) = reusable {
            physical_expr::InputSlot(i)
        } else {
            let slot = physical_expr::InputSlot(slots.len());
            slots.push(bindings.expression(&key.expression)?);
            columns.push(output_column(&key.expression)?);
            slot
        };
        group_order.push(PhysicalSortKey { comparison: key.comparison, slot, descending: key.descending, nulls_first: key.nulls_first });
    }
    let aggregate_sources = sources.map(|sources| {
        sources.into_iter().map(|(index, oid, agg, start)| {
            let order = aggregate_order::input_order(agg, &aggregates[index], aggregate_order,
                &group_order, &slot_expressions);
            (physical_expr::InputSlot(index), oid, super::TargetOrigin::Aggregate {
                filter: agg.filter.as_ref().map(|_| physical_expr::InputSlot(start)),
                star: agg.arguments.is_empty(),
                order,
            })
        }).collect::<Vec<_>>()
    });
    let group_presorted = group_order.iter().zip(path).take_while(|(key, expr)| {
        !key.descending && !key.nulls_first && key.comparison == Default::default()
            && slot_expressions.get(key.slot.0).is_some_and(|e| e == expr)
    }).count();
    let mut root = input;
    if !filter.is_empty() {
        root = Operator::Filter { input: Box::new(root), predicates: physical_expr::ExpressionGroup::predicates(filter)};
    }
    // Preserve physical identity through ORDER BY, even for a hidden row key.
    let lock = query.lock.map(|(inputs, policy)| {
        let marks = inputs.into_iter().map(|key| {
            let start = slots.len();
            for (slot, ty) in key.components {
                slots.push(physical_expr::PhysicalExpr::input(physical_expr::InputSlot(slot), ty.clone()));
                columns.push(ColumnDesc::new(ty, false));
            }
            physical_plan::RowMark { source: key.source, slots: start..slots.len() }
        }).collect();
        has_hidden_columns = true;
        (marks, policy)
    });
    // Expand all set targets together. A set that provides a sort key
    // forces the expansion below Sort; otherwise sort the input rows first.
    let expand = slots.iter().any(|expr| expr.contains_set());
    let late_set = expand && (query.distinct_on > 0 || query.input_order.len() < query.order.len())
        && window_plans.is_empty() && slots.iter().enumerate().all(|(i, expr)| {
            !expr.contains_set() || query.final_outputs.contains(&i)
        });
    let deferred = if !query.final_outputs.is_empty() && grouped.is_none() && lock.is_none()
        && (!expand || late_set) {
        let layout = if window_plans.is_empty() { columns.clone() } else { output.clone() };
        let targets = projection::defer_outputs(&mut slots, &mut columns, &layout, query.final_outputs)?;
        Some((targets, layout))
    } else { None };
    root = if slots.iter().any(|expr| expr.contains_set()) {
        // A record-valued set needs a composite result slot of its own.
        // A grouping expression is evaluated below aggregation. Group
        // the expanded rows, keeping each key tied to its original slot.
        let grouped_set = slots.iter().enumerate().any(|(i, expr)| {
            expr.contains_set() && !group_keys.iter().any(|key| key.slot.0 == i)
        });
        if (!aggregates.is_empty() && grouped_set) || !window_plans.is_empty() || lock.is_some()
            || slots.iter().any(|expr| matches!(expr.kind(),
                physical_expr::PhysicalExprKind::SessionCall { function, .. }
                    if function.returns_set() && !function.output_fields().is_empty()
                        && expr.result_type().record_fields().is_none()))
        {
            return Err(PlanBuildError::Unsupported);
        }
        projection::expand_sets(root, slots, &columns)?
    } else {
        let expressions = if filter_count == 0 {
            share_projection(slots, &columns)?
        } else {
            Projection::bind(slots, &columns, filter_count)?
        };
        Operator::Projection { input: Box::new(root), expressions }
    };
    let mut output = RowLayout::new(output);
    let post_group=grouped;let grouped = !aggregates.is_empty();
    if grouped || !window_plans.is_empty() || ordering.is_some() {
        let input_layout = Arc::new(RowLayout::new(columns));
        if let Some((observe, sources)) = window_sources {
            for (slot, oid, name) in sources {
                observe(&input_layout, slot, oid, super::TargetOrigin::Window(name));
            }
        }
        if grouped {
            if let (Some(observe), Some(sources)) = (&query.target_observer, aggregate_sources) {
                for (slot, oid, origin) in sources {
                    observe(&input_layout, slot, oid, origin);
                }
            }
            let mut sets = Vec::with_capacity(query.group_sets.len());
            for members in &query.group_sets {
                let mut order = members.iter().map(|&i| group_keys.get(i).copied()
                    .ok_or(PlanBuildError::Unsupported)).collect::<Result<Vec<_>, _>>()?;
                order.extend_from_slice(&group_order[group_keys.len()..]);
                sets.push(physical_plan::GroupingSet { order, key_count: members.len() });
            }
            let ordered_groups = !group_keys.is_empty() && (
                group_presorted == group_order.len() || ((query.fixed_group || query.input_order.len() == group_keys.len())
                    && group_order.len() == group_keys.len()));
            let hashed = query.hash_group && !ordered_groups && sets.is_empty()
                && !group_keys.is_empty() && group_order.len() == group_keys.len()
                && group_keys.iter().all(|k| input_layout.column(k.slot.0)
                    .is_some_and(|c| physical_plan::hashable_group_column(&c.sql_type)
                        || (query.hash_record && c.sql_type.is_composite())));
            if hashed && !query.dependent_keys.is_empty()
                && !aggregates.iter().any(|a| matches!(a, AggregateExpr::Grouping(_) | AggregateExpr::OrderedSet(_)))
            {
                remove_dependent_keys(&mut aggregates, &mut group_keys, &query.dependent_keys);
            }
            let mut presorted = group_presorted;
            if !hashed && !ordered_groups && sets.is_empty() && !query.distinct && post_group.is_none()
                && !expand && window_plans.is_empty() && group_order.len() == group_keys.len()
                && !group_keys.is_empty() && !query.group_keys.is_empty()
            {
                if let Some(keys) = ordering.as_deref() {
                    if let Some(order) = aggregate_order::group_prefix(&group_keys, keys, &aggregates) {
                        presorted = matching_order(&group_order[..presorted], &order);
                        group_order = order.clone();
                        group_keys = order;
                        // Parallel collection planning may replace this sorted
                        // group by an unordered hash finalization. Keep the
                        // required order until grouped_in_order can check the
                        // final physical path.
                        if !aggregates.iter().any(|a| matches!(a, AggregateExpr::ArrayAgg { .. }
                            | AggregateExpr::StringAgg { .. } | AggregateExpr::User { .. })) {
                            ordering = None;
                        }
                    }
                }
            }
            if !hashed && sets.is_empty() && !group_order.is_empty() && !ordered_groups {
                root = Operator::Sort {
                    presorted, window_order: false,
                    input: Box::new(root),
                    input_layout: input_layout.clone(),
                    keys: group_order,
                };
            }
            root = Operator::Aggregate {
                hashed,
                input: Box::new(root),
                input_layout: input_layout.clone(),
                keys: group_keys,
                sets,
                expressions: aggregates,
            };
            if !group_probes.is_empty() {
                root = Operator::ScalarApply {
                    outer: Box::new(root),
                    probes: group_probes.into_iter().map(|(_, probe)| probe).collect(),
                };
            }
        }
        let window_order = !window_plans.is_empty();
        // The index may deliver more keys than the first window needs.
        // Keep all of them until an actual sort replaces the ordering.
        let mut sorted_by = Vec::<PhysicalSortKey>::new();
        if let Some((_, _, _, partition, _, keys, _)) = window_plans.first() {
            // Only infer a global order here. Keep the explicit partition sort
            // unless the planner has verified its partition keys as well.
            if query.window_presorted || partition.is_empty() && grouped_window::ordered_input(&root, keys) {
                sorted_by.clone_from(keys);
            }
        }
        if sorted_by.is_empty() && window_order && !project_windows && !query.window_presorted {
            if let Some(keys) = &ordering {
                for &position in &query.input_order {
                    sorted_by.push(*keys.get(position).ok_or(PlanBuildError::Unsupported)?);
                }
            }
        }
        for (rows, expressions, outputs, partition, peers, keys, frame) in window_plans {
            // Each window preserves its input ordering. A later clause
            // needing just a prefix can reuse it, even with a different frame.
            let presorted = matching_order(&sorted_by, &keys);
            if presorted < keys.len() {
                sorted_by.clone_from(&keys);
                root = Operator::Sort { presorted, window_order: true, input: Box::new(root), input_layout: input_layout.clone(), keys };
            }
            if !expressions.is_empty() {
                root = Operator::WindowAggregates {
                    conditions: Default::default(),
                    input: Box::new(root),
                    input_layout: input_layout.clone(),
                    partition: partition.clone(), peers: peers.clone(),
                    expressions, outputs,
                };
            }
            if !rows.is_empty() || frame.is_some() {
                root = Operator::WindowRows {
                    conditions: Default::default(),
                    frame,
                    input: Box::new(root),
                    input_layout: input_layout.clone(),
                    partition, peers,
                    outputs: rows,
                };
            }
        }
        if let Some((inputs, expressions, predicates)) = post_group {
            if delay_group && !expressions.iter().any(|e| e.contains_set()) {
                // Only commute the projection with Sort if every key is an
                // unmodified aggregate output. A key that needs computation
                // (including a volatile one) must still be evaluated first.
                let keys = ordering.as_ref().and_then(|keys| keys.iter().map(|key| {
                    let slot = expressions.get(key.slot.0)?.input_slot()?;
                    Some(PhysicalSortKey { slot, ..*key })
                }).collect::<Option<Vec<_>>>());
                if let Some(keys) = keys.filter(|keys| !keys.is_empty()) {
                    let cols = inputs.iter().map(output_column).collect::<Result<Vec<_>,_>>()?;
                    root = Operator::Sort { presorted: 0, window_order: false, input: Box::new(root),
                        input_layout: Arc::new(RowLayout::new(cols)), keys };
                    ordering = None;
                }
            }
            // This projection may renumber or replace the ordering slots.
            sorted_by.clear();
            if !predicates.is_empty() {
                root = Operator::Filter { input: Box::new(root), predicates: physical_expr::ExpressionGroup::predicates(predicates)};
            }
            // HAVING consumes one row per group. Expand any SRFs in the
            // final expressions only after it has accepted the group.
            root = projection::expand_sets(root, expressions, output.columns())?;
        }
        if let Some(keys) = ordering {
            let input_layout = if grouped || project_windows { Arc::new(output.clone()) } else { input_layout };
            let distinct_keys = if query.distinct_on > 0 {
                Some(keys.get(..query.distinct_on).ok_or(PlanBuildError::Unsupported)?.to_vec())
            } else {
                query.distinct.then(|| keys.clone())
            };
            // DISTINCT ON must keep the first row in the requested order.
            let hash = query.hash_distinct && query.distinct && query.distinct_on == 0
                && !keys.is_empty() && input_layout.len() == keys.len()
                && (query.order.is_empty() || keys.len() == 1)
                && input_layout.columns().iter().all(|c| physical_plan::hashable_group_column(&c.sql_type)
                    || query.hash_record && c.sql_type.is_composite());
            if hash {
                let mut groups = Vec::new();
                let expressions = (0..input_layout.len()).map(|i| {
                    let original = &query.projection[i].expression;
                    let first = crate::key_output(&query.projection, original).unwrap_or(i);
                    let key = keys[first];
                    if query.fixed_distinct == Some(first) {
                        return AggregateExpr::Dependent(key.slot);
                    }
                    if !groups.iter().any(|k: &PhysicalSortKey| k.slot == key.slot) { groups.push(key); }
                    AggregateExpr::GroupKey(key.slot)
                }).collect();
                root = Operator::Aggregate {
                    hashed: query.hash_record || query.fixed_distinct.is_some(),
                    input: Box::new(root), input_layout: input_layout.clone(), keys: groups.clone(),
                    sets: if query.hash_record || query.fixed_distinct.is_some() { Vec::new() } else {
                        vec![physical_plan::GroupingSet { key_count: groups.len(), order: groups }]
                    },
                    expressions,
                };
            }
            // The scan order can only survive window processing if it
            // also satisfies each intervening window sort.
            let mut order = if window_order { Vec::new() } else { query.input_order };
            let presorted = if window_order && !hash {
                let prefix = matching_order(&sorted_by, &keys);
                order.extend(0..prefix);
                prefix
            } else { order.len() };
            order.extend((0..keys.len()).filter(|i| !order[..presorted].contains(i)).collect::<Vec<_>>());
            let restore = order.iter().take(query.requested_order)
                .enumerate().any(|(i, &position)| i != position);
            let requested = if restore {
                keys.get(..query.requested_order).ok_or(PlanBuildError::Unsupported)?.to_vec()
            } else { Vec::new() };
            if presorted < keys.len() && (!hash || !query.order.is_empty()) {
                let keys = order.into_iter().map(|i| keys[i]).collect();
                root = Operator::Sort { presorted, window_order, input: Box::new(root), input_layout: input_layout.clone(), keys };
            }
            if let Some(keys) = distinct_keys.filter(|_| !hash) {
                root = Operator::Distinct { input: Box::new(root), input_layout: input_layout.clone(), keys };
            }
            if restore {
                root = Operator::Sort { presorted: 0, window_order, input: Box::new(root), input_layout, keys: requested };
            }
        }
    }
    if let Some((marks, policy)) = lock {
        root = Operator::LockRows { input: Box::new(root), marks, policy };
    }
    if let Some((targets, layout)) = deferred {
        root = if late_set {
            projection::expand_sets(root, targets, &layout)?
        } else {
            let expressions = share_projection(targets, &layout)?;
            Operator::Projection { input: Box::new(root), expressions }
        };
    }
    root = apply_limit(root, limit);
    if has_hidden_columns {
        if output.columns().len() > visible_width {
            output = RowLayout::new(output.columns()[..visible_width].to_vec());
        }
        root = Operator::Projection {
            input: Box::new(root),
            expressions: Projection::Prefix(visible_width),
        };
    }
    let output = if hidden_keys.is_empty() {
        output
    } else {
        RowLayout::new(output.columns()[..visible_width].to_vec())
    };
    Ok(PlannedBlock {
        plan: PhysicalPlan { root, output },
        parameter_types: bindings.parameter_types(),
        output_columns: query.projection,
    })
}

// Rewrites can change the expression tree. The bound target still defines
// its output, including a typed NULL or a result with no rows.
fn check_result_type(ty: &SqlType, expression: &Expr) -> Result<(), PlanBuildError> {
    if ty.oid() == Oid::RECORD && matches!(expression, Expr::Column(_) | Expr::OuterColumn { .. }) {
        return Ok(());
    }
    if ty.oid() == Oid::RECORD
        && matches!(expression, Expr::Call { sql: Some(def), .. }
            if def.routine_call().is_some() && def.result.oid() == ty.oid()
                && (!def.returns_set
                    || !expression.output_fields().is_empty()
                    || matches!(def.body, query::FunctionBody::SqlQuery { .. })))
    {
        return Ok(());
    }
    check_declaration(ty)
}

pub fn target_column(item: &TargetEntry<'_>) -> Result<ColumnDesc, PlanBuildError> {
    check_projection(&item.expression)?;
    if let Some(declaration) = &item.sql_type {
        check_result_type(declaration, &item.expression)?;
        return Ok(ColumnDesc::new(declaration.clone(), item.expression.nullable()));
    }
    item.expression.projection_column().ok_or(PlanBuildError::Unsupported)
}

// A catalog declaration can be valid before its scalar kernel is installed.
// Reject it when constructing an executable plan, even for LIMIT 0.
fn check_declaration(declaration: &SqlType) -> Result<(), PlanBuildError> {
    if !declaration.supports_value() {
        return Err(PlanBuildError::Unsupported);
    }
    Ok(())
}

// Tuple and binary operands can occur inside predicates.
fn check_projection(expression: &Expr) -> Result<(), PlanBuildError> {
    if matches!(expression, Expr::Row(_))
        || matches!(expression, Expr::Literal(literal)
            if literal.form == query::LiteralForm::Hex && literal.return_type.is_binary_string())
    {
        return Err(PlanBuildError::Unsupported);
    }
    Ok(())
}

pub(super) fn output_column(expression: &Expr) -> Result<ColumnDesc, PlanBuildError> {
    check_projection(expression)?;
    expression
        .projection_column()
        .ok_or(PlanBuildError::Unsupported)
}



#[cfg(test)]
mod tests {
    use sql_types::Oid;
    use query::{Var, Comparison, Expr, Predicate, RelationIndex, ColumnRef};

    use values::ScalarValue;
    use super::PhysicalExprBuilder;
    use charset::TextCollation;

    #[test]
    fn postgres_substring_uses_character_positions_and_strict_arguments() {
        physical_expr::with_test_context(|context| {
            use query::BoundParameter;
            use sql_types::postgres::{builtins::procedure, routines::routine};

            let compile = |oid| {
                let procedure = routine(oid).unwrap();
                let operands = procedure.args.iter().enumerate().map(|(index, ty)| {
                    Expr::Parameter(BoundParameter::Prepare {
                        index,
                        sql_type: Some(ty.sql_type()),
                    })
                }).collect();
                PhysicalExprBuilder::new(&[]).expression(&Expr::Call {
                    sql: None,
                    function: procedure.into(),
                    operands,
                    return_type: procedure.result.sql_type(),
                    nullable: true,
                }).unwrap()
            };
            let text = |value: &str| ScalarValue::text(value.as_bytes().into(), TextCollation::C).unwrap();
            let int = ScalarValue::integer;
            let null = ScalarValue::NULL;
            let input = "Aé😀Z";
            for oid in [procedure::SUBSTR_TEXT_INT4, procedure::SUBSTRING_TEXT_INT4] {
                let program = compile(oid);
                let eval = |start| program.evaluate_without_row(&[text(input), int(start)], context);
                assert_eq!(program.result_type(), &Oid::TEXT.sql_type());
                assert_eq!(eval(i32::MIN), Ok(text(input)));
                assert_eq!(eval(0), Ok(text(input)));
                assert_eq!(eval(2), Ok(text("é😀Z")));
            }
            for oid in [procedure::SUBSTR_TEXT_INT4_INT4, procedure::SUBSTRING_TEXT_INT4_INT4] {
                let program = compile(oid);
                let eval = |value, start, length| program.evaluate_without_row(&[value, start, length], context);
                for (start, length, expected) in [
                    (i32::MIN, 3, ""), (-1, 3, "A"), (0, 3, "Aé"), (2, 2, "é😀"),
                    (2, 0, ""), (2, i32::MAX, "é😀Z"), (i32::MAX, 2, ""),
                ] {
                    assert_eq!(eval(text(input), int(start), int(length)), Ok(text(expected)));
                }
                assert_eq!(eval(null.clone(), int(1), int(-1)), Ok(null.clone()));
                assert_eq!(eval(text(input), null.clone(), int(-1)), Ok(null.clone()));
                assert_eq!(eval(text(input), int(1), null.clone()), Ok(null.clone()));
                let error: error::Error = eval(text(input), int(99), int(-1)).unwrap_err().into();
                let diagnostic = error.downcast_ref::<sql_error::Diagnostic>().unwrap();
                assert_eq!(diagnostic.state.code(), "22011");
                assert_eq!(diagnostic.message, "negative substring length not allowed");
            }
        })
    }

    #[test]
    fn numeric_casts_apply_each_use_site_without_constraining_the_parameter() {
        physical_expr::with_test_context(|context| {
            use query::{BoundParameter, Function};
            use sql_types::SqlType;
            use values::decimal::Decimal;

            let parameter = Oid::NUMERIC.sql_type();
            let cast = |return_type| Expr::Call {
                sql: None,
                function: Function::Cast,
                operands: Box::new([Expr::Parameter(BoundParameter::Prepare {
                    index: 0,
                    sql_type: Some(parameter.clone()),
                })]),
                return_type,
                nullable: true,
            };
            let mut compiler = PhysicalExprBuilder::new(&[]);
            let source = ScalarValue::decimal(Decimal::from_sql_text(b"1.235").unwrap()).unwrap();
            for (scale, expected) in [(2, "1.24"), (3, "1.235")] {
                let target = SqlType::numeric(9, scale).unwrap();
                let expr = compiler.expression(&cast(target.clone())).unwrap();
                let eval = |value| expr.evaluate_without_row(&[value], context);
                let result = eval(source.clone()).unwrap();
                assert_eq!(expr.result_type(), &target);
                assert_eq!(
                    result.as_decimal().unwrap().unwrap().to_sql_text(),
                    expected
                );
                assert_eq!(eval(ScalarValue::NULL), Ok(ScalarValue::NULL));
                let overflow = Decimal::from_sql_text(b"9999999.995").unwrap();
                let error = eval(ScalarValue::decimal(overflow).unwrap()).unwrap_err();
                let physical_expr::Error::Function(report) = error else {
                    panic!("expected numeric overflow diagnostic, got {error:?}");
                };
                assert_eq!(report.state, sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
                assert_eq!(report.message, "numeric field overflow");
                assert_eq!(report.detail, Some(format!(
                    "A field with precision 9, scale {scale} must round to an absolute value less than 10^{}.",
                    9 - scale,
                )));
            }
            assert_eq!(compiler.parameter_types().get(&0), Some(&parameter));
        })
    }

    fn target(expression: Expr, ty: sql_types::SqlType) -> query::TargetEntry<'static> {
        query::TargetEntry {
            sql_type: Some(ty),
            expression,
            source_name: Default::default(),
            original_name: None,
            display_name: Default::default(),
            from_star: false,
            explicit_alias: false,
            parameter_template: None,
        }
    }

    #[test]
    fn output_keeps_bound_declarations_when_rewritten_to_null_or_empty() {
        use super::{project_query, ProjectionSpec};
        use physical_plan::Operator;
        use sql_types::{Oid, SqlType};

        let targets = [
            Oid::BOOL.sql_type(),
            Oid::OID.sql_type(),
            Oid::VARCHAR.declared(20).unwrap(),
            SqlType::numeric(9, 2).unwrap(),
            Oid::NUMERIC.sql_type(),
        ];
        let projection = targets
            .iter()
            .map(|ty| target(Expr::Null, ty.clone()))
            .collect();
        let spec = ProjectionSpec {
            projection,
            ..Default::default()
        };
        let built =
            project_query::<(), ()>(spec, PhysicalExprBuilder::new(&[]), Operator::OneRow, crate::RowLimit { count: Some(0), offset: 0 }).unwrap();
        for (index, expected) in targets.iter().enumerate() {
            let column = built.plan.output.column(index).unwrap();
            assert_eq!(&column.sql_type, expected);
            assert!(column.nullable);
        }
    }

    #[test]
    fn integer_token_boundaries_select_registered_types_before_projection() {
        physical_expr::with_test_context(|context| {
            let eval = |expr| {
                let compiled = PhysicalExprBuilder::new(&[]).expression(&expr).unwrap();
                assert_eq!(compiled.result_type(), expr.return_type());
                compiled.evaluate_with_context(&[], context).unwrap()
            };
            let signed = |value| Expr::SignedInteger {
                value,
                length: 10,
                precision: 10,
            };
            let unsigned = |value| Expr::UnsignedInteger {
                value,
                length: 19,
                precision: 19,
            };
            // The binder folds a leading minus into the integer or decimal literal.
            let below_bigint = Expr::Literal(Box::new(query::Literal {
                bytes: Box::from(b"-9223372036854775809".as_slice()),
                form: query::LiteralForm::Decimal,
                return_type: sql_types::SqlType::decimal(19, 0).unwrap(),
            }));
            assert_eq!(
                eval(signed(i32::MAX.into())),
                ScalarValue::integer(i32::MAX)
            );
            assert_eq!(eval(signed(i64::MAX)), ScalarValue::bigint(i64::MAX));
            let boundary = i64::MIN.unsigned_abs();
            assert_eq!(
                eval(signed(i64::MIN)),
                ScalarValue::bigint(i64::MIN)
            );
            for (expr, expected) in [
                (unsigned(boundary), "9223372036854775808"),
                (below_bigint, "-9223372036854775809"),
            ] {
                let result = eval(expr);
                assert_eq!(
                    result.as_decimal().unwrap().unwrap().to_sql_text(),
                    expected
                );
            }
        })
    }

    #[test]
    fn narrow_arithmetic_overflow_is_checked_before_the_outer_call() {
        physical_expr::with_test_context(|context| {
            use query::BoundParameter;
            use sql_types::postgres::{builtins::procedure, routines::routine};

            let parameter = |index| Expr::Parameter(BoundParameter::Prepare {
                index,
                sql_type: Some(Oid::INT4.sql_type()),
            });
            let call = |oid, left, right| Expr::Call {
                sql: None,
                function: routine(oid).unwrap().into(),
                operands: Box::new([left, right]),
                return_type: Oid::INT4.sql_type(),
                nullable: true,
            };
            let sum = call(procedure::INT4PL, parameter(0), parameter(1));
            let difference = call(procedure::INT4MI, sum, parameter(1));
            let expression = PhysicalExprBuilder::new(&[]).expression(&difference).unwrap();
            let evaluate = |value| {
                let values = [ScalarValue::integer(value), ScalarValue::integer(1)];
                expression.evaluate_without_row(&values, context)
            };
            assert_eq!(evaluate(42), Ok(ScalarValue::integer(42)));
            assert_eq!(evaluate(i32::MAX), Err(physical_expr::Error::SignedOutOfRange {
                width: sql_types::IntegerWidth::I32,
                value: i128::from(i32::MAX) + 1,
            }));
        })
    }

    #[test]
    fn convert_using_preserves_target_type_and_input_bytes() {
        physical_expr::with_test_context(|context| {
            use query::BoundParameter;
            use sql_types::SqlType;

            let bytes = "水".as_bytes();
            let target = SqlType::varchar(3, TextCollation::C);
            let expression = Expr::ConvertCharset {
                value: Box::new(Expr::Parameter(BoundParameter::Prepare {
                    index: 0,
                    sql_type: Some(Oid::BYTEA.sql_type()),
                })),
                return_type: target.clone(),
            };
            let compiled = PhysicalExprBuilder::new(&[]).expression(&expression).unwrap();
            let evaluate = |value| compiled.evaluate_without_row(&[value], context);
            let expected = ScalarValue::text(bytes.into(), TextCollation::C).unwrap();
            assert_eq!(compiled.result_type(), &target);
            assert_eq!(evaluate(ScalarValue::binary(bytes.into())), Ok(expected));
            assert_eq!(evaluate(ScalarValue::NULL), Ok(ScalarValue::NULL));
        })
    }

    #[test]
    fn grouped_literals_use_the_bound_result_type() {
        use super::{project_query, ProjectionSpec};
        use physical_plan::{Operator, Projection, ProjectionItem};

        let number = Expr::UnsignedInteger {
            value: u64::MAX,
            length: 20,
            precision: 20,
        };
        let spec = ProjectionSpec {
            projection: vec![target(number.clone(), Oid::NUMERIC.sql_type())],
            group_keys: vec![query::SortKey {
                comparison: sql_types::query::SortComparison::Default,
                expression: number,
                descending: false,
                nulls_first: false,
            }],
            ..Default::default()
        };
        let plan =
            project_query::<(), ()>(spec, PhysicalExprBuilder::new(&[]), Operator::OneRow, crate::RowLimit::default())
                .unwrap()
                .plan;
        let Operator::Aggregate { input, input_layout, .. } = plan.root else {
            panic!()
        };
        let Operator::Sort { input, .. } = *input else {
            panic!()
        };
        let Operator::Projection {
            expressions: Projection::Expressions { items, .. },
            ..
        } = *input
        else {
            panic!()
        };
        let [ProjectionItem::Constant(result)] = items.as_slice() else {
            panic!()
        };
        assert_eq!(input_layout.column(0), plan.output.column(0));
        assert_eq!(plan.output.column(0).unwrap().sql_type, Oid::NUMERIC.sql_type());
        assert_eq!(
            result.as_decimal().unwrap().unwrap().to_sql_text(),
            u64::MAX.to_string()
        );
    }

    #[test]
    fn parameter_binding_preserves_numeric_modifiers_and_rejects_opaque_types() {
        use query::BoundParameter;
        use sql_types::{SqlType, Oid};

        for ty in [
            SqlType::numeric(300, 2).unwrap(),
            SqlType::numeric(9, -1).unwrap(),
            SqlType::numeric(3, 5).unwrap(),
        ] {
            let param = Expr::Parameter(BoundParameter::Prepare {
                index: 0,
                sql_type: Some(ty.clone()),
            });
            let expression = PhysicalExprBuilder::new(&[]).expression(&param).unwrap();
            assert_eq!(expression.result_type(), &ty);
        }
        let param = Expr::Parameter(BoundParameter::Prepare {
            index: 0,
            sql_type: Some(SqlType::opaque(Oid(13071), 13, Oid::INVALID).unwrap()),
        });
        assert!(matches!(
            PhysicalExprBuilder::new(&[]).expression(&param),
            Err(super::PlanBuildError::Unsupported)
        ));
    }

    #[test]
    fn shared_scalar_program_filters_text_and_projects_by_physical_id() {
        physical_expr::with_test_context(|context| {
            let rule = TextCollation::C;
            let text = |id| {
                Expr::Column(ColumnRef::Column(Var {
                    relation: RelationIndex(0),
                    identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(
                        id,
                    )),
                    generated: false,
                    column_type: sql_types::ColumnDesc::new(
                        ::sql_types::postgres::Oid::VARCHAR.declared(20).unwrap(),
                        true,
                    ),
                    width: catalog_types::ColumnWidth::Default,
                }))
            };
            let text_type = rule;
            let mut compiler = PhysicalExprBuilder::new(&[19, 21, 16]);
            let equivalent = compiler.predicate(&Predicate::Compare {
                comparison_type: query::ComparisonType::Text(rule),
                operator: query::ComparisonOperator::Native(Comparison::Eq), left: text(16), right: text(21),
            }).unwrap();
            let projection = compiler.expression(&text(16)).unwrap();
            let mut row = [ScalarValue::bigint(5), ScalarValue::text(b"e"[..].into(), text_type).unwrap(),
                ScalarValue::text("É ".as_bytes().into(), text_type).unwrap()];
            assert_eq!(equivalent.evaluate_with_context(&row, context).unwrap().truth(), Ok(values::Truth::False));
            row[1] = row[2].clone();
            assert_eq!(equivalent.evaluate_with_context(&row, context).unwrap().truth(), Ok(values::Truth::True));
            assert_eq!(projection.evaluate_with_context(&row, context).unwrap(), row[2]);
        })
    }
}
