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

//! Build the initial logical tree from a rewritten bound query.

use super::{
    subquery::{plan_probes, probe_kinds, subquery_filter},
    LogicalPlan, RowLimit, Unsupported,
};
use query::{
    Expr, JoinKind, Predicate, Query, RangeTableEntry, RelationIndex, SetInput, Source, SubqueryKind,
};
use sql_types::query::SetOperator;

pub fn logical_plan(mut query: Query<'_>) -> Result<LogicalPlan<'_>, Unsupported> {
    // Named window columns track dependencies. Each bound window call
    // already carries the resolved partition, ordering and frame.
    if query.options.calc_found_rows
        || query.lock.is_some()
        || query.output_target.is_some()
        || query.grouping.as_ref().is_some_and(|group| group.rollup)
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
                branches: branches
                    .into_iter()
                    .map(|b| logical_plan(b.query))
                    .collect::<Result<_, _>>()?,
            },
            _ => return Err(Unsupported),
        }
    } else if query.subqueries.is_empty() {
        source(&mut query)?
    } else if query.sources.roots.is_empty() && targets.as_slice() == [Some(SubqueryKind::Scalar)] {
        if !query.filter.is_empty() || !query.order.is_empty() || query.grouping.is_some() || distinct {
            return Err(Unsupported);
        }
        let child = query.subqueries.pop().ok_or(Unsupported)?;
        LogicalPlan::ScalarSubquery {
            input: Box::new(logical_plan(child)?),
        }
    } else {
        // Semi-joins can stop on the first match. A paginated EXISTS needs
        // a probe so the child applies its own OFFSET and LIMIT first.
        let simple_exists = !query.sources.roots.is_empty()
            && matches!(query.subqueries.as_slice(), [child] if child.limit.is_none())
            && query.filter.iter().any(|p| matches!(p, Predicate::Exists { .. }));
        if simple_exists || targets.iter().any(Option::is_none) {
            subquery_filter(&mut query)?
        } else {
            let mut outer = source(&mut query)?;
            if !query.filter.is_empty() {
                outer = LogicalPlan::Filter {
                    input: Box::new(outer),
                    predicates: std::mem::take(&mut query.filter),
                };
            }
            let probes = plan_probes(&mut query, targets)?;
            LogicalPlan::ScalarApply {
                outer: Box::new(outer),
                probes,
            }
        }
    };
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
    let mut root = if query.grouping.is_some() || !query.having.is_empty() || columns.iter().any(|c| c.expression.contains_aggregate()) {
        LogicalPlan::Aggregate {
            having: query.having,
            input,
            keys: query.grouping.map(|g| g.keys).unwrap_or_default(),
            columns,
        }
    } else {
        let final_outputs = final_outputs(&columns, &query.order, distinct);
        if columns
            .iter()
            .any(|column| matches!(column.expression, Expr::Window(_)))
        {
            LogicalPlan::Window {
                input,
                columns,
                final_outputs,
            }
        } else {
            LogicalPlan::Project {
                input,
                columns,
                final_outputs,
            }
        }
    };
    if distinct {
        root = LogicalPlan::Distinct {
            input: Box::new(root),
        };
    }
    if !query.order.is_empty() {
        root = LogicalPlan::Order {
            input: Box::new(root),
            keys: query.order,
        };
    }
    if let Some(limit) = query.limit {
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
    columns
        .iter()
        .enumerate()
        .filter_map(|(index, column)| {
            (!required[index]
                && !matches!(column.expression, Expr::Window(_) | Expr::Column(_))
                && !contains_probe(&column.expression))
            .then_some(index)
        })
        .collect()
}

