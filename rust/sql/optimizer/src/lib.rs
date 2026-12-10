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

use bound_statement::{BoundExpr, BoundQuery, BoundRelation, JoinKind, LimitValue, RelationId, SetInput, Source};
use logical_plan::{LogicalPlan, Unsupported};
use sql_types::query::SetOperator;

pub fn optimize(mut query: BoundQuery<'_>) -> Result<LogicalPlan<'_>, Unsupported> {
    if query.options.calc_found_rows
        || query.options.straight_join
        || query.lock.is_some()
        || query.output_target.is_some()
        || !query.having.is_empty()
        || !query.named_window_columns.is_empty()
        || query
            .grouping
            .as_ref()
            .is_some_and(|group| group.rollup || query.approximate.is_some())
    {
        return Err(Unsupported);
    }
    let mut distinct = query.options.distinct;
    let mut root = if let Some(set) = query.set.take() {
        let SetInput::Values { rows, .. } = set.input else {
            return Err(Unsupported);
        };
        distinct = match set.operator {
            SetOperator::Union => true,
            SetOperator::UnionAll => false,
            _ => return Err(Unsupported),
        };
        LogicalPlan::Values { cells: rows }
    } else if let Some(child) = query.subqueries.pop() {
        let [column] = query.projection.as_slice() else {
            return Err(Unsupported);
        };
        if !query.subqueries.is_empty()
            || !matches!(
                column.expression,
                BoundExpr::Subquery {
                    index: 0,
                    width: 1,
                    set: false,
                    ..
                }
            )
            || query.sources.single_root().is_some()
            || !query.filter.is_empty()
            || !query.order.is_empty()
            || query.grouping.is_some()
            || distinct
            || query.approximate.is_some()
        {
            return Err(Unsupported);
        }
        LogicalPlan::ScalarSubquery {
            input: Box::new(singleton(child)?),
        }
    } else {
        source(&mut query)?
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
    let mut root = if query.grouping.is_some()
        || columns
            .iter()
            .any(|c| matches!(c.expression, BoundExpr::Aggregate(_)))
    {
        LogicalPlan::Aggregate {
            input,
            keys: query.grouping.map(|g| g.keys).unwrap_or_default(),
            columns,
        }
    } else if columns
        .iter()
        .any(|c| matches!(c.expression, BoundExpr::Window(_)))
    {
        LogicalPlan::Window { input, columns }
    } else {
        LogicalPlan::Project { input, columns }
    };
    if distinct {
        root = LogicalPlan::Distinct {
            input: Box::new(root),
        };
    }
    if !query.order.is_empty() || query.ann.is_some() {
        root = LogicalPlan::Order {
            input: Box::new(root),
            keys: query.order,
            approximate: query.ann,
        };
    }
    if let Some(limit) = query.limit {
        root = LogicalPlan::Limit {
            input: Box::new(root),
            count: limit_literal(limit.count)?,
            offset: limit.offset.map(limit_literal).transpose()?.unwrap_or_default(),
        };
    }
    Ok(root)
}

fn limit_literal(limit: LimitValue) -> Result<u64, Unsupported> {
    match limit.expression {
        BoundExpr::SignedInteger { value, .. } => u64::try_from(value).map_err(|_| Unsupported),
        BoundExpr::UnsignedInteger { value, .. } => Ok(value),
        _ => Err(Unsupported),
    }
}

fn singleton(query: BoundQuery<'_>) -> Result<LogicalPlan<'_>, Unsupported> {
    if !query.sources.roots.is_empty() || query.ann.is_some() {
        return Err(Unsupported);
    }
    optimize(query)
}

fn source<'sql>(query: &mut BoundQuery<'sql>) -> Result<LogicalPlan<'sql>, Unsupported> {
    let Some(root) = query.sources.root_id() else {
        return if query.sources.roots.is_empty() && query.relations.is_empty() {
            Ok(LogicalPlan::OneRow)
        } else {
            Err(Unsupported)
        };
    };
    let pos = query
        .sources
        .nodes
        .iter()
        .position(|(id, _)| *id == root)
        .ok_or(Unsupported)?;
    let node = query.sources.nodes.swap_remove(pos).1;
    match node {
        Source::Table(id) => {
            let [relation] = std::mem::take(&mut query.relations)
                .try_into()
                .map_err(|_| Unsupported)?;
            match relation {
                BoundRelation::Derived {
                    query,
                    snapshot: None,
                    hybrid_search: false,
                    lateral: false,
                    alias,
                    ..
                } => Ok(LogicalPlan::Inline {
                    input: Box::new(singleton(*query)?),
                    name: alias.to_vec(),
                    alias: alias.into_owned(),
                }),
                BoundRelation::CommonTable {
                    reference,
                    name,
                    alias,
                    ..
                } if reference.levels == 0 && reference.index < query.common_tables.len() => {
                    let child = query.common_tables.swap_remove(reference.index).query;
                    Ok(LogicalPlan::Inline {
                        input: Box::new(singleton(child)?),
                        name: name.to_vec(),
                        alias: alias.unwrap_or(name).to_vec(),
                    })
                }
                relation => scan(id, relation),
            }
        }
        Source::Join {
            left,
            right,
            kind,
            conditions,
            keys,
        } => {
            if !matches!(kind, JoinKind::Inner | JoinKind::Straight) || !keys.is_empty() {
                return Err(Unsupported);
            }
            let (Some(Source::Table(l)), Some(Source::Table(r))) =
                (query.sources.get(left), query.sources.get(right))
            else {
                return Err(Unsupported);
            };
            if *l != RelationId(0) || *r != RelationId(1) {
                return Err(Unsupported);
            }
            let [outer, inner] = std::mem::take(&mut query.relations)
                .try_into()
                .map_err(|_| Unsupported)?;
            Ok(LogicalPlan::Join {
                left: Box::new(scan(*l, outer)?),
                right: Box::new(scan(*r, inner)?),
                kind,
                conditions,
            })
        }
    }
}

fn scan(id: RelationId, relation: BoundRelation<'_>) -> Result<LogicalPlan<'_>, Unsupported> {
    let BoundRelation::Table(table) = relation else {
        return Err(Unsupported);
    };
    if table.snapshot.is_some() || table.sampling.is_some() || table.partitions.is_some() {
        return Err(Unsupported);
    }
    Ok(LogicalPlan::Scan { relation: id, table })
}
