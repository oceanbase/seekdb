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

//! Build the relational tree and preserve range identities across query scopes.

mod nodes;
mod source;
use source::{source, visit_scoped_expressions};
pub(crate) mod join;
pub use nodes::{JoinScope, LogicalPlan, RecursiveAnchor, RowLimit, RowProbe, ScalarProbe,
    SubqueryTest, Unsupported, WorkTable};
pub(crate) mod cte;
pub use cte::prune_scalar_outputs;
mod grouping;
mod existence;
pub(super) use existence::MembershipInputs;
pub mod fixed_exists;
pub mod joined_exists;
pub mod witness;
pub mod constant_join;
mod scalar_projection;
mod membership;
mod collapse;
pub use collapse::collapse_from;
mod singleton;
pub use singleton::grouped_scan;

use query::{Expr, Predicate, SubqueryKind, Query, RangeTableEntry, RelationIndex, SetInput, Source};
use sql_types::query::SetOperator;

pub fn logical_plan(query: Query<'_>) -> Result<LogicalPlan<'_>, Unsupported> {
    optimize_block(query, false)
}

pub(super) fn root<'sql, E: From<Unsupported>>(
    mut query: Query<'sql>,
    choose_membership: impl FnOnce(MembershipInputs<'_, '_>) -> Result<bool, E>,
) -> Result<LogicalPlan<'sql>, E> {
    let stream_keys = existence::pull_up_membership(&mut query, choose_membership)?;
    Ok(build_block(query, false, stream_keys)?)
}

