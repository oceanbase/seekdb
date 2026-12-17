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

pub use logical_plan::{LogicalPlan, SubqueryTest, Unsupported};

use query::{Expr, Query, RangeTableEntry, JoinKind, RelationIndex, SetInput, Source};
use sql_types::query::SetOperator;

pub fn optimize(mut query: Query<'_>) -> Result<LogicalPlan<'_>, Unsupported> {
    // Named window columns track dependencies. Each bound window call
    // already carries the resolved partition, ordering and frame.
    if query.options.calc_found_rows
        || query.options.straight_join
        || query.lock.is_some()
        || query.output_target.is_some()
        || !query.having.is_empty()
        || query
            .grouping
            .as_ref()
            .is_some_and(|group| group.rollup)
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
    } else if !query.subqueries.is_empty() && !query.sources.roots.is_empty() {
        subquery_filter(&mut query)?
    } else if let Some(child) = query.subqueries.pop() {
        let [column] = query.projection.as_slice() else {
            return Err(Unsupported);
        };
        if !query.subqueries.is_empty()
            || !matches!(
                column.expression,
                Expr::Subquery {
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
            .any(|c| matches!(c.expression, Expr::Aggregate(_)))
    {
        LogicalPlan::Aggregate {
            input,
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
        };
    }
    if !query.order.is_empty() {
        root = LogicalPlan::Order {
            input: Box::new(root),
            keys: query.order,
        };
    }
    if let Some(limit) = query.limit {
        if limit.offset.is_some() {
            return Err(Unsupported);
        }
        let count = match limit.count.expression {
            Expr::SignedInteger { value, .. } => u64::try_from(value).map_err(|_| Unsupported)?,
            Expr::UnsignedInteger { value, .. } => value,
            _ => return Err(Unsupported),
        };
        root = LogicalPlan::Limit {
            input: Box::new(root),
            count,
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
    columns.iter().enumerate().filter_map(|(index, column)| {
        (!required[index] && !matches!(column.expression, Expr::Window(_) | Expr::Column(_)))
            .then_some(index)
    }).collect()
}

// A set predicate in WHERE only needs to know whether the outer row
// survives. Keep both blocks' column identities intact until slot assignment.
fn subquery_filter<'sql>(query: &mut Query<'sql>) -> Result<LogicalPlan<'sql>, Unsupported> {
    use query::Predicate;
    let [mut child] = std::mem::take(&mut query.subqueries).try_into().map_err(|_| Unsupported)?;
    if child.limit.is_some() || child.grouping.is_some() || !child.having.is_empty()
        || child.lock.is_some() || child.set.is_some()
        || !child.order.is_empty() || !child.subqueries.is_empty() || !child.common_tables.is_empty()
        || child.output_target.is_some() || child.options.calc_found_rows
    {
        return Err(Unsupported);
    }
    let LogicalPlan::Scan { table: inner, .. } = source(&mut child)? else {
        return Err(Unsupported);
    };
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
                    function: query::Function::CatalogCast(_) | query::Function::Cast, operands, ..
                } = input {
                    let [operand] = operands.as_mut() else { return Err(Unsupported) };
                    input = operand;
                }
                if !matches!(input, Expr::Subquery { index: 0, width: 1, .. }) {
                    return Err(Unsupported);
                }
                *input = child.projection.pop().ok_or(Unsupported)?.expression;
                SubqueryTest::Quantified { left, operator, right, any }
            }
            other => { remaining.push(other); continue; }
        };
        if test.replace(check).is_some() { return Err(Unsupported); }
    }
    query.filter = remaining;
    Ok(LogicalPlan::SubqueryFilter {
        outer: Box::new(source(query)?),
        inner,
        predicates: child.filter,
        test: Box::new(test.ok_or(Unsupported)?),
    })
}

fn singleton(query: Query<'_>) -> Result<LogicalPlan<'_>, Unsupported> {
    if !query.sources.roots.is_empty() {
        return Err(Unsupported);
    }
    optimize(query)
}

fn source<'sql>(query: &mut Query<'sql>) -> Result<LogicalPlan<'sql>, Unsupported> {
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
                RangeTableEntry::Derived {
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
                RangeTableEntry::CommonTable {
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
        Source::Join { .. } => {
            // Lower a left-deep chain in binding order. A relation's ordinal
            // determines its slot range in the joined row.
            let mut right_inputs = Vec::new();
            let mut current = node;
            while let Source::Join {left, right, kind, conditions, keys} = current {
                if !matches!(kind, JoinKind::Inner | JoinKind::Straight) || !keys.is_empty() {
                    return Err(Unsupported);
                }
                let Some(Source::Table(id)) = query.sources.get(right) else {return Err(Unsupported)};
                right_inputs.push((*id, conditions));
                let pos = query.sources.nodes.iter().position(|(id,_)| *id==left).ok_or(Unsupported)?;
                current = query.sources.nodes.swap_remove(pos).1;
            }
            if !matches!(current, Source::Table(RelationIndex(0))) || right_inputs.len()+1 != query.relations.len() {
                return Err(Unsupported);
            }
            let mut tables=std::mem::take(&mut query.relations).into_iter();
            let mut plan=scan(RelationIndex(0), tables.next().ok_or(Unsupported)?)?;
            for (n,((id,conditions),relation)) in right_inputs.into_iter().rev().zip(tables).enumerate() {
                if id!=RelationIndex(n+1) {return Err(Unsupported);}
                plan=LogicalPlan::Join { left:Box::new(plan),right:Box::new(scan(id,relation)?),conditions };
            }
            Ok(plan)
        }
    }
}

fn scan(id: RelationIndex, relation: RangeTableEntry<'_>) -> Result<LogicalPlan<'_>, Unsupported> {
    let RangeTableEntry::Table(table) = relation else {
        return Err(Unsupported);
    };
    if table.snapshot.is_some() || table.sampling.is_some() || table.partitions.is_some() {
        return Err(Unsupported);
    }
    Ok(LogicalPlan::Scan { relation: id, table })
}
