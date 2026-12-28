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

//! Strategies for joins with a projected inner input. Catalog IDs survive
//! changes to the order in which the input columns are bound.
use super::Requirements;
use crate::{LogicalOperator, Statistics, access, logical_plan::logical_scan};
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate};
use sql_types::Oid;

#[derive(Clone)]
pub enum Inner {
    /// The output of the lateral input is filtered by the consumer.
    Regroup,
    Aggregate {
        columns: Vec<u64>,
        index: Oid,
        positions: Vec<usize>,
    },
    Computed {
        column: u64,
        index: Option<Oid>,
    },
}

#[derive(Clone)]
pub enum Filtered {
    Buffer,
    Lookup { output: usize, index: Oid },
}

fn candidate(node: &LogicalOperator<'_>, spec: &Requirements<'_>) -> bool {
    if !spec.order.is_empty()
        || spec.distinct
        || !spec.group_keys.is_empty()
        || spec.filter.len() < 3
        || !spec.filter.iter().all(query::Predicate::is_immutable)
        || !spec
            .projection
            .iter()
            .all(|t| matches!(&t.expression, Expr::Column(ColumnRef::Column(_))))
    {
        return false;
    }
    let mut current = node;
    for _ in 0..2 {
        let LogicalOperator::Join {
            left,
            right,
            kind: JoinKind::Inner,
            lock: None,
            conditions,
            on_probes,
            ..
        } = current
        else {
            return false;
        };
        if !conditions.is_empty()
            || !on_probes.is_empty()
            || !matches!(
                right.as_ref(),
                LogicalOperator::Inline { lateral: false, .. }
            )
        {
            return false;
        }
        current = left;
    }
    logical_scan(current).is_some()
}

fn eligible(spec: &Requirements<'_>) -> bool {
    spec.group_keys.is_empty()
        && spec.group_sets.is_empty()
        && spec.having.is_empty()
        && spec.order.is_empty()
        && !spec.distinct
        && spec.projection.iter().all(|t| match &t.expression {
            query::Expr::Column(_) => true,
            query::Expr::Aggregate(a) => {
                a.arguments.is_empty() && a.filter.is_none() && a.order.is_empty() && !a.distinct
            }
            _ => false,
        })
}

fn columns(node: &LogicalOperator<'_>) -> Option<Vec<Option<u64>>> {
    let LogicalOperator::Join {
        right,
        kind: query::JoinKind::Inner,
        lock: None,
        ..
    } = node
    else {
        return None;
    };
    let LogicalOperator::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = &**right
    else {
        return None;
    };
    let LogicalOperator::Project { columns, .. } = &**input else {
        return None;
    };
    columns
        .iter()
        .map(|c| match &c.expression {
            Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 0 => {
                Some(Some(v.catalog_id()?.0))
            }
            Expr::SignedInteger { .. } => Some(None),
            _ => None,
        })
        .collect()
}

fn field(expr: &Expr, relation: usize) -> Option<u64> {
    let Expr::Column(ColumnRef::Column(v)) = expr else {
        return None;
    };
    (v.relation.0 == relation).then_some(v.catalog_id()?.0)
}

fn equality(test: &Predicate) -> Option<(&Expr, &Expr)> {
    let Predicate::Compare {
        operator,
        left,
        right,
        ..
    } = test
    else {
        return None;
    };
    (access::key_comparison(*operator) == Some(Comparison::Eq)).then_some((left, right))
}

fn aggregate_keys(spec: &Requirements<'_>) -> Option<Vec<u64>> {
    let mut keys = Vec::new();
    let mut checked = false;
    for test in spec.filter {
        let (a, b) = equality(test)?;
        match (field(a, 0), field(b, 0)) {
            (Some(column), None) | (None, Some(column)) if !keys.contains(&column) => {
                keys.push(column)
            }
            (None, None) => {
                let (Expr::Column(ColumnRef::Column(a)), Expr::Column(ColumnRef::Column(b))) =
                    (a, b)
                else {
                    return None;
                };
                if a.relation == b.relation {
                    return None;
                }
                checked = true;
            }
            _ => return None,
        }
    }
    (checked
        && keys.len() >= 2
        && spec
            .projection
            .iter()
            .filter_map(|t| field(&t.expression, 0))
            .all(|id| keys.contains(&id)))
    .then_some(keys)
}

pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    spec: &Requirements<'_>,
    independent: bool,
) -> Result<Option<Inner>, C::Error> {
    let LogicalOperator::Join {
        left,
        right,
        conditions,
        ..
    } = node
    else {
        return Ok(None);
    };
    let methods = catalog.join_methods();
    if methods.nested_loop
        && spec.filter.len() == 1
        && spec.group_keys.is_empty()
        && matches!(&**right, LogicalOperator::Inline { lateral: true, .. })
    {
        return Ok(Some(Inner::Regroup));
    }
    if !independent {
        return Ok(None);
    }
    if methods.nested_loop && catalog.index_scans_enabled() && candidate(node, spec) {
        let LogicalOperator::Join { left, .. } = left.as_ref() else {
            return Ok(None);
        };
        let LogicalOperator::Scan { table, .. } = left.as_ref() else {
            return Ok(None);
        };
        let Some(columns) = aggregate_keys(spec) else {
            return Ok(None);
        };
        catalog.prepare_access(table, &[])?;
        let Some(path) = catalog.ordered_access(table, &columns, &columns, true)? else {
            return Ok(None);
        };
        if !path.fetch_heap && path.positions.len() == columns.len() {
            return Ok(Some(Inner::Aggregate {
                columns,
                index: path.index,
                positions: path.positions,
            }));
        }
    }
    if methods.hash || !methods.merge || !catalog.sort_enabled() || !eligible(spec) {
        return Ok(None);
    }
    let LogicalOperator::Join {
        right: inner,
        kind: JoinKind::Left,
        ..
    } = left.as_ref()
    else {
        return Ok(None);
    };
    if !matches!(
        inner.as_ref(),
        LogicalOperator::Inline { lateral: true, .. }
    ) {
        return Ok(None);
    }
    let LogicalOperator::Scan {
        table, relation, ..
    } = right.as_ref()
    else {
        return Ok(None);
    };
    let [test] = conditions.as_slice() else {
        return Ok(None);
    };
    let Some((a, b)) = equality(test) else {
        return Ok(None);
    };
    let Some(column) = field(a, relation.0).or_else(|| field(b, relation.0)) else {
        return Ok(None);
    };
    let index = if catalog.index_scans_enabled()
        && spec
            .projection
            .iter()
            .all(|t| matches!(t.expression, Expr::Aggregate(_)))
    {
        catalog.prepare_access(table, &[])?;
        catalog
            .ordered_access(table, &[column], &[column], true)?
            .filter(|p| !p.fetch_heap && p.positions == [0])
            .map(|p| p.index)
    } else {
        None
    };
    Ok(Some(Inner::Computed { column, index }))
}

pub(super) fn filtered<C: Statistics>(
    catalog: &C,
    node: &LogicalOperator<'_>,
) -> Result<Option<Filtered>, C::Error> {
    let Some(keys) = columns(node) else {
        return Ok(None);
    };
    let LogicalOperator::Join {
        right, conditions, ..
    } = node
    else {
        return Ok(None);
    };
    let LogicalOperator::Inline { input, .. } = right.as_ref() else {
        return Ok(None);
    };
    let LogicalOperator::Project { input, .. } = input.as_ref() else {
        return Ok(None);
    };
    let LogicalOperator::Filter { input, .. } = input.as_ref() else {
        return Ok(None);
    };
    let LogicalOperator::Scan { table, .. } = input.as_ref() else {
        return Ok(None);
    };
    if conditions.is_empty() {
        return Ok(Some(Filtered::Buffer));
    }
    if !catalog.index_scans_enabled() {
        return Ok(None);
    }
    let [test] = conditions.as_slice() else {
        return Ok(None);
    };
    let Some((a, b)) = equality(test) else {
        return Ok(None);
    };
    for expr in [a, b] {
        let Expr::Column(ColumnRef::Column(v)) = expr else {
            continue;
        };
        if v.relation.0 != 1 {
            continue;
        }
        let query::ColumnIdentity::Output(output) = v.identity else {
            continue;
        };
        let Some(Some(column)) = keys.get(output.0) else {
            continue;
        };
        if let Some(index) = catalog.strict_point_access(table, *column)? {
            return Ok(Some(Filtered::Lookup {
                output: output.0,
                index,
            }));
        }
    }
    Ok(None)
}
