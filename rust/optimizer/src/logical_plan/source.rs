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

//! Build the FROM tree and resolve join keys within their original scopes.

use super::{build_block, LogicalOperator, Unsupported};
use query::{Expr, JoinKind, Predicate, Query, RangeTableEntry, RelationIndex, SetInput, Source};

// LATERAL in a parenthesized product can reference any preceding
// sibling. Keep the whole product on one join spine, in SQL leaf order,
// without crossing an outer join or moving a qualification.
fn join_operands<'sql>(
    mut left: LogicalOperator<'sql>, right: LogicalOperator<'sql>,
    kind: query::JoinKind, conditions: Vec<Predicate>, lateral: bool,
) -> LogicalOperator<'sql> {
    let join = |left, right, conditions| LogicalOperator::Join {
        strategy: None, lock: None, on_probes: Vec::new(), left: Box::new(left), right: Box::new(right), kind, conditions,
    };
    if !lateral || kind != query::JoinKind::Inner || !conditions.is_empty()
        || !matches!(right, LogicalOperator::Join { .. })
    {
        return join(left, right, conditions);
    }
    let mut pending = vec![right];
    while let Some(next) = pending.pop() {
        match next {
            LogicalOperator::Join {
                kind: query::JoinKind::Inner, conditions, on_probes, lock: None, left, right, ..
            } if conditions.is_empty() && on_probes.is_empty() => {
                pending.push(*right);
                pending.push(*left);
            }
            operand => left = join(left, operand, Vec::new()),
        }
    }
    left
}

pub(super) fn source<'sql>(query: &mut Query<'sql>) -> Result<LogicalOperator<'sql>, Unsupported> {
    if query.sources.roots.is_empty() && query.relations.is_empty() {
        return Ok(LogicalOperator::OneRow);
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
                            LogicalOperator::Join {
                                left: Box::new(plan.take().ok_or(Unsupported)?), right: Box::new(input),
                                strategy: None, lock: None, on_probes: Vec::new(), kind: JoinKind::Inner, conditions: Vec::new(),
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
                Some(left) => LogicalOperator::Join {
                    strategy: None, lock: None, on_probes: Vec::new(), kind: JoinKind::Inner, conditions: Vec::new(),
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
    -> Result<LogicalOperator<'sql>, Unsupported>
{
    let table = match relation {
        RangeTableEntry::CommonTable { reference, name, alias } if reference.levels == 0 => {
            let (child, mut column_aliases) = definitions.get_mut(reference.index).and_then(Option::take).ok_or(Unsupported)?;
            let mut input = build_block(child, false)?;
            if let LogicalOperator::Recursive { anchor, .. } = &mut input {
                anchor.work.columns = std::mem::take(&mut column_aliases);
            }
            return Ok(LogicalOperator::Inline {
                common_table: true,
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
        RangeTableEntry::Generator { argument, ordinality, alias, columns, cast, function_source: true, .. } =>
            return Ok(LogicalOperator::FunctionScan { argument, ordinality, alias, columns, cast, probes: Vec::new() }),
        RangeTableEntry::Table(table) => table,
        RangeTableEntry::Derived { query, snapshot: None, hybrid_search: false, lateral, alias, column_aliases, .. } => {
            return Ok(LogicalOperator::Inline {
                common_table: false,
                view: None,
                column_aliases,
                row_presence: query.options.row_presence,
                lateral,
                input: Box::new(build_block(*query, lateral)?),
                schema: Vec::new(),
                name: alias.to_vec(),
                alias: alias.into_owned(),
            });
        }
        RangeTableEntry::View { table, query } if table.snapshot.is_none() && table.sampling.is_none()
            && table.partitions.is_none() && table.index_hints.is_none() => {
            return Ok(LogicalOperator::Inline {
                common_table: false,
                view: Some(table.id),
                column_aliases: Vec::new(),
                row_presence: query.options.row_presence,
                lateral: false,
                input: Box::new(build_block(*query, false)?),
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
        return Ok(LogicalOperator::Sample { table, block, percent: *percent, seed: seed.map(|s| *s) });
    }
    Ok(LogicalOperator::Scan { relation: id, table, lock: None, strategy: None })
}

/// Visit each expression root with its parameter-frame depth. Only
/// scalar subqueries and lateral inputs add a frame. Set branches,
/// WITH definitions and ordinary derived tables inherit the parent scope.
pub(crate) fn visit_scoped_expressions(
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
