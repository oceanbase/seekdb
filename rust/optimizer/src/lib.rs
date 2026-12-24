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

//! Build the logical tree, apply registered rules and select the physical operators.

mod cte;
pub use cte::prune_scalar_outputs;
mod grouping;
mod existence;
pub mod fixed_exists;
pub mod joined_exists;
pub mod witness;
pub mod constant_join;
mod scalar_projection;
mod collapse;
pub use collapse::collapse_from;
mod singleton;
pub use singleton::grouped_scan;
mod logical_plan;
#[cfg(test)]
mod tests;
pub mod logical_optimizer;
pub use logical_optimizer::Optimizer;
pub mod physical_planner;
pub mod plan;
pub use plan::OptimizedPlan;
pub use physical_planner::PlanCatalog;

pub use physical_planner::scan::access;

pub use logical_plan::{JoinScope, LogicalPlan, RecursiveAnchor, RowLimit, RowProbe, ScalarProbe, SubqueryTest, Unsupported, WorkTable};

use query::{Expr, Predicate, SubqueryKind, Query, RangeTableEntry, JoinKind, RelationIndex, SetInput, Source};
use sql_types::query::SetOperator;

/// Consume the bound query and its authorized catalog bindings before codegen.
pub fn optimize<'sql, C: PlanCatalog>(
    mut query: Query<'sql>,
    catalog: &mut C,
    parallel: bool,
    optimizer: &Optimizer,
) -> Result<OptimizedPlan<'sql, C::Table, C::Index>, C::Error> {
    let unused = cte::localize(&mut query)?;
    let mut logical = logical_plan(query)?;
    optimizer.rewrite(&mut logical)?;
    for source in unused {
        catalog.discard(&source)?;
    }
    physical_planner::plan(logical, catalog, parallel)
}

