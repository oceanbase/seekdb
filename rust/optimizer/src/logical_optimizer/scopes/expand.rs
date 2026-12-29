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

//! Expand scoped Apply, grouping and FROM graphs to ordinary logical operators.
use crate::logical_plan::scope::{Operand, Scope, SetInput};
use super::*;
use query::{Expr, Predicate, SubqueryKind, RelationIndex, Source};
use sql_types::query::SetOperator;

pub(crate) fn simple(query: &Scope<'_>) -> bool {
    query.definitions.is_empty() && query.input.set.is_none()
        && query.apply.is_empty()
        && matches!(query.input.operands.as_slice(), [] | [Operand::Scan(_)])
}

pub(super) fn build_block<'sql>(
    mut query: Scope<'sql>,
    scope: InputScope,
    evaluator: &dyn ExpressionEvaluator,
) -> Result<LogicalOperator<'sql>, Unsupported> {
    if query.output.calc_found_rows
        || query.input.straight
        || query
            .group
            .as_ref()
            .is_some_and(|group| group.rollup)
    {
        return Err(Unsupported);
    }
    let join_scope = JoinScope::from_scope(&query);
    if !simple(&query) {
        super::keys::simplify_inputs(&mut query);
        query.inline_window_subqueries();
        singleton::pull_up(&mut query);
        witness::pull_up(&mut query);
        joined_exists::pull_up(&mut query);
        constant_join::pull_up(&mut query);
    }
    grouping::add_dependent_keys(&mut query);
    let mut distinct = query.output.distinct;
    // The semi-join path has a single, flat inner scan. Nested and
    // sibling subqueries need independent probes on the current row.
    let probes = query.apply.len() > 1
        || query.apply.iter().any(|child| !child.apply.is_empty())
            && (scope.lateral || !independent_membership_chain(&query));
    for predicate in &mut query.predicates {
        let cast = project_membership_cast(predicate, &mut query.apply);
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
    if !query.apply.is_empty() {
        for item in &mut query.output.columns {
            projected_membership(&mut item.expression);
        }
    }
    let mut row_tests = RowTests::new(query.apply.len());
    if !query.apply.is_empty() {
        for item in &mut query.output.columns {
            projected_row_test(&mut item.expression, &mut row_tests);
        }
        for predicate in &mut query.predicates {
            // A correlated aggregate or VALUES branch must be evaluated
            // with the current parent row, including nested subqueries.
            if let Predicate::Compare { left, operator, right: Expr::Quantified { query: sub, any }, .. } = predicate {
                if let Expr::Subquery { index, .. } = **sub {
                    let child = query.apply.get(index).ok_or(Unsupported)?;
                    let grouped = child.group.is_some() || !child.having.is_empty()
                        || child.has_aggregates();
                    // An ordinary derived table nested inside LATERAL can
                    // still inherit ancestors beyond its immediate parent.
                    // A simple scalar key referencing only a more distant
                    // ancestor can be computed once per probe row. The
                    // immediate parent need not be part of the binding.
                    let hashable = scope.lateral && !grouped && simple_subquery(child)
                        && child.predicates.is_empty() && !child.output.distinct
                        && matches!(child.input.operands.as_slice(), [Operand::Scan(_)])
                        && matches!(left, Expr::Column(query::ColumnRef::Column(v))
                            if v.column_type.sql_type.is_signed_integer())
                        && *any && operator.operation() == Some(query::Comparison::Eq)
                        && matches!(child.output.columns.as_slice(), [p] if ancestor_key(&p.expression));
                    let correlated_function = child.input.operands.iter().any(|relation| {
                        matches!(relation, Operand::Function { argument, .. } if argument.references_outer())
                    });
                    let parameterized = !hashable
                        && (scope.lateral || correlated_function || !independent_probe(child, 1));
                    if (parameterized || child.output.values_list || grouped && matches!(left, Expr::Row(_)))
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
    let mut root = if let Some(set) = query.input.set.take() {
        distinct = match set.operator {
            SetOperator::Union => true,
            SetOperator::None => return Err(Unsupported),
            _ => false,
        };
        match set.input {
            SetInput::Values { rows, .. } => LogicalOperator::Values { cells: rows },
            SetInput::Compound(branches) => LogicalOperator::Set {
                strategy: None,
                values: query.output.values_list,
                operator: set.operator,
                branches: branches
                    .into_iter()
                    .map(|branch| {
                        build_block(branch, scope, evaluator)
                            .map(|plan| (plan, SetBranchExecution::Read))
                    })
                    .collect::<Result<_, _>>()?,
            },
            SetInput::Recursive(terms, traversal) => {
                let [anchor, mut step] = *terms;
                // Keep the work-table scan lazy. If there is an additional
                // table, scan it once for each queued row and retain the
                // original range order when binding the step.
                let joined = match step.input.operands.as_slice() {
                    [Operand::WorkingTable { .. }] => None,
                    [Operand::Scan(_), Operand::WorkingTable { .. }]
                    | [Operand::WorkingTable { .. }, Operand::Scan(_)] => {
                        if let Some(Source::Join { kind: query::JoinKind::Inner, keys, conditions, .. }) = step.input.joins.single_root() {
                            if !keys.is_empty() { return Err(Unsupported); }
                            step.predicates.extend(conditions.iter().cloned());
                        } else if step.input.joins.roots.len() != 2 { return Err(Unsupported); }
                        let position = usize::from(matches!(step.input.operands[0], Operand::WorkingTable { .. }));
                        let Operand::Scan(table) = step.input.operands.remove(position) else { return Err(Unsupported) };
                        if table.index_hints.is_some() || table.snapshot.is_some() || table.sampling.is_some()
                            || table.partitions.is_some() || step.input.lock.is_some() { return Err(Unsupported); }
                        Some((position, table))
                    }
                    _ => return Err(Unsupported),
                };
                if !step.apply.is_empty() || !step.definitions.is_empty()
                    || !query.order.is_empty() || query.limit.is_some()
                    || step.output.columns.iter().zip(&anchor.output.columns).any(|(a,b)| a.sql_type != b.sql_type)
                {
                    return Err(Unsupported);
                }
                let Some(Operand::WorkingTable { name, alias, .. }) = step.input.operands.pop() else {
                    return Err(Unsupported);
                };
                return Ok(LogicalOperator::Recursive {
                    traversal: traversal.map(|spec| (spec, query.output.columns)),
                    anchor: Box::new(RecursiveAnchor {
                        strategy: None,
                        input: build_block(anchor, scope, evaluator)?,
                        work: WorkTable { name, alias, columns: Vec::new() },
                    }),
                    joined, distinct,
                    filter: step.predicates,
                    projection: step.output.columns,
                });
            }
        }
    } else if !query.apply.is_empty() && (scope.lateral || !query.input.joins.roots.is_empty() || !query.predicates.is_empty()
        || query.apply.iter().any(|child| child.output.columns.len() > 1)
        || !row_tests.is_empty() || targets.len() > 1 || targets.contains(&Some(SubqueryKind::Set))
        || targets.contains(&Some(SubqueryKind::Array))
        // ScalarSubquery pulls its input eagerly. Only a direct target
        // unconditionally needs that value. Nested uses need a lazy slot
        // even when the outer row has no FROM and just one subplan.
        || (targets == [Some(SubqueryKind::Scalar)]
            && !query.output.columns.iter().any(|item| matches!(item.expression, Expr::Subquery { .. })))) {
        // A projection without FROM evaluates its probes against a single
        // empty row. A LATERAL block still needs that row to carry its
        // parent bindings, even for a single scalar subquery.
        // The semi-join accepts a single input on each side. An EXISTS
        // over a join needs its complete inner plan before testing a row.
        // The two-input semi-join has no slot for a lateral parent.
        if let ([Predicate::Exists { .. }], [child]) =
            (query.predicates.as_slice(), query.apply.as_mut_slice())
        {
            if simple_exists_projection(child)
                && plain_exists(child)
                && redundant_exists_limit(child, evaluator)
            {
                child.group = None;
                child.limit = None;
            }
        }
        let simple_exists = !scope.lateral && query.input.operands.len() == 1
            && query.apply.len() == 1 && query.apply[0].input.operands.len() == 1
            && simple_subquery(&query.apply[0])
            && simple_exists_projection(&query.apply[0])
            && !matches!(&query.apply[0].input.operands[0], Operand::Scan(t) if t.sampling.is_some())
            && query.predicates.iter().any(|p| matches!(p, Predicate::Exists { .. }));
        let correlation = if scope.lateral { None } else { existence::pull_up(&mut query) };
        let fixed = !scope.lateral && fixed_exists::prove(&query).is_some();
        if targets.iter().all(Option::is_some) && !simple_exists && !fixed && correlation.is_none() {
            let mut outer = source(&mut query, scope.has_parents, evaluator)?;
            let probes = plan_probes(&mut query, targets, row_tests, evaluator)?;
            let probes = attach_source_probes(&mut outer, probes)?;
            if probes.is_empty() {
                outer
            } else {
                if !query.predicates.is_empty() {
                    outer = LogicalOperator::Filter { input: Box::new(outer), predicates: std::mem::take(&mut query.predicates) };
                }
                LogicalOperator::ScalarApply { strategy: None, outer: Box::new(outer), probes }
            }
        } else {
            subquery_filter(&mut query, correlation, scope.has_parents, evaluator)?
        }
    } else if query.apply.is_empty() {
        source(&mut query, scope.has_parents, evaluator)?
    } else if let Some(child) = query.apply.pop() {
        if targets.as_slice() != [Some(SubqueryKind::Scalar)] || !query.predicates.is_empty()
            || !query.order.is_empty() || query.group.is_some() || distinct {
            return Err(Unsupported);
        }
        LogicalOperator::ScalarSubquery { input: Box::new(build_block(child, InputScope::default(), evaluator)?) }
    } else {
        return Err(Unsupported);
    };
    if let Some(policy) = query.input.lock.take() {
        let scan = match &mut root {
            LogicalOperator::SubqueryFilter { outer, .. } => outer.as_mut(),
            LogicalOperator::ScalarApply { outer, .. } => match outer.as_mut() {
                LogicalOperator::Filter { input, .. } => input.as_mut(),
                node => node,
            },
            other => other,
        };
        if distinct || !query.having.is_empty() || query.group.is_some() || query.output.columns.iter().any(|col|
            col.expression.contains_aggregate() || matches!(col.expression, Expr::Window(_))) {
            return Err(Unsupported);
        }
        match scan {
            LogicalOperator::Scan { lock, .. } => *lock = Some(policy),
            LogicalOperator::Join { lock, .. } if !query.input.lock_targets.is_empty() => {
                *lock = Some((std::mem::take(&mut query.input.lock_targets), policy));
            }
            _ => return Err(Unsupported),
        }
    }
    if !query.definitions.is_empty() && !matches!(root, LogicalOperator::Inline { .. }) {
        return Err(Unsupported);
    }
    order_derived_union(&mut query, &mut root);
    if !query.predicates.is_empty() {
        root = LogicalOperator::Filter {
            input: Box::new(root),
            predicates: query.predicates,
        };
    }
    let input = Box::new(root);
    let columns = query.output.columns;
    let mut root = if query.group.is_some() || !query.having.is_empty()
        || columns
            .iter()
            .any(|c| c.expression.contains_aggregate())
    {
        LogicalOperator::Aggregate {
            strategy: None,
            join_scope,
            implicit_group: query.group.is_none(),
            order_uses_input: query.order.iter().any(|key| needs_row(&key.expression)),
            input,
            having: query.having,
            sets: query.group.as_mut().map(|g| std::mem::take(&mut g.sets)).unwrap_or_default(),
            keys: query.group.map(|g| g.keys).unwrap_or_default(),
            columns,
        }
    } else if columns.iter().any(|c| c.expression.contains_window())
    {
        LogicalOperator::Window { strategy:None,input, final_outputs: final_outputs(&columns, &query.order, distinct), columns }
    } else {
        // Ordinary DISTINCT compares every projected column. DISTINCT
        // ON compares an ordering prefix, so non-key sets can expand
        // after choosing the first ordered tuple of each group.
        let after_selection = distinct
            && query.output.distinct_on > 0
            && query.output.requested_order > 0
            && columns
                .iter()
                .any(|p| p.expression.contains_set_returning_call());
        let final_outputs = final_outputs(&columns, &query.order, distinct && !after_selection);
        LogicalOperator::Project { join_scope, input, final_outputs, columns }
    };
    if distinct {
        root = LogicalOperator::Distinct {
            strategy: None,
            input: Box::new(root),
            prefix: query.output.distinct_on,
            requested_order: query.output.requested_order,
            unordered_consumer: false,
        };
    }
    if !query.order.is_empty() {
        root = LogicalOperator::Order {
            strategy:None,
            input: Box::new(root),
            keys: query.order,
        };
    }
    if let Some(limit) = query.limit {
        root = match row_limit(&limit) {
            _ if distinct || limit.with_ties => LogicalOperator::Page { input: Box::new(root), limit },
            Ok(limit) => LogicalOperator::Limit { input: Box::new(root), limit },
            Err(_) => LogicalOperator::Page { input: Box::new(root), limit },
        };
    }
    Ok(root)
}

// An identity projection can request sorted UNION output directly. This
// also retains the sorted representative when equal keys differ in image.
fn order_derived_union(query: &mut Scope<'_>, root: &mut LogicalOperator<'_>) {
    if query.order.is_empty() || query.output.distinct || query.group.is_some()
        || query.limit.is_some() || !query.predicates.is_empty() || !query.having.is_empty()
        || query.order.iter().any(|key| key.comparison != sql_types::query::SortComparison::Default) {
        return;
    }
    let LogicalOperator::Inline { input, lateral: false, .. } = root else { return };
    let LogicalOperator::Distinct { input: distinct, prefix: 0, .. } = &**input else { return };
    let LogicalOperator::Project { columns, input: source, .. } = &**distinct else { return };
    if !matches!(&**source, LogicalOperator::Set { operator: SetOperator::Union, .. })
        || query.output.columns.len() != columns.len()
        || !query.output.columns.iter().enumerate().all(|(i, item)| matches!(&item.expression,
            Expr::Column(query::ColumnRef::Column(v)) if v.relation.0 == 0
                && v.identity == query::ColumnIdentity::Output(query::OutputOrdinal(i)))) {
        return;
    }
    // A derived UNION owns its duplicate-elimination key order. The
    // parent can reuse that order only for a leading sequence of keys.
    let Some(keys) = query.order.iter().enumerate().map(|(position, key)| {
        let index = key_output(&query.output.columns, &key.expression)?;
        if index != position { return None; }
        let mut key = key.clone();
        key.expression = columns.get(index)?.reference(query::OutputOrdinal(index));
        Some(key)
    }).collect::<Option<Vec<_>>>() else { return };
    let child = std::mem::replace(input, Box::new(LogicalOperator::OneRow));
    **input = LogicalOperator::Order { input: child, keys, strategy:None };
    query.order.clear();
}

// A standalone positive IN can consume a projected semi-join as a set.
// Keep probes for correlated, negated and three-valued contexts.
fn independent_membership_chain(q: &Scope<'_>) -> bool {
    let [middle] = q.apply.as_slice() else { return false };
    let [inner] = middle.apply.as_slice() else { return false };
    let key = |p: &Predicate| match p {
        Predicate::Compare { left: Expr::Column(query::ColumnRef::Column(v)), operator,
            right: Expr::Quantified { query, any: true }, .. } =>
            matches!(query.as_ref(), Expr::Subquery { index: 0, width: 1, .. })
                && v.column_type.sql_type.is_signed_integer()
                && operator.operation() == Some(query::Comparison::Eq),
        _ => false,
    };
    q.predicates.iter().any(key)
        && matches!(middle.predicates.as_slice(), [p] if key(p))
        && matches!(middle.output.columns.as_slice(), [t] if matches!(t.expression, Expr::Column(_)))
        && matches!(middle.input.operands.as_slice(), [Operand::Scan(_)])
        && middle.group.is_none() && middle.having.is_empty() && middle.input.set.is_none()
        && middle.limit.is_none() && middle.input.lock.is_none() && middle.order.is_empty()
        && !middle.output.distinct && simple_subquery(inner)
        && matches!(inner.input.operands.as_slice(), [Operand::Scan(_)])
        && matches!(inner.output.columns.as_slice(), [t] if t.expression.is_immutable()
            && t.expression.sql_type().is_some_and(|ty| ty.is_signed_integer()))
        && inner.predicates.iter().all(Predicate::is_immutable)
        && independent_probe(inner, 0) && independent_probe(middle, 0)
}

// A strict cast is still allowed to return NULL on a non-NULL input.
// Feed the converted values, including NULL, to the membership probe.
// The source column's NOT NULL property cannot justify an anti join.
fn project_membership_cast(predicate: &mut Predicate, children: &mut [Scope<'_>]) -> bool {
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
    if !simple_subquery(child) || child.output.distinct || !independent_probe(child, 0) {
        return false;
    }
    let [target] = child.output.columns.as_mut_slice() else { return false };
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
    node: &mut LogicalOperator<'sql>,
    probes: Vec<ScalarProbe<'sql>>,
) -> Result<Vec<(usize, ScalarProbe<'sql>)>, Unsupported> {
    let mut pending = probes.into_iter().map(Some).collect::<Vec<_>>();
    let bind_arguments = |input: &mut LogicalOperator<'sql>, pending: &mut [Option<ScalarProbe<'sql>>]| {
        if let LogicalOperator::FunctionScan { argument, probes, .. } = input {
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
        let LogicalOperator::Join { left, right, conditions, on_probes, .. } = node else {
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
fn probe_kinds(query: &mut Scope<'_>) -> Vec<Option<SubqueryKind>> {
    let mut kinds = vec![None; query.apply.len()];
    if kinds.is_empty() { return kinds; }
    for (_, source) in &mut query.input.joins.nodes {
        if let Source::Join { conditions, .. } = source {
            for predicate in conditions {
                nested_membership(predicate, true);
                collect_predicate(predicate, &mut kinds);
            }
        }
    }
    for relation in &query.input.operands {
        if let Operand::Function { argument, .. } = relation {
            collect_expr(argument, &mut kinds);
        }
    }
    for target in &query.output.columns {
        collect_expr(&target.expression, &mut kinds);
    }
    for key in &query.order {
        collect_expr(&key.expression, &mut kinds);
    }
    for predicate in query.predicates.iter().chain(&query.having) {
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

fn independent_probe(query: &Scope<'_>, depth: usize) -> bool {
    let outside = |expr: &Expr| expr.references_beyond(depth);
    query.input.set.as_ref().is_none_or(|set| match &set.input {
        SetInput::Compound(branches) => branches.iter().all(|b| independent_probe(&b, depth)),
        SetInput::Values { rows, .. } => !rows.iter().any(outside),
        SetInput::Recursive(..) => false,
    }) && !query.output.columns.iter().any(|item| outside(&item.expression))
        && !query.order.iter().any(|key| outside(&key.expression))
        && query.limit.as_ref().is_none_or(|limit| {
            !limit.count.iter().chain(&limit.offset).any(|bound| outside(&bound.expression))
        })
        && !query.predicates.iter().chain(&query.having).any(|p| p.any_child(outside))
        && query.group.as_ref().is_none_or(|group| {
            !group.keys.iter().any(|key| outside(&key.expression))
        })
        && query.input.joins.nodes.iter().all(|(_, source)| match source {
            Source::Table(_) => true,
            Source::Join { conditions, .. } => !conditions.iter().any(|p| p.any_child(outside)),
        })
        && query.input.operands.iter().all(|relation| match relation {
            Operand::Scan(t) => match &t.sampling {
                Some(query::SampleClause::Table { percent, seed, .. }) => !outside(percent)
                    && seed.as_deref().is_none_or(|expr| !outside(expr)),
                _ => true,
            },
            Operand::CommonTable { reference, .. } => query.definitions.get(reference.index)
                .is_some_and(|table| independent_probe(&table.plan, depth)),
            Operand::Function { argument, .. } => !outside(argument),
            Operand::Derived { query, lateral: false, snapshot: None, .. }
                if query.output.values_list => independent_probe(query, depth),
            // Inlining a constant WITH input introduces a derived relation
            // even when a filter or an outer join prevents singleton folding.
            other => singleton::literal_source(other),
        })
        && query.apply.iter().all(|child| independent_probe(child, depth + 1))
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
            || matches!(operator, query::ComparisonOperator::NamedComparison { .. })
            || left.try_return_type().is_some_and(|ty| ty.is_named_enum())
            || matches!((&*left, &*operator), (Expr::Row(_), query::ComparisonOperator::Native(_))))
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
    query: &mut Scope<'sql>,
    kinds: Vec<Option<SubqueryKind>>,
    row_tests: RowTests,
    evaluator: &dyn ExpressionEvaluator,
) -> Result<Vec<ScalarProbe<'sql>>, Unsupported> {
    let mut tests = row_tests.slots.into_iter();
    std::mem::take(&mut query.apply).into_iter().zip(kinds).map(|(mut child, kind)| {
        let kind = kind.ok_or(Unsupported)?;
        if let Some(test) = tests.next().flatten() {
            let RowTest { left, operator, any } = *test;
            let fields=child.output.columns.iter().enumerate().map(|(i,c)| {
                let ty=c.sql_type.clone().or_else(||c.expression.sql_type()).ok_or(Unsupported)?;
                Ok(Expr::Column(query::ColumnRef::Column(query::Var {
                    relation:RelationIndex(0), identity:query::ColumnIdentity::Output(query::OutputOrdinal(i)),
                    column_type:sql_types::ColumnDesc::new(ty,c.expression.nullable()),width:c.expression.width(),generated:false,
                })))
            }).collect::<Result<Vec<_>,Unsupported>>()?;
            let correlated=!independent_probe(&child,0);
            let input = Box::new(build_block(child, InputScope::probe(correlated), evaluator)?);
            let right = if fields.len() == 1 {
                fields.into_iter().next().ok_or(Unsupported)?
            } else {
                Expr::Row(fields)
            };
            let test=Box::new(SubqueryTest::Quantified{left,operator,right,any});
            return Ok(ScalarProbe::RowTest{input,test,correlated});
        }
        if kind == SubqueryKind::Set {
            if plain_exists(&child) {
                if redundant_exists_limit(&child, evaluator) {
                    child.group = None;
                    child.limit = None;
                    child.order.clear();
                } else if child.group.is_none() && child.order.is_empty() && !child.output.distinct
                    && child.apply.is_empty() && child.limit.as_ref().is_some_and(|l| row_limit(l).is_err())
                {
                    // Runtime paging must still read the bound, but EXISTS
                    // consumes only the presence of a row, never its values.
                    child.output.columns.clear();
                }
            } else if child.order.iter().any(|key| key.expression.contains_aggregate() || key.expression.contains_window())
            {
                // Ties can add rows only after a first qualifying row. Keep
                // the count and offset, but no sort key is needed for ties.
                if let Some(limit) = &mut child.limit { limit.with_ties = false; }
                // EXISTS cannot observe the sort order, but its input must
                // still compute the hidden aggregate and window targets (PG resjunk).
                for key in child.order.drain(..).filter(|key| key.expression.contains_aggregate() || key.expression.contains_window()) {
                    child.output.columns.push(query::TargetEntry {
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
        if child.input.set.is_some() || child.group.is_some() || !child.having.is_empty()
            // A window needs a logical operator so path selection can
            // group the calls before the probe consumes their results.
            || child.output.columns.iter().any(|p| p.expression.contains_window())
            // Aggregates and SRFs can change the number of rows seen by
            // EXISTS. An OFFSET can also observe duplicate elimination.
            || kind == SubqueryKind::Set && (child.output.columns.iter().any(|p|
                p.expression.contains_aggregate() || p.expression.contains_set_returning_call())
                || child.output.distinct && child.limit.as_ref().is_some_and(|l| l.offset.is_some()))
            || limit.is_err() || child.output.columns.is_empty()
            || kind == SubqueryKind::Scalar && child.output.columns.len() > 1
            || child.limit.as_ref().is_some_and(|limit| limit.with_ties)
        {
            if kind == SubqueryKind::Array && child.output.columns.len() != 1
                || kind == SubqueryKind::Scalar && child.output.columns.is_empty()
            {
                return Err(Unsupported);
            }
            let independent = independent_probe(&child, 0);
            let input = build_block(child, InputScope::probe(!independent), evaluator)?;
            return Ok(ScalarProbe::Query { kind, input: Box::new(input), independent });
        }
        for predicate in &mut child.predicates {
            nested_membership(predicate, true);
        }
        let policy = child.input.lock.take();
        if policy.is_some() && (kind == SubqueryKind::Set || child.output.columns.iter().any(|col|
            col.expression.contains_aggregate() || matches!(col.expression, Expr::Window(_)))) {
            return Err(Unsupported);
        }
        // An uncorrelated array of independent scalar results can be
        // materialized once, just like one without nested probes.
        let cache_array = kind == SubqueryKind::Array
            && child.apply.iter().all(|q| independent_probe(q, 0));
        let independent = (child.apply.is_empty() || policy.is_some() || cache_array)
            && independent_probe(&child, 0);
        let nested = probe_kinds(&mut child);
        // The source expands merged USING keys in all consumers. Keep
        // targets, sort keys and nested subqueries attached until then.
        let mut input = source(&mut child, !independent, evaluator)?;
        let tests = RowTests::new(nested.len());
        let children = plan_probes(&mut child, nested, tests, evaluator)?;
        let order = std::mem::take(&mut child.order);
        child.limit = None;
        let limit = limit?.unwrap_or_default();
        if !simple_subquery(&child) || child.output.distinct_on != 0
            || (kind != SubqueryKind::Set && child.output.columns.len() != 1) {
            return Err(Unsupported);
        }
        // EXISTS discards the projection. Scalar and array subqueries need
        // duplicate elimination before applying LIMIT or checking cardinality.
        let distinct = child.output.distinct && kind != SubqueryKind::Set;
        let mut target = child.output.columns.pop().ok_or(Unsupported)?;
        if kind == SubqueryKind::Set {
            // EXISTS tests row presence, so never evaluate its SELECT list.
            if std::iter::once(&target).chain(&child.output.columns).any(|col|
                col.expression.contains_aggregate() || matches!(col.expression, Expr::Window(_))) {
                return Err(Unsupported);
            }
            target.expression = Expr::Boolean(true);
            target.sql_type = target.expression.try_return_type().cloned();
        }
        let children = attach_source_probes(&mut input, children)?;
        if policy.is_some() {
            let LogicalOperator::Scan { lock, .. } = &mut input else { return Err(Unsupported) };
            *lock = policy;
        }
        Ok(ScalarProbe::Rows(Box::new(RowProbe {
            strategy:None,
            kind, distinct, children, order, limit, independent, input, predicates: child.predicates, target,
        })))
    }).collect()
}

// Grouping sets, aggregates, windows and set-returning targets can affect
// which rows reach the probe. Keep their input intact.
fn plain_exists(q: &Scope<'_>) -> bool {
    q.input.set.is_none() && q.having.is_empty() && q.input.lock.is_none() && !q.has_aggregates()
        && q.group.as_ref().is_none_or(|g| !g.rollup && g.sets.is_empty() && !g.keys.is_empty())
        && q.output.columns.iter().map(|p| &p.expression).chain(q.order.iter().map(|k| &k.expression))
            .all(|e| !e.contains_window() && !e.contains_set_returning_call())
}

// Positive and NULL limits preserve emptiness. Leave parameters and errors
// for execution, including when the same plan is reused with another bound.
fn redundant_exists_limit(q: &Scope<'_>, evaluator: &dyn ExpressionEvaluator) -> bool {
    let Some(limit) = &q.limit else { return true };
    if limit.offset.is_some() { return false; }
    let Some(count) = &limit.count else { return true };
    count.expression.is_immutable() && evaluator.constant_value(&count.expression)
        .is_some_and(|v| v.is_null() || matches!(v.as_i64(), Ok(Some(1..))))
}

pub(super) fn simple_exists_projection(child: &Scope<'_>) -> bool {
    child.output.columns.iter().all(|c| matches!(c.expression,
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

pub(super) fn simple_subquery(child: &Scope<'_>) -> bool {
    child.limit.is_none() && child.group.is_none() && child.having.is_empty()
        && child.input.lock.is_none() && child.input.set.is_none()
        && child.order.is_empty() && child.apply.is_empty()
        && !child.output.calc_found_rows
}

// A set predicate in WHERE only needs to know whether the outer row
// survives. Keep both blocks' column identities intact until slot assignment.
fn subquery_filter<'sql>(
    query: &mut Scope<'sql>,
    correlation: Option<Predicate>,
    has_parents: bool,
    evaluator: &dyn ExpressionEvaluator,
) -> Result<LogicalOperator<'sql>, Unsupported> {
    use query::Predicate;
    let [mut child] = std::mem::take(&mut query.apply).try_into().map_err(|_| Unsupported)?;
    // A flat scan can apply correlated predicates to each outer row. A
    // standalone join or ordered batch must instead produce its own rows
    // once, with locking and limits applied before the comparison.
    // Compute an independent expression once per inner row so a quantified
    // comparison can use its projected result as a membership key.
    let computed_key = child.predicates.is_empty()
        && matches!(query.predicates.as_slice(), [Predicate::Compare { right: Expr::Quantified { .. }, .. }])
        && child.output.columns.first().is_some_and(|t| !matches!(t.expression, Expr::Column(_))
            && !t.expression.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable))
        && independent_probe(&child, 0);
    // Keep set operations attached through the independence check. Their
    // ORDER BY and LIMIT apply to the set before probing its output slots.
    let projected = computed_key || child.input.operands.len() > 1 || !simple_subquery(&child);
    if projected && correlation.is_none() && !independent_probe(&child, 0) {
        return Err(Unsupported);
    }
    let mut test = None;
    let mut negated = false;
    let mut remaining = Vec::new();
    for predicate in std::mem::take(&mut query.predicates) {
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
                if *width != child.output.columns.len() || *width != left.value_width() {
                    return Err(Unsupported);
                }
                let mut fields = Vec::with_capacity(*width);
                for (i, column) in child.output.columns.iter().enumerate() {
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
        if test.replace((remaining.len(), check)).is_some() { return Err(Unsupported); }
    }
    let (position, test) = test.ok_or(Unsupported)?;
    query.predicates = remaining;
    let predicates = if projected { correlation.into_iter().collect() } else { std::mem::take(&mut child.predicates) };
    let inner = if projected {
        LogicalOperator::Inline {
            common_table: false,
            view: None,
            column_aliases: Vec::new(),
            row_presence: false,
            lateral: false,
            input: Box::new(build_block(child, InputScope::default(), evaluator)?),
            schema: Vec::new(),
            name: Vec::new(),
            alias: Vec::new(),
        }
    } else {
        source(&mut child, false, evaluator)?
    };
    // An outer row requires the scan and a single local filter. Without
    // parents, preserve the membership test before error-raising or volatile
    // residuals. A constant TRUE can always be removed.
    if !query.predicates.is_empty() && !negated && predicates.is_empty() {
        match super::super::values_array::sibling_condition(&test, &inner, has_parents, evaluator) {
            Some(Expr::Boolean(true)) => return source(query, has_parents, evaluator),
            Some(condition) if has_parents => {
                query.predicates.insert(position, Predicate::Truth(condition));
                return source(query, has_parents, evaluator);
            }
            _ => {}
        }
    }
    Ok(LogicalOperator::SubqueryFilter {
        strategy: None,
        negated,
        outer: Box::new(source(query, has_parents, evaluator)?),
        inner: Box::new(inner),
        predicates,
        test: Box::new(test),
    })
}
