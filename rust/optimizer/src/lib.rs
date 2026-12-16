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

mod logical_plan;

pub use logical_plan::{LogicalPlan, RowLimit, ScalarProbe, SubqueryTest, Unsupported};

use query::{Expr, Predicate, SubqueryKind, Query, RangeTableEntry, JoinKind, RelationIndex, SetInput, Source};
use sql_types::query::SetOperator;

pub fn optimize(mut query: Query<'_>) -> Result<LogicalPlan<'_>, Unsupported> {
    // Named window columns track dependencies. Each bound window call
    // already carries the resolved partition, ordering and frame.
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
    let targets = probe_kinds(&query);
    let mut root = if let Some(set) = query.set.take() {
        distinct = match set.operator {
            SetOperator::Union => true,
            SetOperator::UnionAll => false,
            _ => return Err(Unsupported),
        };
        match set.input {
            SetInput::Values { rows, .. } => LogicalPlan::Values { cells: rows },
            SetInput::Compound(branches) => LogicalPlan::Append {
                branches: branches.into_iter().map(|b| optimize(b.query)).collect::<Result<_, _>>()?,
            },
            _ => return Err(Unsupported),
        }
    } else if !query.subqueries.is_empty() && (!query.sources.roots.is_empty()
        || targets.len() > 1 || targets.contains(&Some(SubqueryKind::Set))) {
        // A projection without FROM evaluates its probes against a single
        // empty row. There is no outer table for a semi-join in that case.
        if targets.iter().all(Option::is_some) && !(query.relations.len() == 1 && targets.len() == 1
            && query.filter.iter().any(|p| matches!(p, Predicate::Exists { .. }))) {
            let mut outer = source(&mut query)?;
            if !query.filter.is_empty() {
                outer = LogicalPlan::Filter { input: Box::new(outer), predicates: std::mem::take(&mut query.filter) };
            }
            let probes = plan_probes(&mut query, targets)?;
            LogicalPlan::ScalarApply { outer: Box::new(outer), probes }
        }
    };
    if let Some(policy) = query.lock.take() {
        let scan = match &mut root {
            LogicalPlan::SubqueryFilter { outer, .. } => outer.as_mut(),
            other => other,
        };
        let LogicalPlan::Scan { lock, .. } = scan else { return Err(Unsupported) };
        if distinct || !query.having.is_empty() || query.grouping.is_some() || query.projection.iter().any(|col|
            col.expression.contains_aggregate() || matches!(col.expression, Expr::Window(_))) {
            return Err(Unsupported);
        }
        *lock = Some(policy);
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
        if let Expr::Parameter(parameter) = &limit.count.expression {
            use query::BoundParameter;
            let (slot, ty) = match parameter {
                BoundParameter::Prepare { index, sql_type } =>
                    (*index, sql_type.clone().unwrap_or_else(|| sql_types::Oid::INT8.sql_type())),
                BoundParameter::Value { index, parameter_type } => (*index, parameter_type.clone()),
            };
            if limit.offset.is_some() || !ty.is_signed_integer() {
                return Err(Unsupported);
            }
            return Ok(LogicalPlan::ParameterLimit { input: Box::new(root), slot, ty });
        }
        let count = limit_count(limit)?;
        root = LogicalPlan::Limit {
            input: Box::new(root),
            limit: row_limit(limit)?,
        };
    }
    Ok(root)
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

fn row_limit(limit: query::Limit) -> Result<RowLimit, Unsupported> {
    let integer = |value: query::LimitValue| match value.expression {
        Expr::SignedInteger { value, .. } => u64::try_from(value).map_err(|_| Unsupported),
        Expr::UnsignedInteger { value, .. } => Ok(value),
        _ => Err(Unsupported),
    };
    Ok(RowLimit {
        count: limit.count.map(integer).transpose()?,
        offset: limit.offset.map(integer).transpose()?.unwrap_or_default(),
    })
}

// Only quantified comparisons require the separate set-filter path.
// Scalar, ARRAY and EXISTS results are lazy slots in the current row.
fn probe_kinds(query: &Query<'_>) -> Vec<Option<SubqueryKind>> {
    let mut kinds = vec![None; query.subqueries.len()];
    if kinds.is_empty() { return kinds; }
    for target in &query.projection {
        collect_expr(&target.expression, &mut kinds);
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
    } else {
        expr.for_each_child(|child| collect_expr(child, kinds));
    }
}

fn plan_probes<'sql>(
    query: &mut Query<'sql>,
    kinds: Vec<Option<SubqueryKind>>,
) -> Result<Vec<ScalarProbe<'sql>>, Unsupported> {
    std::mem::take(&mut query.subqueries).into_iter().zip(kinds).map(|(mut child, kind)| {
        let kind = kind.ok_or(Unsupported)?;
        if kind == SubqueryKind::Set && child.set.is_some() {
            // Unlike an ordinary EXISTS, the set operation owns its projections.
            // Run the complete set plan and test only the presence of its rows.
            let expression = Expr::Boolean(true);
            let target = query::TargetEntry {
                sql_type: expression.try_return_type().cloned(), expression,
                source_name: Default::default(), original_name: None, display_name: Default::default(),
                from_star: false, explicit_alias: false, parameter_template: None,
            };
            let input = LogicalPlan::Inline {
                lateral: false, input: Box::new(optimize(child)?),
                schema: Vec::new(), name: Vec::new(), alias: Vec::new(),
            };
            return Ok(ScalarProbe {
                kind, children: Vec::new(), order: Vec::new(), count: 1, independent: true,
                input, predicates: Vec::new(), target,
            });
        }
        let nested = probe_kinds(&child);
        let children = plan_probes(&mut child, nested)?;
        let order = std::mem::take(&mut child.order);
        let limit = child.limit.take().map(row_limit).transpose()?.unwrap_or_default();
        if !simple_subquery(&child) || child.options.distinct || child.projection.len() != 1 {
            return Err(Unsupported);
        }
        let mut target = child.projection.pop().ok_or(Unsupported)?;
        if kind == SubqueryKind::Set {
            // EXISTS tests row presence, so never evaluate its SELECT list.
            if matches!(target.expression, Expr::Aggregate(_) | Expr::Window(_)) {
                return Err(Unsupported);
            }
            target.expression = Expr::Boolean(true);
            target.sql_type = target.expression.try_return_type().cloned();
        }
        // An independent scalar subquery has one result for the whole
        // statement, even if its projection calls a volatile function.
        let independent = children.is_empty()
            && !target.expression.references_outer()
            && !order.iter().any(|key| key.expression.references_outer())
            && !child.filter.iter().any(|p| p.any_child(Expr::references_outer))
            && child.sources.nodes.iter().all(|(_, source)| match source {
                Source::Table(_) => true,
                Source::Join { conditions, .. } => !conditions.iter().any(|p| p.any_child(Expr::references_outer)),
            })
            && child.relations.iter().all(|relation| match relation {
                RangeTableEntry::Table(_) => true,
                RangeTableEntry::Generator { argument, .. } => !argument.references_outer(),
                _ => false,
            });
        Ok(ScalarProbe { kind, children, order, limit, independent, input: source(&mut child)?, predicates: child.filter, target })
    }).collect()
}