pub fn logical_plan(query: Query<'_>) -> Result<LogicalPlan<'_>, Unsupported> {
    optimize_block(query, false)
}

fn optimize_block(mut query: Query<'_>, lateral: bool) -> Result<LogicalPlan<'_>, Unsupported> {
    if query.options.calc_found_rows
        || query.options.straight_join
        || query
            .grouping
            .as_ref()
            .is_some_and(|group| group.rollup)
    {
        return Err(Unsupported);
    }
    let join_scope = JoinScope::from_query(&query);
    query.inline_window_subqueries();
    singleton::pull_up(&mut query);
    witness::pull_up(&mut query);
    joined_exists::pull_up(&mut query);
    constant_join::pull_up(&mut query);
    grouping::add_dependent_keys(&mut query);
    let single_group = query.options.distinct && query.set.is_none() && fixed_distinct_keys(&query);
    let mut distinct = query.options.distinct;
    // The semi-join path has a single, flat inner scan. Nested and
    // sibling subqueries need independent probes on the current row.
    let probes = query.subqueries.len() > 1
        || query.subqueries.iter().any(|child| !child.subqueries.is_empty())
            && (lateral || !independent_membership_chain(&query));
    for predicate in &mut query.filter {
        let cast = project_membership_cast(predicate, &mut query.subqueries);
        nested_membership(predicate, probes || cast);
    }
    for predicate in &mut query.having {
        nested_membership(predicate, true);
    }
    // Projected membership produces a three-valued result for every row.
    // A semi-join would discard the false and unknown rows.
    fn projected_membership(expr: &mut Expr) {
        if let Expr::Predicate(predicate) = expr {
            nested_membership(predicate, true);
        }
        expr.for_each_child_mut(projected_membership);
    }
    if !query.subqueries.is_empty() {
        for item in &mut query.projection {
            projected_membership(&mut item.expression);
        }
    }
    let mut row_tests = RowTests::new(query.subqueries.len());
    if !query.subqueries.is_empty() {
        for item in &mut query.projection {
            projected_row_test(&mut item.expression, &mut row_tests);
        }
        for predicate in &mut query.filter {
            // A correlated aggregate or VALUES branch must be evaluated
            // with the current parent row, including nested subqueries.
            if let Predicate::Compare { left, operator, right: Expr::Quantified { query: sub, any }, .. } = predicate {
                if let Expr::Subquery { index, .. } = **sub {
                    let child = query.subqueries.get(index).ok_or(Unsupported)?;
                    let grouped = child.grouping.is_some() || !child.having.is_empty()
                        || child.projection.iter().any(|c| c.expression.contains_aggregate());
                    // An ordinary derived table nested inside LATERAL can
                    // still inherit ancestors beyond its immediate parent.
                    // A simple scalar key referencing only a more distant
                    // ancestor can be computed once per probe row. The
                    // immediate parent need not be part of the binding.
                    let hashable = lateral && !grouped && simple_subquery(child)
                        && child.filter.is_empty() && !child.options.distinct
                        && matches!(child.relations.as_slice(), [query::RangeTableEntry::Table(_)])
                        && matches!(left, Expr::Column(query::ColumnRef::Column(v))
                            if v.column_type.sql_type.is_signed_integer())
                        && *any && operator.operation() == Some(query::Comparison::Eq)
                        && matches!(child.projection.as_slice(), [p] if ancestor_key(&p.expression));
                    let parameterized = !hashable && (lateral || !independent_probe(child, 1));
                    if (parameterized || child.options.values_list || grouped && matches!(left, Expr::Row(_)))
                        && !independent_probe(child, 0)
                    {
                        // Keep the complete child plan under the parent bindings.
                        // A parameterized row comparison runs for each candidate,
                        // so volatile fields must stay in the row test.
                        if let Some(expr) = take_row_test(predicate, &mut row_tests, parameterized) {
                            *predicate = Predicate::Truth(expr);
                            continue;
                        }
                    }
                }
            }
            if let Predicate::Not(expr) | Predicate::Truth(expr) = predicate {
                projected_row_test(expr, &mut row_tests);
            }
        }
    }
    let targets = probe_kinds(&mut query);
    let mut root = if let Some(set) = query.set.take() {
        distinct = match set.operator {
            SetOperator::Union => true,
            SetOperator::None => return Err(Unsupported),
            _ => false,
        };
        match set.input {
            SetInput::Values { rows, .. } => LogicalPlan::Values { cells: rows },
            SetInput::Compound(branches) => LogicalPlan::Set {
                values: query.options.values_list,
                operator: set.operator,
                branches: branches.into_iter().map(|b| optimize_block(b.query, lateral).map(|p| (p, b.execution))).collect::<Result<_, _>>()?,
            },
            SetInput::Recursive(terms, traversal) => {
                let [anchor, mut step] = *terms;
                // Keep the work-table scan lazy. If there is an additional
                // table, scan it once for each queued row and retain the
                // original range order when binding the step.
                let joined = match step.relations.as_slice() {
                    [RangeTableEntry::WorkingTable { .. }] => None,
                    [RangeTableEntry::Table(_), RangeTableEntry::WorkingTable { .. }]
                    | [RangeTableEntry::WorkingTable { .. }, RangeTableEntry::Table(_)] => {
                        if let Some(Source::Join { kind: query::JoinKind::Inner, keys, conditions, .. }) = step.sources.single_root() {
                            if !keys.is_empty() { return Err(Unsupported); }
                            step.filter.extend(conditions.iter().cloned());
                        } else if step.sources.roots.len() != 2 { return Err(Unsupported); }
                        let position = usize::from(matches!(step.relations[0], RangeTableEntry::WorkingTable { .. }));
                        let RangeTableEntry::Table(table) = step.relations.remove(position) else { return Err(Unsupported) };
                        if table.index_hints.is_some() || table.snapshot.is_some() || table.sampling.is_some()
                            || table.partitions.is_some() || step.lock.is_some() { return Err(Unsupported); }
                        Some((position, table))
                    }
                    _ => return Err(Unsupported),
                };
                if !step.subqueries.is_empty() || !step.common_tables.is_empty()
                    || !query.order.is_empty() || query.limit.is_some()
                    || step.projection.iter().zip(&anchor.projection).any(|(a,b)| a.sql_type != b.sql_type)
                {
                    return Err(Unsupported);
                }
                let Some(RangeTableEntry::WorkingTable { name, alias, .. }) = step.relations.pop() else {
                    return Err(Unsupported);
                };
                return Ok(LogicalPlan::Recursive {
                    traversal: traversal.map(|spec| (spec, query.projection)),
                    anchor: Box::new(RecursiveAnchor {
                        input: optimize_block(anchor, lateral)?,
                        work: WorkTable { name, alias, columns: Vec::new() },
                    }),
                    joined, distinct,
                    filter: step.filter,
                    projection: step.projection,
                });
            }
        }
    } else if !query.subqueries.is_empty() && (lateral || !query.sources.roots.is_empty() || !query.filter.is_empty()
        || query.subqueries.iter().any(|child| child.projection.len() > 1)
        || !row_tests.is_empty() || targets.len() > 1 || targets.contains(&Some(SubqueryKind::Set))
        || targets.contains(&Some(SubqueryKind::Array))) {
        // A projection without FROM evaluates its probes against a single
        // empty row. A LATERAL block still needs that row to carry its
        // parent bindings, even for a single scalar subquery.
        // The semi-join accepts a single input on each side. An EXISTS
        // over a join needs its complete inner plan before testing a row.
        // The two-input semi-join has no slot for a lateral parent.
        if let ([Predicate::Exists { .. }], [child]) =
            (query.filter.as_slice(), query.subqueries.as_mut_slice())
        {
            // An ordinary nonempty GROUP BY produces at least one group
            // exactly when its input is nonempty. Empty grouping sets,
            // HAVING and row offsets can change that answer.
            if child.having.is_empty() && child.limit.is_none() && simple_exists_projection(child)
                && child.grouping.as_ref().is_some_and(|g| !g.rollup && g.sets.is_empty()
                    && !g.keys.is_empty() && g.keys.iter().all(|k| matches!(k.expression, Expr::Column(_))))
            {
                child.grouping = None;
            }
            // EXISTS stops at its first match. A positive literal or
            // LIMIT NULL cannot change that match. Leave OFFSET, dynamic
            // bounds and LIMIT 0 to the original execution path.
            if child.limit.as_ref().is_some_and(|limit| {
                limit.offset.is_none() && !limit.with_ties
                    && limit.count.as_ref().is_some_and(|bound| matches!(bound.expression,
                        Expr::Null | Expr::SignedInteger {value:1..,..}
                            | Expr::UnsignedInteger {value:1..,..}))
            }) && simple_exists_projection(child) {
                child.limit = None;
            }
        }
        let simple_exists = !lateral && query.relations.len() == 1
            && query.subqueries.len() == 1 && query.subqueries[0].relations.len() == 1
            && simple_subquery(&query.subqueries[0])
            && simple_exists_projection(&query.subqueries[0])
            && !matches!(&query.subqueries[0].relations[0], RangeTableEntry::Table(t) if t.sampling.is_some())
            && query.filter.iter().any(|p| matches!(p, Predicate::Exists { .. }));
        let correlation = if lateral { None } else { existence::pull_up(&mut query) };
        let fixed = !lateral && fixed_exists::prove(&query).is_some();
        if targets.iter().all(Option::is_some) && !simple_exists && !fixed && correlation.is_none() {
            let mut outer = source(&mut query)?;
            let probes = plan_probes(&mut query, targets, row_tests)?;
            let probes = attach_source_probes(&mut outer, probes)?;
            if probes.is_empty() {
                outer
            } else {
                if !query.filter.is_empty() {
                    outer = LogicalPlan::Filter { input: Box::new(outer), predicates: std::mem::take(&mut query.filter) };
                }
                LogicalPlan::ScalarApply { outer: Box::new(outer), probes }
            }
        } else {
            subquery_filter(&mut query, correlation)?
        }
    } else if query.subqueries.is_empty() {
        source(&mut query)?
    } else if let Some(child) = query.subqueries.pop() {
        if targets.as_slice() != [Some(SubqueryKind::Scalar)] || !query.filter.is_empty()
            || !query.order.is_empty() || query.grouping.is_some() || distinct {
            return Err(Unsupported);
        }
        LogicalPlan::ScalarSubquery { input: Box::new(optimize_block(child, false)?) }
    } else {
        return Err(Unsupported);
    };
    if let Some(policy) = query.lock.take() {
        let scan = match &mut root {
            LogicalPlan::SubqueryFilter { outer, .. } => outer.as_mut(),
            LogicalPlan::ScalarApply { outer, .. } => match outer.as_mut() {
                LogicalPlan::Filter { input, .. } => input.as_mut(),
                node => node,
            },
            other => other,
        };
        if distinct || !query.having.is_empty() || query.grouping.is_some() || query.projection.iter().any(|col|
            col.expression.contains_aggregate() || matches!(col.expression, Expr::Window(_))) {
            return Err(Unsupported);
        }
        match scan {
            LogicalPlan::Scan { lock, .. } => *lock = Some(policy),
            LogicalPlan::Join { lock, .. } if !query.lock_targets.is_empty() => {
                *lock = Some((std::mem::take(&mut query.lock_targets), policy));
            }
            _ => return Err(Unsupported),
        }
    }
    if !query.common_tables.is_empty() && !matches!(root, LogicalPlan::Inline { .. }) {
        return Err(Unsupported);
    }
    // Fixed distinct keys yield at most one group. Plain DISTINCT has
    // no tie breakers. DISTINCT ON must still pick the requested winner.
    if single_group {
        if query.options.distinct_on == 0 {
            query.order.clear();
        } else {
            query.order.drain(..query.options.distinct_on);
        }
        distinct = false;
    }
    order_derived_union(&mut query, &mut root);
    if !query.filter.is_empty() {
        // An unordered DISTINCT in a derived table need not preserve
        // input order for the outer restriction.
        if let LogicalPlan::Inline { input, .. } = &mut root {
            if let LogicalPlan::Distinct { prefix: 0, unordered_consumer, .. } = input.as_mut() {
                *unordered_consumer = true;
            }
        }
        root = LogicalPlan::Filter {
            input: Box::new(root),
            predicates: query.filter,
        };
    }
    // Counting a derived result or projecting only the same outer tuple
    // for every group cannot observe the order of distinct keys.
    if let LogicalPlan::Inline { input, .. } = &mut root {
        if let LogicalPlan::Distinct { prefix: 0, unordered_consumer, .. } = input.as_mut() {
            use sql_types::postgres::builtins::procedure;
            *unordered_consumer = !query.projection.is_empty() && query.projection.iter().all(|item|
                matches!(&item.expression, Expr::OuterColumn { .. }) ||
                matches!(&item.expression, Expr::Aggregate(a) if a.filter.is_none() && a.order.is_empty()
                    && a.function.is_some_and(|f| f.oid == procedure::COUNT_STAR)));
        }
    }
    let input = Box::new(root);
    let columns = query.projection;
    let mut root = if query.grouping.is_some() || !query.having.is_empty()
        || columns
            .iter()
            .any(|c| c.expression.contains_aggregate())
    {
        LogicalPlan::Aggregate {
            input,
            having: query.having,
            sets: query.grouping.as_mut().map(|g| std::mem::take(&mut g.sets)).unwrap_or_default(),
            keys: query.grouping.map(|g| g.keys).unwrap_or_default(),
            columns,
        }
    } else if columns
        .iter()
        .any(|c| matches!(c.expression, Expr::Window(_)))
    {
        LogicalPlan::Window { input, final_outputs: final_outputs(&columns, &query.order, distinct), columns }
    } else {
        // Ordinary DISTINCT compares every projected column. DISTINCT
        // ON compares an ordering prefix, so non-key sets can expand
        // after choosing the first ordered tuple of each group.
        let after_selection = distinct && query.options.distinct_on > 0
            && columns.iter().any(|p| p.expression.contains_set_returning_call());
        let final_outputs = final_outputs(&columns, &query.order, distinct && !after_selection);
        LogicalPlan::Project { join_scope, input, final_outputs, columns }
    };
    if distinct {
        root = LogicalPlan::Distinct {
            input: Box::new(root),
            prefix: query.options.distinct_on,
            requested_order: query.options.requested_order,
            unordered_consumer: false,
        };
    }
    if !query.order.is_empty() {
        root = LogicalPlan::Order {
            input: Box::new(root),
            keys: query.order,
        };
    }
    if single_group {
        root = LogicalPlan::Limit {
            input: Box::new(root), limit: RowLimit { count: Some(1), offset: 0 },
        };
    }
    if let Some(limit) = query.limit {
        root = match row_limit(&limit) {
            _ if single_group || limit.with_ties => LogicalPlan::Page { input: Box::new(root), limit },
            Ok(limit) => LogicalPlan::Limit { input: Box::new(root), limit },
            Err(_) => LogicalPlan::Page { input: Box::new(root), limit },
        };
    }
    scalar_projection::pull_up(&mut root);
    Ok(root)
}

// An identity projection can request sorted UNION output directly. This
// also retains the sorted representative when equal keys differ in image.
fn order_derived_union(query: &mut Query<'_>, root: &mut LogicalPlan<'_>) {
    if query.order.is_empty() || query.options.distinct || query.grouping.is_some()
        || query.limit.is_some() || !query.filter.is_empty() || !query.having.is_empty()
        || query.order.iter().any(|key| key.comparison != sql_types::query::SortComparison::Default) {
        return;
    }
    let LogicalPlan::Inline { input, lateral: false, .. } = root else { return };
    let LogicalPlan::Distinct { input: distinct, prefix: 0, .. } = &**input else { return };
    let LogicalPlan::Project { columns, input: source, .. } = &**distinct else { return };
    if !matches!(&**source, LogicalPlan::Set { operator: SetOperator::Union, .. })
        || query.projection.len() != columns.len()
        || !query.projection.iter().enumerate().all(|(i, item)| matches!(&item.expression,
            Expr::Column(query::ColumnRef::Column(v)) if v.relation.0 == 0
                && v.identity == query::ColumnIdentity::Output(query::OutputOrdinal(i)))) {
        return;
    }
    // A derived UNION owns its duplicate-elimination key order. The
    // parent can reuse that order only for a leading sequence of keys.
    let Some(keys) = query.order.iter().enumerate().map(|(position, key)| {
        let index = key_output(&query.projection, &key.expression)?;
        if index != position { return None; }
        let mut key = key.clone();
        key.expression = columns.get(index)?.reference(query::OutputOrdinal(index));
        Some(key)
    }).collect::<Option<Vec<_>>>() else { return };
    let child = std::mem::replace(input, Box::new(LogicalPlan::OneRow));
    **input = LogicalPlan::Order { input: child, keys };
    query.order.clear();
}

fn fixed_distinct_keys(query: &Query<'_>) -> bool {
    let prefix = query.options.distinct_on;
    if query.order.len() < prefix || query.grouping.is_some() || !query.having.is_empty()
        || query.projection.iter().any(|c| c.expression.contains_set_returning_call() || c.expression.contains_aggregate())
    {
        return false;
    }
    let fixed = |column: &Expr| {
        if matches!(column, Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. } | Expr::Null | Expr::Boolean(_)) {
            return true;
        }
        if !matches!(column, Expr::Column(_)) {
            return false;
        }
        if column.sql_type().is_some_and(|ty| ty.is_composite()) {
            return query.filter.iter().any(|p| p.fixes_record_key(column));
        }
        column.sql_type().is_some_and(|ty| ty.is_signed_integer())
            && query.filter.iter().any(|predicate| {
                let Predicate::Compare { left, operator, right, .. } = predicate else { return false };
                if operator.operation() != Some(query::Comparison::Eq) { return false; }
                let value = if left == column { right } else if right == column { left } else { return false };
                value.sql_type().is_some_and(|ty| ty.is_signed_integer())
                    && value.is_immutable() && !value.depends_on_row()
            })
    };
    if prefix == 0 {
        !query.projection.is_empty() && query.projection.iter().all(|item| fixed(&item.expression))
    } else {
        query.order[..prefix].iter().all(|key| match &key.expression {
            Expr::OutputRef { index, .. } => query.projection.get(index.0).is_some_and(|item| fixed(&item.expression)),
            expr => fixed(expr),
        })
    }
}

/// An alias or ordinal names a specific output, even for a volatile call.
/// Independently written expressions must not share session reads or writes.
pub fn key_output(columns: &[query::TargetEntry<'_>], expression: &Expr) -> Option<usize> {
    match expression {
        Expr::OutputRef { index, .. } => (index.0 < columns.len()).then_some(index.0),
        _ if expression.is_immutable() => columns.iter().position(|column| column.expression == *expression),
        _ => None,
    }
}

/// Mark whole expression trees for the final projection. Unordered LIMIT is
/// already demand driven. Group and DISTINCT inputs stay before their consumer.
fn final_outputs(columns: &[query::TargetEntry<'_>], order: &[query::SortKey], distinct: bool) -> Vec<usize> {
    if distinct {
        return Vec::new();
    }
    let mut required = vec![false; columns.len()];
    let mut blocking = !order.is_empty();
    let mut require = |key: &Expr| {
        if let Some(index) = key_output(columns, key) {
            required[index] = true;
        }
    };
    for key in order {
        require(&key.expression);
    }
    for column in columns {
        if let Expr::Window(window) = &column.expression {
            blocking = true;
            for key in &window.specification.partition {
                require(key);
            }
            for key in &window.specification.order {
                require(&key.expression);
            }
        }
    }
    if !blocking {
        return Vec::new();
    }
    // A scalar probe belongs to this input row. Materializing it in a
    // sort key slot bypasses the short circuit in CASE and COALESCE.
    fn contains_probe(value: &Expr) -> bool {
        matches!(value, Expr::Subquery { .. }) || value.any_child(contains_probe)
    }
    columns.iter().enumerate().filter_map(|(index, column)| {
        (!required[index] && !matches!(column.expression, Expr::Window(_) | Expr::Column(_))
            && !contains_probe(&column.expression))
            .then_some(index)
    }).collect()
}

fn row_limit(limit: &query::Limit) -> Result<RowLimit, Unsupported> {
    let integer = |value: &query::LimitValue| match value.expression {
        Expr::SignedInteger { value, .. } => u64::try_from(value).map_err(|_| Unsupported),
        Expr::UnsignedInteger { value, .. } => Ok(value),
        _ => Err(Unsupported),
    };
    Ok(RowLimit {
        count: limit.count.as_ref().map(integer).transpose()?,
        offset: limit.offset.as_ref().map(integer).transpose()?.unwrap_or_default(),
    })
}

// A standalone positive IN can consume a projected semi-join as a set.
// Keep probes for correlated, negated and three-valued contexts.
fn independent_membership_chain(q: &Query<'_>) -> bool {
    let [middle] = q.subqueries.as_slice() else { return false };
    let [inner] = middle.subqueries.as_slice() else { return false };
    let key = |p: &Predicate| match p {
        Predicate::Compare { left: Expr::Column(query::ColumnRef::Column(v)), operator,
            right: Expr::Quantified { query, any: true }, .. } =>
            matches!(query.as_ref(), Expr::Subquery { index: 0, width: 1, .. })
                && v.column_type.sql_type.is_signed_integer()
                && operator.operation() == Some(query::Comparison::Eq),
        _ => false,
    };
    q.filter.iter().any(key)
        && matches!(middle.filter.as_slice(), [p] if key(p))
        && matches!(middle.projection.as_slice(), [t] if matches!(t.expression, Expr::Column(_)))
        && matches!(middle.relations.as_slice(), [RangeTableEntry::Table(_)])
        && middle.grouping.is_none() && middle.having.is_empty() && middle.set.is_none()
        && middle.limit.is_none() && middle.lock.is_none() && middle.order.is_empty()
        && !middle.options.distinct && simple_subquery(inner)
        && matches!(inner.relations.as_slice(), [RangeTableEntry::Table(_)])
        && matches!(inner.projection.as_slice(), [t] if t.expression.is_immutable()
            && t.expression.sql_type().is_some_and(|ty| ty.is_signed_integer()))
        && inner.filter.iter().all(Predicate::is_immutable)
        && independent_probe(inner, 0) && independent_probe(middle, 0)
}

// A strict cast is still allowed to return NULL on a non-NULL input.
// Feed the converted values, including NULL, to the membership probe.
// The source column's NOT NULL property cannot justify an anti join.
fn project_membership_cast(predicate: &mut Predicate, children: &mut [Query<'_>]) -> bool {
    use sql_types::Oid;
    let Predicate::Compare { left, operator, right: Expr::Quantified { query, any }, .. } = predicate
        else { return false };
    let Expr::Call { function: query::Function::Sql { .. }, operands, sql: Some(def), return_type, .. } =
        &mut **query else { return false };
    if def.volatility != sql_types::postgres::routines::Volatility::Immutable
        || def.returns_set || return_type.oid() != Oid::TEXT
        || left.try_return_type().map(|ty| ty.oid()) != Some(Oid::TEXT)
        || !matches!((operator.operation(), *any),
            (Some(query::Comparison::Eq), true) | (Some(query::Comparison::Ne), false))
    {
        return false;
    }
    let [Expr::Subquery { index, width: 1, .. }] = operands.as_ref() else { return false };
    let Some(child) = children.get_mut(*index) else { return false };
    if !simple_subquery(child) || child.options.distinct || !independent_probe(child, 0) {
        return false;
    }
    let [target] = child.projection.as_mut_slice() else { return false };
    if !matches!(target.expression, Expr::Column(_)) { return false; }
    std::mem::swap(&mut operands[0], &mut target.expression);
    if let Expr::Subquery { return_type: ty, nullable, .. } = &mut target.expression {
        *ty = Some(return_type.clone());
        *nullable = true;
    }
    target.sql_type = Some(return_type.clone());
    std::mem::swap(&mut **query, &mut target.expression);
    true
}

// A semi-join may discard a row that another OR branch would accept.
// Probe a typed array instead for nested IN and NOT IN. Restrict this
// path to types whose canonical encoding preserves SQL equality.
fn nested_membership(predicate: &mut Predicate, nested: bool) {
    use query::Comparison;
    use sql_types::Oid;
    fn visit(expr: &mut Expr) {
        if let Expr::Predicate(p) = expr {
            nested_membership(p, true);
        } else {
            expr.for_each_child_mut(visit);
        }
    }
    match predicate {
        Predicate::Not(e) | Predicate::Truth(e) | Predicate::NullTest { operand: e, .. } => visit(e),
        Predicate::Logical { operands, .. } => operands.iter_mut().for_each(visit),
        Predicate::Compare { left, operator, right: Expr::Quantified { query, any }, .. } if nested =>
        {
            // The subject can itself contain a projected IN, for
            // instance in a CASE arm. Bind that probe before consuming
            // the outer quantified expression.
            visit(left);
            let Expr::Subquery { width: 1, kind, return_type: Some(ty), .. } = query.as_mut() else { return };
            let element = ty.oid();
            let Some(subject) = left.try_return_type().map(|t| t.oid()) else { return };
            // regclass and oid share the unsigned OID representation and
            // compare through oideq. Name resolution is only for display.
            let object_id = |ty| matches!(ty, Oid::OID | Oid::REGCLASS);
            let integer = |ty| matches!(ty, Oid::INT2 | Oid::INT4 | Oid::INT8);
            let Some(array) = element.array_type() else { return };
            let membership = matches!((operator.operation(), *any),
                (Some(Comparison::Eq), true) | (Some(Comparison::Ne), false))
                && ((object_id(element) && object_id(subject)) || (integer(element) && integer(subject))
                    || (subject == element && element == Oid::UUID)
                    || (matches!(element, Oid::TEXT | Oid::NAME) && matches!(subject, Oid::TEXT | Oid::NAME)));
            if !membership {
                // A projected quantified predicate must distinguish NULL from
                // FALSE and respect empty input even for a NULL left operand.
                // Keep the resolved operator and its original argument types.
                let query::ComparisonOperator::Catalog(procedure) = *operator else { return };
                if element.is_true_array() || !matches!(element, Oid::BOOL | Oid::TEXT | Oid::NAME
                    | Oid::VARCHAR | Oid::BPCHAR | Oid::UUID | Oid::INT2 | Oid::INT4 | Oid::INT8
                    | Oid::FLOAT4 | Oid::FLOAT8 | Oid::NUMERIC | Oid::DATE | Oid::TIMESTAMP
                    | Oid::TIMESTAMPTZ | Oid::OID)
                {
                    return;
                }
                *kind = SubqueryKind::Array;
                *ty = array.sql_type();
                *predicate = Predicate::Truth(Expr::Call {
                    function: query::Function::ArrayComparison { procedure, all: !*any },
                    operands: Box::new([std::mem::replace(left, Expr::Null),
                        std::mem::replace(query.as_mut(), Expr::Null)]),
                    return_type: Oid::BOOL.sql_type(), nullable: true, sql: None,
                });
                return;
            }
            *kind = SubqueryKind::Array;
            *ty = array.sql_type();
            let member = Expr::Call {
                function: query::Function::ArrayMember,
                operands: Box::new([std::mem::replace(query.as_mut(), Expr::Null), std::mem::replace(left, Expr::Null)]),
                return_type: Oid::BOOL.sql_type(), nullable: true, sql: None,
            };
            *predicate = if *any { Predicate::Truth(member) } else { Predicate::Not(member) };
        }
        // IS [NOT] TRUE/FALSE binds to a null-safe comparison. The inner
        // membership must produce a value even when its result is unknown.
        Predicate::Compare { left, right, .. } => {
            visit(left);
            visit(right);
        }
        _ => {}
    }
}

// Function arguments need their probes before the scan produces any rows.
// ON needs its probes before null extension. Leave WHERE and SELECT IDs stable.
fn attach_source_probes<'sql>(
    node: &mut LogicalPlan<'sql>,
    probes: Vec<ScalarProbe<'sql>>,
) -> Result<Vec<(usize, ScalarProbe<'sql>)>, Unsupported> {
    let mut pending = probes.into_iter().map(Some).collect::<Vec<_>>();
    let bind_arguments = |input: &mut LogicalPlan<'sql>, pending: &mut [Option<ScalarProbe<'sql>>]| {
        if let LogicalPlan::FunctionScan { argument, probes, .. } = input {
            let mut kinds = vec![None; pending.len()];
            collect_expr(argument, &mut kinds);
            for (id, _) in kinds.iter().enumerate().filter(|(_, kind)| kind.is_some()) {
                probes.push((id, pending[id].take().ok_or(Unsupported)?));
            }
        }
        Ok::<_, Unsupported>(())
    };
    let mut stack = vec![node];
    while let Some(node) = stack.pop() {
        let LogicalPlan::Join { left, right, conditions, on_probes, .. } = node else {
            bind_arguments(node, &mut pending)?;
            continue;
        };
        // ON belongs to this particular join. Referencing both inputs
        // must not move a predicate above a null-extending join.
        let mut kinds = vec![None; pending.len()];
        for predicate in conditions {
            collect_predicate(predicate, &mut kinds);
        }
        for (id, kind) in kinds.into_iter().enumerate() {
            if kind.is_some() {
                on_probes.push((id, pending[id].take().ok_or(Unsupported)?));
            }
        }
        stack.push(right);
        stack.push(left);
    }
    Ok(pending.into_iter().enumerate().filter_map(|(id, p)| Some((id, p?))).collect())
}

// Only quantified comparisons require the separate set-filter path.
// Scalar, ARRAY and EXISTS results are lazy slots in the current row.
fn probe_kinds(query: &mut Query<'_>) -> Vec<Option<SubqueryKind>> {
    let mut kinds = vec![None; query.subqueries.len()];
    if kinds.is_empty() { return kinds; }
    for (_, source) in &mut query.sources.nodes {
        if let Source::Join { conditions, .. } = source {
            for predicate in conditions {
                nested_membership(predicate, true);
                collect_predicate(predicate, &mut kinds);
            }
        }
    }
    for relation in &query.relations {
        if let RangeTableEntry::Generator { argument, .. } = relation {
            collect_expr(argument, &mut kinds);
        }
    }
    for target in &query.projection {
        collect_expr(&target.expression, &mut kinds);
    }
    for key in &query.order {
        collect_expr(&key.expression, &mut kinds);
    }
    for predicate in query.filter.iter().chain(&query.having) {
        collect_predicate(predicate, &mut kinds);
    }
    kinds
}

fn collect_predicate(predicate: &Predicate, kinds: &mut [Option<SubqueryKind>]) {
    use Predicate::*;
    match predicate {
        Truth(e) | Not(e) | NullTest { operand: e, .. } | Exists { query: e, .. } => collect_expr(e, kinds),
        Logical { operands, .. } => operands.iter().for_each(|e| collect_expr(e, kinds)),
        Compare { left, right, .. } => {
            collect_expr(left, kinds);
            collect_expr(right, kinds);
        }
        _ => {}
    }
}

fn collect_expr(expr: &Expr, kinds: &mut [Option<SubqueryKind>]) {
    // Quantified predicates consume a set and require a subquery filter.
    if matches!(expr, Expr::Quantified { .. }) {
        return;
    }
    if let Expr::Subquery { index, width: 1, kind, .. } = expr {
        if let Some(slot) = kinds.get_mut(*index) {
            *slot = Some(*kind);
        }
    } else {
        expr.for_each_child(|child| collect_expr(child, kinds));
    }
}

fn independent_probe(query: &Query<'_>, depth: usize) -> bool {
    let outside = |expr: &Expr| expr.references_beyond(depth);
    query.set.as_ref().is_none_or(|set| match &set.input {
        SetInput::Compound(branches) => branches.iter().all(|b| independent_probe(&b.query, depth)),
        SetInput::Values { rows, .. } => !rows.iter().any(outside),
        SetInput::Recursive(..) => false,
    }) && !query.projection.iter().any(|item| outside(&item.expression))
        && !query.order.iter().any(|key| outside(&key.expression))
        && query.limit.as_ref().is_none_or(|limit| {
            !limit.count.iter().chain(&limit.offset).any(|bound| outside(&bound.expression))
        })
        && !query.filter.iter().chain(&query.having).any(|p| p.any_child(outside))
        && query.grouping.as_ref().is_none_or(|group| {
            !group.keys.iter().any(|key| outside(&key.expression))
        })
        && query.sources.nodes.iter().all(|(_, source)| match source {
            Source::Table(_) => true,
            Source::Join { conditions, .. } => !conditions.iter().any(|p| p.any_child(outside)),
        })
        && query.relations.iter().all(|relation| match relation {
            RangeTableEntry::Table(t) => match &t.sampling {
                Some(query::SampleClause::Table { percent, seed, .. }) => !outside(percent)
                    && seed.as_deref().is_none_or(|expr| !outside(expr)),
                _ => true,
            },
            RangeTableEntry::CommonTable { reference, .. } => query.common_tables.get(reference.index)
                .is_some_and(|table| independent_probe(&table.query, depth)),
            RangeTableEntry::Generator { argument, .. } => !outside(argument),
            RangeTableEntry::Derived { query, lateral: false, snapshot: None, .. }
                if query.options.values_list => independent_probe(query, depth),
            // Inlining a constant WITH input introduces a derived relation
            // even when a filter or an outer join prevents singleton folding.
            other => singleton::literal_source(other),
        })
        && query.subqueries.iter().all(|child| independent_probe(child, depth + 1))
}

// Use the same dense numbering as probe_kinds. Allocate the slots only
// when a quantified comparison needs its own row test.
struct RowTests {
    count: usize,
    slots: Vec<Option<Box<RowTest>>>,
}

impl RowTests {
    fn new(count: usize) -> Self {
        Self { count, slots: Vec::new() }
    }

    fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    fn record(
        &mut self, index: usize, left: &mut Expr, operator: query::ComparisonOperator, any: bool,
    ) -> Option<()> {
        if index >= self.count {
            return None;
        }
        if self.slots.is_empty() {
            self.slots.resize_with(self.count, || None);
        }
        self.slots[index] = Some(Box::new(RowTest {
            left: std::mem::replace(left, Expr::Null),
            operator,
            any,
        }));
        Some(())
    }
}

struct RowTest {
    left: Expr,
    operator: query::ComparisonOperator,
    any: bool,
}

fn projected_row_test(expr: &mut Expr, tests: &mut RowTests) {
    if let Expr::Predicate(predicate) = expr {
        if let Some(probe) = take_row_test(predicate, tests, false) {
            *expr = probe;
            return;
        }
    }
    expr.for_each_child_mut(|child| projected_row_test(child, tests));
}

// Keep a three-valued probe for quantified comparisons that cannot use the
// array path. Move the operand only once the whole predicate can be replaced.
fn take_row_test(
    predicate: &mut Predicate, tests: &mut RowTests, parameterized: bool,
) -> Option<Expr> {
    fn has_probe(e: &Expr) -> bool {
        matches!(e, Expr::Subquery { .. }) || e.any_child(has_probe)
    }
    let Predicate::Compare { left, operator, right: Expr::Quantified { query, any }, .. } = predicate else {
        return None;
    };
    let Expr::Subquery { index, width, .. } = query.as_ref() else { return None };
    if *width != left.value_width()
        || !(matches!(operator.operation(), Some(query::Comparison::Eq | query::Comparison::Ne))
            || matches!(operator, query::ComparisonOperator::NamedComparison { .. }))
        || !(left.is_immutable()
            || parameterized && !left.contains_window() && !left.contains_set_returning_call() && !has_probe(left))
        || left.contains_aggregate()
    {
        return None;
    }
    tests.record(*index, left, *operator, *any)?;
    Some(Expr::Subquery {
        index: *index,
        width: 1,
        kind: SubqueryKind::Scalar,
        return_type: Some(sql_types::Oid::BOOL.sql_type()),
        nullable: true,
        display_width: Expr::BOOLEAN_WIDTH,
    })
}

fn plan_probes<'sql>(
    query: &mut Query<'sql>,
    kinds: Vec<Option<SubqueryKind>>,
    row_tests: RowTests,
) -> Result<Vec<ScalarProbe<'sql>>, Unsupported> {
    let mut tests = row_tests.slots.into_iter();
    std::mem::take(&mut query.subqueries).into_iter().zip(kinds).map(|(mut child, kind)| {
        let kind = kind.ok_or(Unsupported)?;
        if let Some(test) = tests.next().flatten() {
            let RowTest { left, operator, any } = *test;
            let fields=child.projection.iter().enumerate().map(|(i,c)| {
                let ty=c.sql_type.clone().or_else(||c.expression.sql_type()).ok_or(Unsupported)?;
                Ok(Expr::Column(query::ColumnRef::Column(query::Var {
                    relation:RelationIndex(0), identity:query::ColumnIdentity::Output(query::OutputOrdinal(i)),
                    column_type:sql_types::ColumnDesc::new(ty,c.expression.nullable()),width:c.expression.width(),generated:false,
                })))
            }).collect::<Result<Vec<_>,Unsupported>>()?;
            let correlated=!independent_probe(&child,0);
            let input=Box::new(optimize_block(child,correlated)?);
            let right = if fields.len() == 1 {
                fields.into_iter().next().ok_or(Unsupported)?
            } else {
                Expr::Row(fields)
            };
            let test=Box::new(SubqueryTest::Quantified{left,operator,right,any});
            return Ok(ScalarProbe::RowTest{input,test,correlated});
        }
        let limit = child.limit.as_ref().map(row_limit).transpose();
        // The set owns its branch projections and duplicate elimination.
        // A row probe needs a target. A zero-column EXISTS still produces
        // rows, so keep its complete input just as for runtime paging.
        // Grouping and HAVING must see the complete child row stream
        // before the enclosing probe consumes its result.
        if child.set.is_some() || child.grouping.is_some() || !child.having.is_empty()
            // The SELECT list normally makes no difference to EXISTS.
            // Aggregates and SRFs change cardinality, and an OFFSET can
            // observe duplicate elimination before testing row presence.
            || kind == SubqueryKind::Set && (child.projection.iter().any(|p|
                p.expression.contains_aggregate() || p.expression.contains_set_returning_call())
                || child.options.distinct && child.limit.as_ref().is_some_and(|l| l.offset.is_some()))
            || limit.is_err() || child.projection.is_empty()
            || kind == SubqueryKind::Scalar && child.projection.len() > 1
            || child.limit.as_ref().is_some_and(|limit| limit.with_ties)
        {
            if kind == SubqueryKind::Array && child.projection.len() != 1
                || kind == SubqueryKind::Scalar && child.projection.is_empty()
            {
                return Err(Unsupported);
            }
            let independent = independent_probe(&child, 0);
            let input = optimize_block(child, !independent)?;
            return Ok(ScalarProbe::Query { kind, input: Box::new(input), independent });
        }
        for predicate in &mut child.filter {
            nested_membership(predicate, true);
        }
        let policy = child.lock.take();
        if policy.is_some() && (kind == SubqueryKind::Set || child.projection.iter().any(|col|
            col.expression.contains_aggregate() || matches!(col.expression, Expr::Window(_)))) {
            return Err(Unsupported);
        }
        // An uncorrelated array of independent scalar results can be
        // materialized once, just like one without nested probes.
        let cache_array = kind == SubqueryKind::Array
            && child.subqueries.iter().all(|q| independent_probe(q, 0));
        let independent = (child.subqueries.is_empty() || policy.is_some() || cache_array)
            && independent_probe(&child, 0);
        let nested = probe_kinds(&mut child);
        // The source expands merged USING keys in all consumers. Keep
        // targets, sort keys and nested subqueries attached until then.
        let mut input = source(&mut child)?;
        let tests = RowTests::new(nested.len());
        let children = plan_probes(&mut child, nested, tests)?;
        let order = std::mem::take(&mut child.order);
        child.limit = None;
        let limit = limit?.unwrap_or_default();
        if !simple_subquery(&child) || child.options.distinct_on != 0
            || (kind != SubqueryKind::Set && child.projection.len() != 1) {
            return Err(Unsupported);
        }
        // EXISTS discards the projection. Scalar and array subqueries need
        // duplicate elimination before applying LIMIT or checking cardinality.
        let distinct = child.options.distinct && kind != SubqueryKind::Set;
        let mut target = child.projection.pop().ok_or(Unsupported)?;
        if kind == SubqueryKind::Set {
            // EXISTS tests row presence, so never evaluate its SELECT list.
            if std::iter::once(&target).chain(&child.projection).any(|col|
                col.expression.contains_aggregate() || matches!(col.expression, Expr::Window(_))) {
                return Err(Unsupported);
            }
            target.expression = Expr::Boolean(true);
            target.sql_type = target.expression.try_return_type().cloned();
        }
        let children = attach_source_probes(&mut input, children)?;
        if policy.is_some() {
            let LogicalPlan::Scan { lock, .. } = &mut input else { return Err(Unsupported) };
            *lock = policy;
        }
        Ok(ScalarProbe::Rows(Box::new(logical_plan::RowProbe {
            kind, distinct, children, order, limit, independent, input, predicates: child.filter, target,
        })))
    }).collect()
}

