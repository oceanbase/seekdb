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

//! Construct the initial logical operator tree from a rewritten bound query.

mod cte;
mod logical_plan;

pub use logical_plan::{LogicalPlan, RowLimit, ScalarProbe, SubqueryTest, Unsupported};

use query::{Expr, Predicate, SubqueryKind, Query, RangeTableEntry, JoinKind, RelationIndex, SetInput, Source};
use sql_types::query::SetOperator;

pub struct OptimizedQuery<'sql> {
    pub plan: LogicalPlan<'sql>,
    /// Sources already resolved by the binder but not read by the plan.
    pub unused_sources: Vec<query::RelationRef<'sql>>,
}

pub fn optimize(mut query: Query<'_>) -> Result<OptimizedQuery<'_>, Unsupported> {
    let unused_sources = cte::localize(&mut query)?;
    Ok(OptimizedQuery { plan: optimize_block(query, false)?, unused_sources })
}

fn optimize_block(mut query: Query<'_>, lateral: bool) -> Result<LogicalPlan<'_>, Unsupported> {
    if query.options.calc_found_rows
        || query.options.straight_join
        || query.output_target.is_some()
        || !query.named_window_columns.is_empty()
        || query
            .grouping
            .as_ref()
            .is_some_and(|group| group.rollup)
    {
        return Err(Unsupported);
    }
    let mut distinct = query.options.distinct;
    // The semi-join path has a single, flat inner scan. Nested and
    // sibling subqueries need independent probes on the current row.
    let probes = query.subqueries.len() > 1
        || query.subqueries.iter().any(|child| !child.subqueries.is_empty());
    for predicate in &mut query.filter {
        nested_membership(predicate, probes);
    }
    let mut targets = probe_kinds(&query);
    for (_, source) in &query.sources.nodes {
        if let Source::Join { conditions, .. } = source {
            for predicate in conditions {
                if matches!(predicate, Predicate::Exists { .. }) {
                    collect_predicate(predicate, &mut targets);
                }
            }
        }
    }
    let mut root = if let Some(set) = query.set.take() {
        distinct = match set.operator {
            SetOperator::Union => true,
            SetOperator::UnionAll | SetOperator::Except => false,
            _ => return Err(Unsupported),
        };
        match set.input {
            SetInput::Values { rows, .. } => LogicalPlan::Values { cells: rows },
            SetInput::Compound(branches) => LogicalPlan::Set {
                difference: set.operator == SetOperator::Except,
                branches: branches.into_iter().map(|b| optimize_block(b.query, lateral)).collect::<Result<_, _>>()?,
            },
            _ => return Err(Unsupported),
        }
    } else if !query.subqueries.is_empty() && (lateral || !query.sources.roots.is_empty()
        || targets.len() > 1 || targets.contains(&Some(SubqueryKind::Set))
        || targets.contains(&Some(SubqueryKind::Array))) {
        // A projection without FROM evaluates its probes against a single
        // empty row. A LATERAL block still needs that row to carry its
        // parent bindings, even for a single scalar subquery.
        // The semi-join accepts a single input on each side. An EXISTS
        // over a join needs its complete inner plan before testing a row.
        // The two-input semi-join has no slot for a lateral parent.
        let simple_exists = !lateral && query.relations.len() == 1
            && query.subqueries.len() == 1 && query.subqueries[0].relations.len() == 1
            && simple_subquery(&query.subqueries[0])
            && query.filter.iter().any(|p| matches!(p, Predicate::Exists { .. }));
        if targets.iter().all(Option::is_some) && !simple_exists {
            let mut outer = source(&mut query)?;
            let probes = plan_probes(&mut query, targets)?;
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
            subquery_filter(&mut query)?
        }
    } else if let Some(child) = query.subqueries.pop() {
        if !query.subqueries.is_empty()
            || targets.as_slice() != [Some(SubqueryKind::Scalar)]
            || query.sources.single_root().is_some()
            || !query.filter.is_empty()
            || !query.order.is_empty()
            || query.grouping.is_some()
            || distinct
        {
            return Err(Unsupported);
        }
        LogicalPlan::ScalarSubquery {
            input: Box::new(optimize_block(child, false)?),
        }
    } else {
        source(&mut query)?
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
    if !query.filter.is_empty() {
        root = LogicalPlan::Filter {
            input: Box::new(root),
            predicates: query.filter,
        };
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
    } else {
        let final_outputs = final_outputs(&columns, &query.order, distinct);
        if columns.iter().any(|column| matches!(column.expression, Expr::Window(_))) {
            LogicalPlan::Window { input, columns, final_outputs }
        } else {
            LogicalPlan::Project { input, columns, final_outputs }
        }
    };
    if distinct {
        root = LogicalPlan::Distinct {
            input: Box::new(root),
            prefix: query.options.distinct_on,
        };
    }
    if !query.order.is_empty() {
        root = LogicalPlan::Order {
            input: Box::new(root),
            keys: query.order,
        };
    }
    if let Some(limit) = query.limit {
        let Some(count) = constant_count(&limit) else {
            return Ok(LogicalPlan::Page { input: Box::new(root), limit });
        };
        root = LogicalPlan::Limit {
            input: Box::new(root),
            limit: row_limit(limit)?,
        };
    }
    Ok(root)
}

fn constant_count(limit: &query::Limit) -> Option<u64> {
    if limit.offset.is_some() {
        return None;
    }
    match limit.count.expression {
        Expr::SignedInteger { value, .. } => u64::try_from(value).ok(),
        Expr::UnsignedInteger { value, .. } => Some(value),
        _ => None,
    }
}

// A semi-join may discard a row that another OR branch would accept.
// Probe a typed array instead for nested IN and NOT IN. Restrict this
// path to types whose canonical encoding preserves SQL equality.
fn nested_membership(predicate: &mut Predicate, nested: bool) {
    use query::Comparison;
    use sql_types::Oid;
    let visit = |expr: &mut Expr| {
        if let Expr::Predicate(p) = expr { nested_membership(p, true); }
    };
    match predicate {
        Predicate::Not(e) | Predicate::Truth(e) | Predicate::NullTest { operand: e, .. } => visit(e),
        Predicate::Logical { operands, .. } => operands.iter_mut().for_each(visit),
        Predicate::Compare { left, operator, right: Expr::Quantified { query, any }, .. }
            if nested && matches!((*operator, *any), (Comparison::Eq, true) | (Comparison::Ne, false)) =>
        {
            let Expr::Subquery { width: 1, kind, return_type: Some(ty), .. } = query.as_mut() else { return };
            let element = ty.oid();
            if !matches!(element, Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::UUID | Oid::TEXT)
                || left.try_return_type().map(|t| t.oid()) != Some(element) { return; }
            let Some(array) = element.array_type() else { return };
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
    mut node: &mut LogicalPlan<'sql>,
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
    while let LogicalPlan::Join { left, right, conditions, exists, .. } = node {
        bind_arguments(right, &mut pending)?;
        for predicate in conditions.extract_if(.., |p| matches!(p, Predicate::Exists { .. })) {
            let Predicate::Exists { query: Expr::Subquery { index, kind: SubqueryKind::Set, .. }, negated } = predicate
                else { return Err(Unsupported) };
            let probe = pending.get_mut(index).and_then(Option::take).ok_or(Unsupported)?;
            exists.push((negated, probe));
        }
        node = left;
    }
    bind_arguments(node, &mut pending)?;
    Ok(pending.into_iter().enumerate().filter_map(|(id, p)| Some((id, p?))).collect())
}

fn probe_kinds(query: &Query<'_>) -> Vec<Option<SubqueryKind>> {
    let mut kinds = vec![None; query.subqueries.len()];
    if kinds.is_empty() { return kinds; }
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
    for predicate in &query.filter {
        collect_predicate(predicate, &mut kinds);
    }
    kinds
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
        Expr::Predicate(p) => collect_predicate(p, kinds),
        Expr::Call { operands, .. } | Expr::Coalesce { operands, .. } | Expr::Concat { operands, .. } =>
            operands.iter().for_each(|e| collect_expr(e, kinds)),
        Expr::Aggregate(aggregate) => {
            if let Some(test) = &aggregate.filter { collect_expr(test, kinds); }
            for argument in &aggregate.arguments { collect_expr(argument, kinds); }
            for key in &aggregate.order { collect_expr(&key.expression, kinds); }
        }
        Expr::Case(case) => {
            if let Some(selector) = &case.operand { collect_expr(selector, kinds); }
            for [test, value] in &case.arms {
                collect_expr(test, kinds);
                collect_expr(value, kinds);
            }
            collect_expr(&case.otherwise, kinds);
        }
        _ => {}
    }
}

// A nested EXISTS may refer to the locking query's candidate row without
// correlating that query to the surrounding UPDATE. Such a scalar query
// chooses one row for the whole statement, even with SKIP LOCKED.
fn independent_probe(query: &Query<'_>, depth: usize) -> bool {
    let outside = |expr: &Expr| expr.references_beyond(depth);
    query.set.as_ref().is_none_or(|set| match &set.input {
        SetInput::Compound(branches) => branches.iter().all(|b| independent_probe(&b.query, depth)),
        SetInput::Values { rows, .. } => !rows.iter().any(outside),
        SetInput::Recursive(_) => false,
    }) && !query.projection.iter().any(|item| outside(&item.expression))
        && !query.order.iter().any(|key| outside(&key.expression))
        && !query.filter.iter().any(|p| p.any_operand(outside))
        && query.sources.nodes.iter().all(|(_, source)| match source {
            Source::Table(_) => true,
            Source::Join { conditions, .. } => !conditions.iter().any(|p| p.any_operand(outside)),
        })
        && query.relations.iter().all(|relation| match relation {
            RangeTableEntry::Table(_) => true,
            RangeTableEntry::CommonTable { reference, .. } => query.common_tables.get(reference.index)
                .is_some_and(|table| independent_probe(&table.query, depth)),
            RangeTableEntry::Generator { argument, .. } => !outside(argument),
            _ => false,
        })
        && query.subqueries.iter().all(|child| independent_probe(child, depth + 1))
}

fn plan_probes<'sql>(
    query: &mut Query<'sql>,
    kinds: Vec<Option<SubqueryKind>>,
) -> Result<Vec<ScalarProbe<'sql>>, Unsupported> {
    std::mem::take(&mut query.subqueries).into_iter().zip(kinds).map(|(mut child, kind)| {
        let kind = kind.ok_or(Unsupported)?;
        let count = child.limit.as_ref().map_or(Some(u64::MAX), constant_count);
        // The set owns its branch projections and duplicate elimination.
        // A row probe needs a target. A zero-column EXISTS still produces
        // rows, so keep its complete input just as for runtime paging.
        if child.set.is_some() || count.is_none() || child.projection.is_empty() {
            if kind != SubqueryKind::Set && child.projection.len() != 1 { return Err(Unsupported); }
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
        let independent = (child.subqueries.is_empty() || policy.is_some()) && independent_probe(&child, 0);
        let nested = probe_kinds(&child);
        let children = plan_probes(&mut child, nested)?;
        let order = std::mem::take(&mut child.order);
        child.limit = None;
        let count = count.ok_or(Unsupported)?;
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
        let mut input = source(&mut child)?;
        let children = attach_source_probes(&mut input, children)?;
        if policy.is_some() {
            let LogicalPlan::Scan { lock, .. } = &mut input else { return Err(Unsupported) };
            *lock = policy;
        }
        Ok(ScalarProbe::Rows(Box::new(logical_plan::RowProbe {
            kind, distinct, children, order, count, independent, input, predicates: child.filter, target,
        })))
    }).collect()
}

fn simple_subquery(child: &Query<'_>) -> bool {
    child.limit.is_none() && child.grouping.is_none() && child.having.is_empty()
        && child.lock.is_none() && child.set.is_none()
        && child.order.is_empty() && child.subqueries.is_empty()
        && child.output_target.is_none() && !child.options.calc_found_rows
}

// A set predicate in WHERE only needs to know whether the outer row
// survives. Keep both blocks' column identities intact until slot assignment.
fn subquery_filter<'sql>(query: &mut Query<'sql>) -> Result<LogicalPlan<'sql>, Unsupported> {
    use query::Predicate;
    let [mut child] = std::mem::take(&mut query.subqueries).try_into().map_err(|_| Unsupported)?;
    let set = child.set.take();
    // A flat scan can apply correlated predicates to each outer row. A
    // standalone join or ordered batch must instead produce its own rows
    // once, with locking and limits applied before the comparison.
    let projected = set.is_none() && (child.relations.len() > 1 || !simple_subquery(&child));
    if projected {
        if !independent_probe(&child, 0) { return Err(Unsupported); }
    } else if !simple_subquery(&child) {
        return Err(Unsupported);
    }
    let mut test = None;
    let mut remaining = Vec::new();
    for predicate in std::mem::take(&mut query.filter) {
        let check = match predicate {
            Predicate::Exists { query: Expr::Subquery { index: 0, .. }, negated } => {
                // A plain EXISTS never evaluates its target list. An aggregate
                // could change the number of rows even without GROUP BY.
                if !child.projection.iter().all(|c| matches!(c.expression,
                    Expr::Column(_) | Expr::OuterColumn { .. } | Expr::Null
                    | Expr::Boolean(_) | Expr::SignedInteger { .. }
                    | Expr::UnsignedInteger { .. } | Expr::Literal(_))) {
                    return Err(Unsupported);
                }
                SubqueryTest::Exists { negated }
            }
            Predicate::Compare { left, operator, right: Expr::Quantified { query, any }, .. } => {
                // Substitute the projected value, preserving any implicit cast
                // selected for the right operand of ANY or ALL.
                let mut right = *query;
                let mut input = &mut right;
                while let Expr::Call {
                    function: query::Function::CatalogCast { .. } | query::Function::Cast | query::Function::AssignmentCast, operands, ..
                } = input {
                    let [operand] = operands.as_mut() else { return Err(Unsupported) };
                    input = operand;
                }
                if !matches!(input, Expr::Subquery { index: 0, width: 1, .. }) {
                    return Err(Unsupported);
                }
                let column = child.projection.first().ok_or(Unsupported)?;
                *input = if projected {
                    let ty = column.sql_type.clone().or_else(|| column.expression.sql_type()).ok_or(Unsupported)?;
                    Expr::Column(query::ColumnRef::Column(query::Var {
                        relation: RelationIndex(0),
                        identity: query::ColumnIdentity::Output(query::OutputOrdinal(0)),
                        column_type: sql_types::ColumnDesc::new(ty, column.expression.nullable()),
                        width: column.expression.width(),
                        generated: false,
                    }))
                } else {
                    column.expression.clone()
                };
                SubqueryTest::Quantified { left, operator, right, any }
            }
            other => { remaining.push(other); continue; }
        };
        if test.replace(check).is_some() { return Err(Unsupported); }
    }
    query.filter = remaining;
    let predicates = if projected { Vec::new() } else { std::mem::take(&mut child.filter) };
    let inner = if projected || set.is_some() {
        child.set = set;
        LogicalPlan::Inline {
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
        outer: Box::new(source(query)?),
        inner: Box::new(inner),
        predicates,
        test: Box::new(test.ok_or(Unsupported)?),
    })
}

fn source<'sql>(query: &mut Query<'sql>) -> Result<LogicalPlan<'sql>, Unsupported> {
    if query.sources.roots.is_empty() && query.relations.is_empty() {
        return Ok(LogicalPlan::OneRow);
    }
    let mut definitions = std::mem::take(&mut query.common_tables).into_iter()
        .map(|table| Some(table.query)).collect::<Vec<_>>();
    if let Some(Source::Table(id)) = query.sources.single_root() {
        let [relation] = std::mem::take(&mut query.relations).try_into().map_err(|_| Unsupported)?;
        scan(*id, relation, &mut definitions)
    } else {
        // Comma-separated FROM items form a Cartesian product. Append each
        // left-deep chain in binding order, keeping its own ON clauses.
        let mut inputs = Vec::new();
        for root in std::mem::take(&mut query.sources.roots) {
            let start = inputs.len();
            let mut current = root;
            loop {
                let pos = query.sources.nodes.iter().position(|(id,_)| *id == current).ok_or(Unsupported)?;
                match query.sources.nodes.swap_remove(pos).1 {
                    Source::Table(id) => {
                        inputs.push((id, JoinKind::Inner, Vec::new()));
                        break;
                    }
                    Source::Join { left, right, kind, conditions, keys } => {
                        if start != 0 && matches!(kind, JoinKind::Full | JoinKind::Right) {
                            return Err(Unsupported);
                        }
                        // USING on a full join returns the surviving side's
                        // value. Qualified columns still refer to each input.
                        for key in keys.into_iter().filter_map(|k| k.coalesced) {
                            for target in &mut query.projection {
                                if matches!(&target.expression, Expr::Column(query::ColumnRef::Coalesced { index, .. }) if *index == key.index) {
                                    let ty = &key.column_type.sql_type;
                                    if [&key.left, &key.right].iter().any(|c| &c.descriptor().sql_type != ty) {
                                        return Err(Unsupported);
                                    }
                                    target.expression = Expr::Coalesce {
                                        operands: Box::new([Expr::Column(key.left.clone()), Expr::Column(key.right.clone())]),
                                        return_type: ty.clone(),
                                        nullable: key.column_type.nullable,
                                    };
                                }
                            }
                        }
                        let Some(Source::Table(id)) = query.sources.get(right) else {return Err(Unsupported)};
                        inputs.push((*id, kind, conditions));
                        current = left;
                    }
                }
            }
            inputs[start..].reverse();
        }
        if inputs.len() != query.relations.len() { return Err(Unsupported); }
        let mut plan = None;
        for (n, ((id, kind, conditions), relation)) in inputs.into_iter()
            .zip(std::mem::take(&mut query.relations)).enumerate() {
            if id != RelationIndex(n) { return Err(Unsupported); }
            let right = scan(id, relation, &mut definitions)?;
            plan = Some(match plan {
                None => right,
                Some(left) => LogicalPlan::Join {
                    lock: None, exists: Vec::new(),
                    left: Box::new(left), right: Box::new(right), kind, conditions,
                },
            });
        }
        plan.ok_or(Unsupported)
    }
}