fn optimize_block(query: Query<'_>, lateral: bool) -> Result<LogicalPlan<'_>, Unsupported> {
    build_block(query, lateral, false)
}

fn build_block(mut query: Query<'_>, lateral: bool, stream_keys: bool) -> Result<LogicalPlan<'_>, Unsupported> {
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
        // Function scan arguments also consume the predicate as a value,
        // including false and unknown, before the scan produces rows.
        for relation in &mut query.relations {
            if let RangeTableEntry::Generator { argument, .. } = relation {
                projected_membership(argument);
            }
        }
    }
    let mut row_tests = RowTests::new(query.subqueries.len());
    if !query.subqueries.is_empty() {
        for item in &mut query.projection {
            projected_row_test(&mut item.expression, &mut row_tests, &query.subqueries);
        }
        for predicate in &mut query.filter {
            // A correlated aggregate, window or VALUES branch must be evaluated
            // with the current parent row, including nested subqueries.
            if let Predicate::Compare { left, operator, right: Expr::Quantified { query: sub, any }, .. } = predicate {
                if let Some(Expr::Subquery { index, .. }) = quantified_input(sub) {
                    let child = query.subqueries.get(*index).ok_or(Unsupported)?;
                    let grouped = child.grouping.is_some() || !child.having.is_empty()
                        || child.has_aggregates();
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
                    let correlated_function = child.relations.iter().any(|relation| {
                        matches!(relation, RangeTableEntry::Generator { argument, .. } if argument.references_outer())
                    });
                    // Sort and page the qualifying rows for each outer binding
                    // before comparing them. A flat semi-join would test too early.
                    let parameterized = !hashable
                        && (lateral || correlated_function || ordered_or_limited(child)
                            || !independent_probe(child, 1));
                    let row_projection = matches!(left, Expr::Row(_)) && (grouped || projects_window(child));
                    if (parameterized || child.options.values_list || row_projection)
                        && !independent_probe(child, 0)
                    {
                        // Keep the complete child plan under the parent bindings.
                        // A parameterized row comparison runs for each candidate,
                        // so volatile fields must stay in the row test.
                        if let Some(expr) = take_row_test(predicate, &mut row_tests, |_| parameterized) {
                            *predicate = Predicate::Truth(expr);
                            continue;
                        }
                    }
                }
            }
            predicate.for_each_child_mut(|expr| projected_row_test(expr, &mut row_tests, &query.subqueries));
        }
    }
    let (targets, copies) = probe_kinds(&mut query)?;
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
        || !row_tests.is_empty() || !copies.is_empty() || targets.len() > 1 || targets.contains(&Some(SubqueryKind::Set))
        || targets.contains(&Some(SubqueryKind::Array))
        // ScalarSubquery pulls its input eagerly. Only a direct target
        // unconditionally needs that value. Nested uses need a lazy slot
        // even when the outer row has no FROM and just one subplan.
        || (targets == [Some(SubqueryKind::Scalar)]
            && !query.projection.iter().any(|item| matches!(item.expression, Expr::Subquery { .. })))) {
        // A projection without FROM evaluates its probes against a single
        // empty row. A LATERAL block still needs that row to carry its
        // parent bindings, even for a single scalar subquery.
        // The semi-join accepts a single input on each side. An EXISTS
        // over a join needs its complete inner plan before testing a row.
        // The two-input semi-join has no slot for a lateral parent.
        if let ([Predicate::Exists { .. }], [child]) =
            (query.filter.as_slice(), query.subqueries.as_mut_slice())
        {
            if simple_exists_projection(child) && plain_exists(child) && redundant_exists_limit(child) {
                child.grouping = None;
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
            let probes = plan_probes(&mut query, targets, copies, row_tests)?;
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
            subquery_filter(&mut query, correlation, stream_keys)?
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
    if matches!(root, LogicalPlan::Scan { .. }) {
        grouping::push_common_keys(&mut query);
    }
    let semantics = crate::logical_optimizer::BlockSemantics::new(join_scope, &query);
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
            semantics,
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
        let after_selection = distinct
            && query.options.distinct_on > 0
            && query.options.requested_order > 0
            && columns
                .iter()
                .any(|p| p.expression.contains_set_returning_call());
        let final_outputs = final_outputs(&columns, &query.order, distinct && !after_selection);
        LogicalPlan::Project { semantics, input, final_outputs, columns }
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
    columns.iter().enumerate().filter_map(|(index, column)| {
        (!required[index] && !matches!(column.expression, Expr::Window(_) | Expr::Column(_))
            && !column.expression.contains_subquery())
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
fn probe_kinds(query: &mut Query<'_>) -> Result<(Vec<Option<SubqueryKind>>, Vec<usize>), Unsupported> {
    let mut kinds = vec![None; query.subqueries.len()];
    let mut lists = membership::Lists::new(&query.subqueries);
    if kinds.is_empty() { return Ok((kinds, lists.copies)); }
    for (_, source) in &mut query.sources.nodes {
        if let Source::Join { conditions, .. } = source {
            for predicate in conditions {
                nested_membership(predicate, true);
                lists.predicate(predicate)?;
                collect_predicate(predicate, &mut kinds);
            }
        }
    }
    for relation in &mut query.relations {
        if let RangeTableEntry::Generator { argument, .. } = relation {
            lists.expression(argument)?;
            collect_expr(argument, &mut kinds);
        }
    }
    for target in &mut query.projection {
        lists.expression(&mut target.expression)?;
        collect_expr(&target.expression, &mut kinds);
    }
    for key in query.order.iter_mut().chain(query.grouping.iter_mut().flat_map(|g| &mut g.keys)) {
        lists.expression(&mut key.expression)?;
        collect_expr(&key.expression, &mut kinds);
    }
    lists.conditions(&mut query.filter)?;
    lists.conditions(&mut query.having)?;
    for predicate in query.filter.iter().chain(&query.having) {
        collect_predicate(predicate, &mut kinds);
    }
    Ok((kinds, lists.copies))
}

fn collect_predicate(predicate: &Predicate, kinds: &mut [Option<SubqueryKind>]) {
    predicate.for_each_child(|expr| collect_expr(expr, kinds));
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
    // Keep view boundaries for transformations that replace a quantified
    // comparison with a different input or materialization strategy.
    probe_scope_is_local(query, depth, false)
}

fn probe_scope_is_local(query: &Query<'_>, depth: usize, scalar_result: bool) -> bool {
    let outside = |expr: &Expr| expr.references_beyond(depth);
    query.set.as_ref().is_none_or(|set| match &set.input {
        SetInput::Compound(branches) => branches.iter().all(|b| probe_scope_is_local(&b.query, depth, scalar_result)),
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
            // A stored view cannot refer to the caller. Once the scalar
            // plan is fixed it is safe to cache the result if the referencing
            // query itself has no outer columns.
            RangeTableEntry::View { table, .. } => scalar_result
                && table.snapshot.is_none() && table.sampling.is_none(),
            RangeTableEntry::CommonTable { reference, .. } => query.common_tables.get(reference.index)
                .is_some_and(|table| probe_scope_is_local(&table.query, depth, scalar_result)),
            RangeTableEntry::Generator { argument, .. } => !outside(argument),
            // Only LATERAL introduces a parent binding. Ordinary derived
            // tables and UNION branches inherit the enclosing parent.
            RangeTableEntry::Derived { query, lateral, snapshot: None, .. } =>
                probe_scope_is_local(query, depth + usize::from(*lateral), scalar_result),
            _ => false,
        })
        && query.subqueries.iter().all(|child| probe_scope_is_local(child, depth + 1, scalar_result))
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
        &mut self, index: usize, left: &mut Expr, operator: query::ComparisonOperator, right: &mut Expr, any: bool,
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
            right: std::mem::replace(right, Expr::Null),
            any,
        }));
        Some(())
    }
}

struct RowTest {
    left: Expr,
    operator: query::ComparisonOperator,
    right: Expr,
    any: bool,
}

// Keep the comparison's implicit cast around each projected value. In
// particular, it must not change the type used to order the inner rows.
fn quantified_input(expr: &mut Expr) -> Option<&mut Expr> {
    match expr {
        Expr::Call {
            function: query::Function::CatalogCast { .. } | query::Function::Cast | query::Function::AssignmentCast,
            operands, ..
        } => {
            let [input] = operands.as_mut() else { return None };
            Some(input)
        }
        input => Some(input),
    }
}

impl RowTest {
    fn bind(self, child: &Query<'_>, projected: bool) -> Result<SubqueryTest, Unsupported> {
        let Self { left, operator, mut right, any } = self;
        let input = quantified_input(&mut right).ok_or(Unsupported)?;
        let Expr::Subquery { width, .. } = input else { return Err(Unsupported) };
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
        Ok(SubqueryTest::Quantified { left, operator, right, any })
    }
}

fn ordered_or_limited(child: &Query<'_>) -> bool {
    !child.order.is_empty() || child.limit.is_some()
}

fn projected_row_test(expr: &mut Expr, tests: &mut RowTests, children: &[Query<'_>]) {
    if let Expr::Predicate(predicate) = expr {
        // NOT and other boolean expressions consume the nullable result.
        // The inner sort or limit still runs once per outer binding.
        let parameterized = |index: usize| children.get(index)
            .is_some_and(|child| ordered_or_limited(child) && !independent_probe(child, 0));
        if let Some(probe) = take_row_test(predicate, tests, parameterized) {
            *expr = probe;
            return;
        }
    }
    expr.for_each_child_mut(|child| projected_row_test(child, tests, children));
}

// Keep a three-valued probe for quantified comparisons that cannot use the
// array path. Move the operand only once the whole predicate can be replaced.
fn take_row_test(
    predicate: &mut Predicate, tests: &mut RowTests, parameterized: impl FnOnce(usize) -> bool,
) -> Option<Expr> {
    let Predicate::Compare { left, operator, right: Expr::Quantified { query, any }, .. } = predicate else {
        return None;
    };
    let Expr::Subquery { index, width, .. } = *quantified_input(query)? else { return None };
    let parameterized = parameterized(index);
    let supported = match operator.operation() {
        Some(query::Comparison::Eq | query::Comparison::Ne) => true,
        Some(_) => parameterized,
        None => matches!(operator, query::ComparisonOperator::NamedComparison { .. }),
    } || left.try_return_type().is_some_and(|ty| ty.is_named_enum())
        || matches!((&*left, &*operator), (Expr::Row(_), query::ComparisonOperator::Native(_)));
    if width != left.value_width() || !supported
        || !(left.is_immutable()
            || parameterized && !left.contains_window() && !left.contains_set_returning_call() && !left.contains_subquery())
        || left.contains_aggregate()
    {
        return None;
    }
    tests.record(index, left, *operator, query, *any)?;
    Some(Expr::Subquery {
        index,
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
    copies: Vec<usize>,
    row_tests: RowTests,
) -> Result<Vec<ScalarProbe<'sql>>, Unsupported> {
    let mut tests = row_tests.slots.into_iter();
    let mut probes = std::mem::take(&mut query.subqueries).into_iter().zip(kinds).map(|(mut child, kind)| {
        let kind = kind.ok_or(Unsupported)?;
        if let Some(test) = tests.next().flatten() {
            let test = Box::new(test.bind(&child, true)?);
            let correlated = !independent_probe(&child, 0);
            let input = Box::new(optimize_block(child, correlated)?);
            return Ok(ScalarProbe::RowTest { input, test, correlated });
        }
        let scalar_result = matches!(kind, SubqueryKind::Scalar | SubqueryKind::Array);
        let local = |query: &Query<'_>| probe_scope_is_local(query, 0, scalar_result);
        if kind == SubqueryKind::Set {
            if plain_exists(&child) {
                if redundant_exists_limit(&child) {
                    child.grouping = None;
                    child.limit = None;
                    child.order.clear();
                } else if child.grouping.is_none() && child.order.is_empty() && !child.options.distinct
                    && child.subqueries.is_empty() && child.limit.as_ref().is_some_and(|l| row_limit(l).is_err())
                {
                    // Runtime paging must still read the bound, but EXISTS
                    // consumes only the presence of a row, never its values.
                    child.projection.clear();
                }
            } else if child.order.iter().any(|key| key.expression.contains_aggregate() || key.expression.contains_window())
            {
                // Ties can add rows only after a first qualifying row. Keep
                // the count and offset, but no sort key is needed for ties.
                if let Some(limit) = &mut child.limit { limit.with_ties = false; }
                // EXISTS cannot observe the sort order, but its input must
                // still compute the hidden aggregate and window targets (PG resjunk).
                for key in child.order.drain(..).filter(|key| key.expression.contains_aggregate() || key.expression.contains_window()) {
                    child.projection.push(query::TargetEntry {
                        sql_type: key.expression.sql_type(), expression: key.expression,
                        source_name: Default::default(), original_name: None, display_name: Default::default(),
                        from_star: false, explicit_alias: false, parameter_template: None,
                    });
                }
            }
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
                p.expression.contains_aggregate() || p.expression.contains_window() || p.expression.contains_set_returning_call())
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
            let independent = local(&child);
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
        // An uncorrelated scalar or array of independent probes is a
        // single result for this execution, even with a volatile target.
        let cache_nested = scalar_result && child.subqueries.iter().all(local);
        let independent = (child.subqueries.is_empty() || policy.is_some() || cache_nested)
            && local(&child);
        let (nested, copies) = probe_kinds(&mut child)?;
        // The source expands merged USING keys in all consumers. Keep
        // targets, sort keys and nested subqueries attached until then.
        let mut input = source(&mut child)?;
        let tests = RowTests::new(nested.len());
        let children = plan_probes(&mut child, nested, copies, tests)?;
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
        Ok(ScalarProbe::Rows(Box::new(RowProbe {
            kind, distinct, children, order, limit, independent, input, predicates: child.filter, target,
        })))
    }).collect::<Result<Vec<_>, _>>()?;
    membership::copy_probes(&mut probes, copies)?;
    Ok(probes)
}

// Grouping sets, aggregates, windows and set-returning targets can affect
// which rows reach the probe. Keep their input intact.
fn plain_exists(q: &Query<'_>) -> bool {
    q.set.is_none() && q.having.is_empty() && q.lock.is_none() && !q.has_aggregates()
        && q.grouping.as_ref().is_none_or(|g| !g.rollup && g.sets.is_empty() && !g.keys.is_empty())
        && q.projection.iter().map(|p| &p.expression).chain(q.order.iter().map(|k| &k.expression))
            .all(|e| !e.contains_window() && !e.contains_set_returning_call())
}

// Positive and NULL limits preserve emptiness. Leave parameters and errors
// for execution, including when the same plan is reused with another bound.
fn redundant_exists_limit(q: &Query<'_>) -> bool {
    let Some(limit) = &q.limit else { return true };
    if limit.offset.is_some() { return false; }
    let Some(count) = &limit.count else { return true };
    count.expression.is_immutable() && crate::query_optimizer::constant_value(&count.expression)
        .is_some_and(|v| v.is_null() || matches!(v.as_i64(), Ok(Some(1..))))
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

fn projects_window(child: &Query<'_>) -> bool {
    child.projection.iter().any(|column| column.expression.contains_window())
}

// A set predicate in WHERE only needs to know whether the outer row
// survives. Keep both blocks' column identities intact until slot assignment.
fn subquery_filter<'sql>(
    query: &mut Query<'sql>, correlation: Option<Predicate>, stream_keys: bool,
) -> Result<LogicalPlan<'sql>, Unsupported> {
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
    // A window in any compared field must see the filtered inner
    // rows before the comparison reads its output by ordinal.
    let projected = computed_key || child.relations.len() > 1 || !simple_subquery(&child)
        || projects_window(&child);
    // Keep set operations attached through the independence check. Their
    // ORDER BY and LIMIT apply to the set before probing its output slots.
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
                let mut right = *query;
                if !matches!(quantified_input(&mut right), Some(Expr::Subquery { index: 0, .. })) {
                    return Err(Unsupported);
                }
                RowTest { left, operator, right, any }.bind(&child, projected)?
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
            input: Box::new(build_block(child, false, stream_keys)?),
            schema: Vec::new(),
            name: Vec::new(),
            alias: Vec::new(),
        }
    } else {
        source(&mut child)?
    };
    Ok(LogicalPlan::SubqueryFilter {
        negated, stream_keys,
        outer: Box::new(source(query)?),
        inner: Box::new(inner),
        predicates,
        test: Box::new(test.ok_or(Unsupported)?),
    })
}