fn simple_exists_projection(child: &Query<'_>) -> bool {
    child.projection.iter().all(|c| matches!(c.expression,
        Expr::Column(_) | Expr::OuterColumn { .. } | Expr::Null
        | Expr::Boolean(_) | Expr::SignedInteger { .. }
        | Expr::UnsignedInteger { .. } | Expr::Literal(_)))
}

fn ancestor_key(e: &Expr) -> bool {
    if !e.is_immutable() || !e.sql_type().is_some_and(|t|t.is_signed_integer())
        || e.contains_set_returning_call() || e.contains_window() || !e.references_beyond(1)
    {
        return false;
    }
    let mut local = false;
    e.clone().substitute_columns(&mut |_, levels| {
        local |= levels == 1;
        None
    });
    !local
}

fn simple_subquery(child: &Query<'_>) -> bool {
    child.limit.is_none() && child.grouping.is_none() && child.having.is_empty()
        && child.lock.is_none() && child.set.is_none()
        && child.order.is_empty() && child.subqueries.is_empty()
        && !child.options.calc_found_rows
}

// A set predicate in WHERE only needs to know whether the outer row
// survives. Keep both blocks' column identities intact until slot assignment.
fn subquery_filter<'sql>(query: &mut Query<'sql>, correlation: Option<Predicate>) -> Result<LogicalPlan<'sql>, Unsupported> {
    use query::Predicate;
    let [mut child] = std::mem::take(&mut query.subqueries).try_into().map_err(|_| Unsupported)?;
    // A flat scan can apply correlated predicates to each outer row. A
    // standalone join or ordered batch must instead produce its own rows
    // once, with locking and limits applied before the comparison.
    // Compute an independent expression once per inner row so a quantified
    // comparison can use its projected result as a membership key.
    let computed_key = child.filter.is_empty()
        && matches!(query.filter.as_slice(), [Predicate::Compare { right: Expr::Quantified { .. }, .. }])
        && child.projection.first().is_some_and(|t| !matches!(t.expression, Expr::Column(_))
            && !t.expression.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable))
        && independent_probe(&child, 0);
    // Keep set operations attached through the independence check. Their
    // ORDER BY and LIMIT apply to the set before probing its output slots.
    let projected = computed_key || child.relations.len() > 1 || !simple_subquery(&child);
    if projected && correlation.is_none() && !independent_probe(&child, 0) {
        return Err(Unsupported);
    }
    let mut test = None;
    let mut negated = false;
    let mut remaining = Vec::new();
    for predicate in std::mem::take(&mut query.filter) {
        let predicate = match predicate {
            Predicate::Not(Expr::Predicate(p)) if matches!(&*p, Predicate::Compare {
                left: Expr::Row(_), right: Expr::Quantified { .. }, ..
            }) => {
                negated = true;
                *p
            }
            other => other,
        };
        let check = match predicate {
            Predicate::Exists { query: Expr::Subquery { index: 0, .. }, negated } => {
                // A plain EXISTS never evaluates its target list. An aggregate
                // could change the number of rows even without GROUP BY.
                if !simple_exists_projection(&child) {
                    return Err(Unsupported);
                }
                SubqueryTest::Exists { negated }
            }
            Predicate::Compare { left, operator, right: Expr::Quantified { query, any }, .. } => {
                // Apply the comparison's implicit cast to each projected value,
                // preserving the type chosen by operator resolution.
                let mut right = *query;
                let input = match &mut right {
                    Expr::Call { function: query::Function::CatalogCast { .. } | query::Function::Cast | query::Function::AssignmentCast, operands, .. } => {
                        let [input] = operands.as_mut() else { return Err(Unsupported) };
                        input
                    }
                    input => input,
                };
                let Expr::Subquery { index: 0, width, .. } = input else { return Err(Unsupported) };
                if *width != child.projection.len() || *width != left.value_width() {
                    return Err(Unsupported);
                }
                let mut fields = Vec::with_capacity(*width);
                for (i, column) in child.projection.iter().enumerate() {
                    fields.push(if projected {
                        let ty = column.sql_type.clone().or_else(|| column.expression.sql_type()).ok_or(Unsupported)?;
                        Expr::Column(query::ColumnRef::Column(query::Var {
                            relation: RelationIndex(0),
                            identity: query::ColumnIdentity::Output(query::OutputOrdinal(i)),
                            column_type: sql_types::ColumnDesc::new(ty, column.expression.nullable()),
                            width: column.expression.width(),
                            generated: false,
                        }))
                    } else {
                        column.expression.clone()
                    });
                }
                *input = if *width == 1 {
                    fields.pop().ok_or(Unsupported)?
                } else {
                    Expr::Row(fields)
                };
                SubqueryTest::Quantified { left, operator, right, any }
            }
            other => { remaining.push(other); continue; }
        };
        if test.replace(check).is_some() { return Err(Unsupported); }
    }
    query.filter = remaining;
    let predicates = if projected { correlation.into_iter().collect() } else { std::mem::take(&mut child.filter) };
    let inner = if projected {
        LogicalPlan::Inline {
            view: None,
            column_aliases: Vec::new(),
            row_presence: false,
            lateral: false,
            input: Box::new(optimize_block(child, false)?),
            schema: Vec::new(),
            name: Vec::new(),
            alias: Vec::new(),
        }
    } else {
        source(&mut child)?
    };
    Ok(LogicalPlan::SubqueryFilter {
        negated,
        outer: Box::new(source(query)?),
        inner: Box::new(inner),
        predicates,
        test: Box::new(test.ok_or(Unsupported)?),
    })
}