fn scan<'sql>(id: RelationIndex, relation: RangeTableEntry<'sql>, definitions: &mut [Option<Query<'sql>>])
    -> Result<LogicalPlan<'sql>, Unsupported>
{
    let table = match relation {
        RangeTableEntry::CommonTable { reference, name, alias } if reference.levels == 0 => {
            let child = definitions.get_mut(reference.index).and_then(Option::take).ok_or(Unsupported)?;
            return Ok(LogicalPlan::Inline {
                lateral: false,
                input: Box::new(optimize_block(child, false)?),
                schema: Vec::new(),
                name: name.to_vec(),
                alias: alias.unwrap_or(name).into_owned(),
            });
        }
        RangeTableEntry::Generator { argument, ordinality, function_source: true, .. } =>
            return Ok(LogicalPlan::FunctionScan { argument, ordinality, probes: Vec::new() }),
        RangeTableEntry::Table(table) => table,
        RangeTableEntry::Derived { query, snapshot: None, hybrid_search: false, lateral, alias, .. } => {
            return Ok(LogicalPlan::Inline {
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
                lateral: false,
                input: Box::new(optimize_block(*query, false)?),
                alias: table.alias.map_or_else(|| table.name.clone(), |name| name.into_owned()),
                schema: table.schema,
                name: table.name,
            });
        }
        _ => return Err(Unsupported),
    };
    if table.snapshot.is_some() || table.sampling.is_some() || table.partitions.is_some() {
        return Err(Unsupported);
    }
    Ok(LogicalPlan::Scan { relation: id, table, lock: None })
}