pub(super) fn row_limit(limit: query::Limit) -> Result<RowLimit, Unsupported> {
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

pub(super) fn source<'sql>(query: &mut Query<'sql>) -> Result<LogicalPlan<'sql>, Unsupported> {
    if query.sources.roots.is_empty() && query.relations.is_empty() {
        return Ok(LogicalPlan::OneRow);
    }
    // A single-use local CTE can be planned like a derived table, on
    // either side of a join. Never duplicate a multiply referenced query.
    let mut common = std::mem::take(&mut query.common_tables).into_iter().map(Some).collect::<Vec<_>>();
    let mut input = |id, relation| match relation {
        RangeTableEntry::CommonTable { reference, name, alias, .. } if reference.levels == 0 => {
            let child = common.get_mut(reference.index).and_then(Option::take).ok_or(Unsupported)?;
            Ok(LogicalPlan::Inline {
                lateral: false,
                input: Box::new(logical_plan(child.query)?),
                schema: Vec::new(),
                name: name.to_vec(),
                alias: alias.unwrap_or(name).to_vec(),
            })
        }
        relation => scan(id, relation),
    };
    if let Some(Source::Table(id)) = query.sources.single_root() {
        let [relation] = std::mem::take(&mut query.relations).try_into().map_err(|_| Unsupported)?;
        input(*id, relation)
    } else {
        // Comma-separated FROM items form a Cartesian product. Append each
        // left-deep chain in binding order, keeping its own ON clauses.
        let mut inputs = Vec::new();
        for root in std::mem::take(&mut query.sources.roots) {
            let start = inputs.len();
            let mut current = root;
            loop {
                let pos = query
                    .sources
                    .nodes
                    .iter()
                    .position(|(id, _)| *id == current)
                    .ok_or(Unsupported)?;
                match query.sources.nodes.swap_remove(pos).1 {
                    Source::Table(id) => {
                        inputs.push((id, JoinKind::Inner, Vec::new()));
                        break;
                    }
                    Source::Join {
                        left,
                        right,
                        kind,
                        conditions,
                        keys,
                    } => {
                        if start != 0 && matches!(kind, JoinKind::Full | JoinKind::Right) {
                            return Err(Unsupported);
                        }
                        // USING on a full join returns the surviving side's
                        // value. Qualified columns still refer to each input.
                        for key in keys.into_iter().filter_map(|k| k.coalesced) {
                            for target in &mut query.projection {
                                if matches!(&target.expression, Expr::Column(query::ColumnRef::Coalesced { index, .. }) if *index == key.index)
                                {
                                    let ty = &key.column_type.sql_type;
                                    if [&key.left, &key.right]
                                        .iter()
                                        .any(|c| &c.descriptor().sql_type != ty)
                                    {
                                        return Err(Unsupported);
                                    }
                                    target.expression = Expr::Coalesce {
                                        operands: Box::new([
                                            Expr::Column(key.left.clone()),
                                            Expr::Column(key.right.clone()),
                                        ]),
                                        return_type: ty.clone(),
                                        nullable: key.column_type.nullable,
                                    };
                                }
                            }
                        }
                        let Some(Source::Table(id)) = query.sources.get(right) else {
                            return Err(Unsupported);
                        };
                        inputs.push((*id, kind, conditions));
                        current = left;
                    }
                }
            }
            inputs[start..].reverse();
        }
        if inputs.len() != query.relations.len() {
            return Err(Unsupported);
        }
        let mut plan = None;
        for (n, ((id, kind, conditions), relation)) in inputs
            .into_iter()
            .zip(std::mem::take(&mut query.relations))
            .enumerate()
        {
            if id != RelationIndex(n) {
                return Err(Unsupported);
            }
            // The SELECT modifier constrains only this block's inner edges.
            // Use the same order barrier as an explicit a STRAIGHT_JOIN b.
            let kind = if query.options.straight_join && kind == JoinKind::Inner {
                JoinKind::Straight
            } else {
                kind
            };
            let right = input(id, relation)?;
            plan = Some(match plan {
                None => right,
                Some(left) => LogicalPlan::Join {
                    left: Box::new(left),
                    right: Box::new(right),
                    kind,
                    conditions,
                },
            });
        }
        plan.ok_or(Unsupported)
    }
}

fn scan(id: RelationIndex, relation: RangeTableEntry<'_>) -> Result<LogicalPlan<'_>, Unsupported> {
    let table = match relation {
        RangeTableEntry::Generator {
            argument,
            ordinality,
            function_source: true,
            ..
        } => return Ok(LogicalPlan::FunctionScan { argument, ordinality }),
        RangeTableEntry::Table(table) => table,
        RangeTableEntry::Derived {
            query,
            snapshot: None,
            hybrid_search: false,
            lateral,
            alias,
            ..
        } => {
            return Ok(LogicalPlan::Inline {
                lateral,
                input: Box::new(logical_plan(*query)?),
                schema: Vec::new(),
                name: alias.to_vec(),
                alias: alias.into_owned(),
            });
        }
        RangeTableEntry::View { table, query }
            if table.snapshot.is_none()
                && table.sampling.is_none()
                && table.partitions.is_none()
                && table.index_hints.is_none() =>
        {
            return Ok(LogicalPlan::Inline {
                lateral: false,
                input: Box::new(logical_plan(*query)?),
                alias: table
                    .alias
                    .map_or_else(|| table.name.clone(), |name| name.into_owned()),
                schema: table.schema,
                name: table.name,
            });
        }
        _ => return Err(Unsupported),
    };
    if table.snapshot.is_some() || table.sampling.is_some() || table.partitions.is_some() {
        return Err(Unsupported);
    }
    Ok(LogicalPlan::Scan { relation: id, table })
}