// LATERAL in a parenthesized product can reference any preceding
// sibling. Keep the whole product on one join spine, in SQL leaf order,
// without crossing an outer join or moving a qualification.
fn join_operands<'sql>(
    mut left: LogicalPlan<'sql>, right: LogicalPlan<'sql>,
    kind: query::JoinKind, conditions: Vec<Predicate>, lateral: bool,
) -> LogicalPlan<'sql> {
    let join = |left, right, conditions| LogicalPlan::Join {
        lock: None, on_probes: Vec::new(), left: Box::new(left), right: Box::new(right), kind, conditions,
    };
    if !lateral || kind != query::JoinKind::Inner || !conditions.is_empty()
        || !matches!(right, LogicalPlan::Join { .. })
    {
        return join(left, right, conditions);
    }
    let mut pending = vec![right];
    while let Some(next) = pending.pop() {
        match next {
            LogicalPlan::Join {
                kind: query::JoinKind::Inner, conditions, on_probes, lock: None, left, right,
            } if conditions.is_empty() && on_probes.is_empty() => {
                pending.push(*right);
                pending.push(*left);
            }
            operand => left = join(left, operand, Vec::new()),
        }
    }
    left
}

fn source<'sql>(query: &mut Query<'sql>) -> Result<LogicalPlan<'sql>, Unsupported> {
    if query.sources.roots.is_empty() && query.relations.is_empty() {
        return Ok(LogicalPlan::OneRow);
    }
    let mut definitions = std::mem::take(&mut query.common_tables).into_iter()
        .map(|table| Some((table.query, table.column_aliases))).collect::<Vec<_>>();
    if let Some(Source::Table(id)) = query.sources.single_root() {
        let [relation] = std::mem::take(&mut query.relations).try_into().map_err(|_| Unsupported)?;
        scan(*id, relation, &mut definitions)
    } else {
        // Preserve the two inputs of each explicit join. In particular,
        // null extension applies to the whole nullable subtree. Visit leaves
        // in range-table order without recursing down long left-deep chains.
        let count = query.relations.len();
        let lateral = query.relations.iter().any(|e| matches!(e, RangeTableEntry::Derived { lateral: true, .. }));
        // When flattening would exceed the FROM budget, keep an
        // equijoin whose leading input is parameterized as one item.
        // Its caller supplies the outer row once per execution.
        let bounded = query.hints.from_collapse_limit.is_some_and(|n| query.relations.len() > n);
        let grouped = if bounded && lateral {
            query.sources.roots.iter().copied().filter(|root| {
                let Some(Source::Join { left, right, kind: JoinKind::Inner, conditions, .. }) = query.sources.get(*root)
                    else { return false };
                let (Some(Source::Table(i)), Some(Source::Table(j))) =
                    (query.sources.get(*left), query.sources.get(*right)) else { return false };
                !conditions.is_empty()
                    && matches!(query.relations.get(i.0), Some(RangeTableEntry::Derived { lateral: true, .. }))
                    && matches!(query.relations.get(j.0), Some(RangeTableEntry::Table(_)))
            }).collect::<Vec<_>>()
        } else { vec![] };
        let mut relations = std::mem::take(&mut query.relations).into_iter();
        let mut plan = None;
        for root in std::mem::take(&mut query.sources.roots) {
            // A preceding comma item may supply LATERAL references
            // along this root's left spine. A RIGHT or FULL join,
            // however, must not null-extend that preceding item.
            let mut first = root;
            while let Some(Source::Join { left, kind, .. }) = query.sources.get(first) {
                if matches!(kind, JoinKind::Full | JoinKind::Right) || grouped.contains(&first) { break; }
                first = *left;
            }
            let mut stack = vec![Ok(root)];
            let mut ready = Vec::new();
            while let Some(next) = stack.pop() {
                let current = match next {
                    Ok(id) => id,
                    Err((kind, conditions)) => {
                        let right = ready.pop().ok_or(Unsupported)?;
                        let left = ready.pop().ok_or(Unsupported)?;
                        ready.push(join_operands(left, right, kind, conditions, lateral));
                        continue;
                    }
                };
                let pos = query.sources.nodes.iter().position(|(id,_)| *id == current).ok_or(Unsupported)?;
                match query.sources.nodes.swap_remove(pos).1 {
                    Source::Table(id) => {
                        if id.0 != count - relations.len() { return Err(Unsupported); }
                        let relation = relations.next().ok_or(Unsupported)?;
                        let input = scan(id, relation, &mut definitions)?;
                        let input = if current == first && plan.is_some() {
                            LogicalPlan::Join {
                                left: Box::new(plan.take().ok_or(Unsupported)?), right: Box::new(input),
                                lock: None, on_probes: Vec::new(), kind: JoinKind::Inner, conditions: Vec::new(),
                            }
                        } else { input };
                        ready.push(input);
                    }
                    Source::Join { left, right, kind, conditions, keys, .. } => {
                        // USING on a full join returns the surviving side's
                        // value. Qualified columns still refer to each input.
                        for key in keys.into_iter().filter_map(|k| k.coalesced) {
                            let expand = |value: &mut Expr, level| {
                                expand_join_key(value, &key, kind, level);
                            };
                            // The outer joins have already left the source tree.
                            // Their pending ON predicates can consume this key
                            // just like a projection or a WHERE qualification.
                            for (_, tests) in stack.iter_mut().filter_map(|step| step.as_mut().err()) {
                                for test in tests {
                                    test.for_each_child_mut(|e| expand(e, 0));
                                }
                            }
                            // A non-lateral sibling cannot see this join. Its
                            // local USING keys may reuse the same indexes.
                            for relation in relations.as_mut_slice() {
                                if !matches!(relation, RangeTableEntry::Derived { lateral: false, .. }) {
                                    visit_relation_expressions(relation, 0, expand);
                                }
                            }
                            visit_scoped_expressions(query, 0, expand);
                        }
                        stack.push(Err((kind, conditions)));
                        stack.push(Ok(right));
                        stack.push(Ok(left));
                    }
                }
            }
            let right = ready.pop().ok_or(Unsupported)?;
            plan = Some(match plan {
                None => right,
                Some(left) => LogicalPlan::Join {
                    lock: None, on_probes: Vec::new(), kind: JoinKind::Inner, conditions: Vec::new(),
                    left: Box::new(left), right: Box::new(right),
                },
            });
        }
        if relations.next().is_some() { return Err(Unsupported); }
        plan.ok_or(Unsupported)
    }
}