fn simple_subquery(child: &Query<'_>) -> bool {
    child.limit.is_none() && child.grouping.is_none() && child.having.is_empty()
        && child.lock.is_none() && child.set.is_none()
        && child.order.is_empty() && child.subqueries.is_empty() && child.common_tables.is_empty()
        && child.output_target.is_none() && !child.options.calc_found_rows
}

// A set predicate in WHERE only needs to know whether the outer row
// survives. Keep both blocks' column identities intact until slot assignment.
fn subquery_filter<'sql>(query: &mut Query<'sql>) -> Result<LogicalPlan<'sql>, Unsupported> {
    use query::Predicate;
    let [mut child] = std::mem::take(&mut query.subqueries).try_into().map_err(|_| Unsupported)?;
    let set = child.set.take();
    if !simple_subquery(&child) { return Err(Unsupported); }
    let mut inner = if set.is_none() { Some(source(&mut child)?) } else { None };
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
                *input = child.projection.first().ok_or(Unsupported)?.expression.clone();
                SubqueryTest::Quantified { left, operator, right, any }
            }
            other => { remaining.push(other); continue; }
        };
        if test.replace(check).is_some() { return Err(Unsupported); }
    }
    query.filter = remaining;
    let predicates = std::mem::take(&mut child.filter);
    if let Some(set) = set {
        child.set = Some(set);
        inner = Some(LogicalPlan::Inline {
            lateral: false,
            input: Box::new(optimize(child)?),
            schema: Vec::new(),
            name: Vec::new(),
            alias: Vec::new(),
        });
    }
    Ok(LogicalPlan::SubqueryFilter {
        outer: Box::new(source(query)?),
        inner: Box::new(inner.ok_or(Unsupported)?),
        predicates,
        test: Box::new(test.ok_or(Unsupported)?),
    })
}

/// Bind single-use dependencies in declaration order. Keep consumed slots
/// vacant so the final FROM can still visit the definitions in any order.
/// A second reference requires materialization and must not duplicate work.
fn inline_dependencies<'sql>(
    tables: Vec<query::CommonTableExpr<'sql>>,
) -> Result<Vec<Option<Query<'sql>>>, Unsupported> {
    let mut definitions: Vec<Option<query::CommonTableExpr<'sql>>> = Vec::with_capacity(tables.len());
    for mut table in tables {
        let body = &mut table.query;
        let enclosing = usize::from(!body.common_tables.is_empty());
        for relation in &mut body.relations {
            let RangeTableEntry::CommonTable { reference, .. } = relation else { continue };
            if reference.levels == enclosing {
                let dependency = definitions.get_mut(reference.index).and_then(Option::take).ok_or(Unsupported)?;
                reference.index = body.common_tables.len();
                reference.levels = 0;
                body.common_tables.push(dependency);
            }
        }
        definitions.push(Some(table));
    }
    Ok(definitions.into_iter().map(|table| table.map(|t| t.query)).collect())
}

fn source<'sql>(query: &mut Query<'sql>) -> Result<LogicalPlan<'sql>, Unsupported> {
    if query.sources.roots.is_empty() && query.relations.is_empty() {
        return Ok(LogicalPlan::OneRow);
    }
    let mut definitions = inline_dependencies(std::mem::take(&mut query.common_tables))?;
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
                input: Box::new(optimize(child)?),
                schema: Vec::new(),
                name: name.to_vec(),
                alias: alias.unwrap_or(name).into_owned(),
            });
        }
        RangeTableEntry::Generator { argument, ordinality, function_source: true, .. } =>
            return Ok(LogicalPlan::FunctionScan {argument, ordinality}),
        RangeTableEntry::Table(table) => table,
        RangeTableEntry::Derived { query, snapshot: None, hybrid_search: false, lateral, alias, .. } => {
            return Ok(LogicalPlan::Inline {
                lateral,
                input: Box::new(optimize(*query)?),
                schema: Vec::new(),
                name: alias.to_vec(),
                alias: alias.into_owned(),
            });
        }
        RangeTableEntry::View { table, query } if table.snapshot.is_none() && table.sampling.is_none()
            && table.partitions.is_none() && table.index_hints.is_none() => {
            return Ok(LogicalPlan::Inline {
                lateral: false,
                input: Box::new(optimize(*query)?),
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