type Definition<'sql> = (Query<'sql>, Vec<std::borrow::Cow<'sql, [u8]>>);

fn scan<'sql>(id: RelationIndex, relation: RangeTableEntry<'sql>, definitions: &mut [Option<Definition<'sql>>])
    -> Result<LogicalPlan<'sql>, Unsupported>
{
    let table = match relation {
        RangeTableEntry::CommonTable { reference, name, alias } if reference.levels == 0 => {
            let (child, mut column_aliases) = definitions.get_mut(reference.index).and_then(Option::take).ok_or(Unsupported)?;
            let mut input = optimize_block(child, false)?;
            if let LogicalPlan::Recursive { anchor, .. } = &mut input {
                anchor.work.columns = std::mem::take(&mut column_aliases);
            }
            return Ok(LogicalPlan::Inline {
                view: None,
                column_aliases,
                row_presence: false,
                lateral: false,
                input: Box::new(input),
                schema: Vec::new(),
                name: name.to_vec(),
                alias: alias.unwrap_or(name).into_owned(),
            });
        }
        RangeTableEntry::Generator { argument, ordinality, alias, columns, function_source: true, .. } =>
            return Ok(LogicalPlan::FunctionScan { argument, ordinality, alias, columns, probes: Vec::new() }),
        RangeTableEntry::Table(table) => table,
        RangeTableEntry::Derived { query, snapshot: None, hybrid_search: false, lateral, alias, column_aliases, .. } => {
            return Ok(LogicalPlan::Inline {
                view: None,
                column_aliases,
                row_presence: query.options.row_presence,
                lateral,
                input: Box::new(optimize_block(*query, lateral)?),
                schema: Vec::new(),
                name: alias.to_vec(),
                alias: alias.into_owned(),
            });
        }
        RangeTableEntry::View { table, query } if table.snapshot.is_none() && table.sampling.is_none()
            && table.partitions.is_none() && table.index_hints.is_none() => {
            return Ok(LogicalPlan::Inline {
                view: Some(table.id),
                column_aliases: Vec::new(),
                row_presence: query.options.row_presence,
                lateral: false,
                input: Box::new(optimize_block(*query, false)?),
                alias: table.alias.map_or_else(|| table.name.clone(), |name| name.into_owned()),
                schema: table.schema,
                name: table.name,
            });
        }
        _ => return Err(Unsupported),
    };
    if table.snapshot.is_some() || table.partitions.is_some() {
        return Err(Unsupported);
    }
    let mut table = table;
    if let Some(sampling) = table.sampling.take() {
        let query::SampleClause::Table { block, percent, seed } = sampling else {return Err(Unsupported)};
        return Ok(LogicalPlan::Sample { table, block, percent: *percent, seed: seed.map(|s| *s) });
    }
    Ok(LogicalPlan::Scan { relation: id, table, lock: None })
}

/// Visit each expression root with its parameter-frame depth. Only
/// scalar subqueries and lateral inputs add a frame. Set branches,
/// WITH definitions and ordinary derived tables inherit the parent scope.
fn visit_scoped_expressions(
    q: &mut Query<'_>,
    depth: usize,
    visit: impl Fn(&mut Expr, usize) + Copy,
) {
    let adjust = |expr: &mut Expr| visit(expr, depth);
    for entry in &mut q.projection { adjust(&mut entry.expression); }
    for pred in q.filter.iter_mut().chain(&mut q.having) { pred.for_each_child_mut(adjust); }
    for (_, source) in &mut q.sources.nodes {
        if let Source::Join { conditions, .. } = source {
            for pred in conditions { pred.for_each_child_mut(adjust); }
        }
    }
    for key in q.order.iter_mut().chain(q.grouping.iter_mut().flat_map(|g| &mut g.keys)) {
        adjust(&mut key.expression);
    }
    if let Some(limit) = &mut q.limit {
        for bound in limit.count.iter_mut().chain(&mut limit.offset) { adjust(&mut bound.expression); }
    }
    for entry in &mut q.relations { visit_relation_expressions(entry, depth, visit); }
    for sub in &mut q.subqueries { visit_scoped_expressions(sub, depth + 1, visit); }
    for def in &mut q.common_tables { visit_scoped_expressions(&mut def.query, depth, visit); }
    if let Some(set) = &mut q.set {
        match &mut set.input {
            SetInput::Compound(branches) => {
                for branch in branches { visit_scoped_expressions(&mut branch.query, depth, visit); }
            }
            SetInput::Recursive(branches, _) => {
                for branch in branches.iter_mut() { visit_scoped_expressions(branch, depth, visit); }
            }
            SetInput::Values { rows, .. } => rows.iter_mut().for_each(adjust),
        }
    }
}

fn visit_relation_expressions(
    entry: &mut RangeTableEntry<'_>,
    depth: usize,
    visit: impl Fn(&mut Expr, usize) + Copy,
) {
    let adjust = |expr: &mut Expr| visit(expr, depth);
    match entry {
        RangeTableEntry::Table(table) => {
            if let Some(snapshot) = &mut table.snapshot { adjust(snapshot); }
            if let Some(query::SampleClause::Table { percent, seed, .. }) = &mut table.sampling {
                adjust(percent);
                if let Some(seed) = seed { adjust(seed); }
            }
        }
        RangeTableEntry::Derived { query, lateral, snapshot, .. } => {
            if let Some(snapshot) = snapshot { adjust(snapshot); }
            visit_scoped_expressions(query, depth + usize::from(*lateral), visit);
        }
        RangeTableEntry::Values { cells, .. } => cells.iter_mut().for_each(adjust),
        RangeTableEntry::Generator { argument, .. } => adjust(argument),
        RangeTableEntry::JsonTable(table) => adjust(&mut table.document),
        _ => {}
    }
}

/// Group keys and correlated references to a USING column must use the
/// same typed expression as the visible joined column.
fn expand_join_key(expr: &mut Expr, key: &query::CoalescedColumn, kind: query::JoinKind, depth: usize) {
    use query::{ColumnRef, JoinKind};
    let matching = match expr {
        Expr::Column(ColumnRef::Coalesced { index, .. }) if depth == 0 => *index == key.index,
        Expr::OuterColumn { levels, value: ColumnRef::Coalesced { index, .. } }
            if depth > 0 && *levels == depth => *index == key.index,
        _ => false,
    };
    if !matching {
        expr.for_each_child_mut(|e| expand_join_key(e, key, kind, depth));
        return;
    }
    let ty = &key.column_type.sql_type;
    let convert = |column: &ColumnRef| {
        let value = if depth == 0 { Expr::Column(column.clone()) }
            else { Expr::OuterColumn { levels: depth, value: column.clone() } };
        if &column.descriptor().sql_type == ty { value } else {
            Expr::Call {
                function: query::Function::Cast, operands: Box::new([value]),
                return_type: ty.clone(), nullable: column.descriptor().nullable, sql: None,
            }
        }
    };
    *expr = match kind {
        JoinKind::Right => convert(&key.right),
        JoinKind::Full => Expr::Coalesce {
            operands: Box::new([convert(&key.left), convert(&key.right)]),
            return_type: ty.clone(), nullable: key.column_type.nullable,
        },
        _ => convert(&key.left),
    };
}
