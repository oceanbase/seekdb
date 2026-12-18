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

//! Reorder only independently bound, connected integer equijoins.
//! Search borrows metadata. The winning order consumes each binding once.

use crate::join::{self, Edge, Input, JoinStats};
use crate::LogicalPlan;
use crate::Optimizer;
use query::{ColumnRef, Comparison, ComparisonType, Expr, JoinKind, Predicate, RelationIndex};

/// Retain estimates even when the chosen order is the original SQL order.
#[derive(Default)]
pub(crate) struct SearchResult {
    pub layout: Option<Layout>,
    pub inputs: Vec<Input>,
}

impl JoinStats {
    fn index_keys(&self, id: u64) -> join::IndexKeys {
        let mut keys = join::IndexKeys::default();
        for &(column, unique) in &self.indexes {
            if column == id {
                keys.unique |= unique;
                keys.ordinary |= !unique;
            }
        }
        keys
    }
}

/// Both directions are needed because early filters use physical order,
/// while the final projection and column origins retain SQL identities.
pub(crate) struct Layout {
    order: Vec<usize>,
    positions: Vec<usize>,
}

impl Layout {
    pub fn restore(self, remaining: &mut [Predicate]) -> Vec<usize> {
        for p in remaining {
            remap(p, &self.order);
        }
        self.positions
    }
}

pub(crate) fn apply<E>(
    optimizer: &Optimizer,
    mut node: &mut LogicalPlan<'_>,
    filters: &mut Vec<Predicate>,
    local: &mut [Predicate],
    lookup: impl Fn(&query::RelationRef<'_>) -> Result<Option<JoinStats>, E>,
) -> Result<SearchResult, E> {
    let mut scans = Vec::new();
    let mut clauses = Vec::new();
    while let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
    } = node
    {
        if scans.len() + 1 == join::MAX {
            return Ok(SearchResult::default());
        }
        scans.push(&mut **right);
        clauses.push(conditions);
        node = left;
    }
    if scans.is_empty() {
        return Ok(SearchResult::default());
    }
    scans.push(node);
    scans.reverse();
    clauses.reverse();

    for clause in &mut clauses {
        optimizer.predicates.run(clause);
    }
    let mut stats = Vec::with_capacity(scans.len());
    for (id, scan) in scans.iter().enumerate() {
        let LogicalPlan::Scan { relation, table } = &**scan else {
            return Ok(SearchResult::default());
        };
        if relation.0 != id || table.index_hints.is_some() {
            return Ok(SearchResult::default());
        }
        // StorageCatalog consumes equal table IDs in binding order.
        if scans[..id]
            .iter()
            .any(|prior| matches!(&**prior, LogicalPlan::Scan { table: other, .. } if other.id == table.id))
        {
            return Ok(SearchResult::default());
        }
        let Some(info) = lookup(table)? else {
            return Ok(SearchResult::default());
        };
        stats.push(info);
    }
    let mut inputs: Vec<_> = stats
        .iter()
        .map(|s| Input {
            rows: s.rows,
            point: false,
        })
        .collect();
    let mut edges = Vec::new();
    for p in clauses.iter().flat_map(|c| c.iter()).chain(filters.iter()).chain(local.iter()) {
        let Predicate::Compare {
            left,
            right,
            operator,
            comparison_type: ComparisonType::Value,
        } = p
        else {
            return Ok(SearchResult::default());
        };
        let Expr::Column(ColumnRef::Column(a)) = left else {
            return Ok(SearchResult::default());
        };
        let Some(aid) = a.catalog_id() else {
            return Ok(SearchResult::default());
        };
        let i = a.relation.0;
        if i >= stats.len() || !a.column_type.sql_type.is_signed_integer() {
            return Ok(SearchResult::default());
        }
        let Some(operator) = crate::access::key_comparison(*operator) else {
            return Ok(SearchResult::default());
        };
        let a_primary = stats[i].primary == aid.0;
        match right {
            Expr::SignedInteger { .. } => {
                inputs[i].point |= a_primary && operator == Comparison::Eq && optimizer.can_drive(p);
            }
            Expr::Column(ColumnRef::Column(b))
                if operator == Comparison::Eq && a.column_type.sql_type == b.column_type.sql_type =>
            {
                let Some(bid) = b.catalog_id() else {
                    return Ok(SearchResult::default());
                };
                let j = b.relation.0;
                if j == i || j >= stats.len() {
                    return Ok(SearchResult::default());
                }
                edges.push(Edge {
                    left: i,
                    right: j,
                    left_primary: a_primary,
                    right_primary: stats[j].primary == bid.0,
                    left_index: stats[i].index_keys(aid.0),
                    right_index: stats[j].index_keys(bid.0),
                });
            }
            _ => return Ok(SearchResult::default()),
        }
    }
    // These comparisons are safe after validating the whole inner join.
    // A driving point read is useful even when SQL order already wins.
    for clause in &mut clauses {
        filters.extend(clause.extract_if(.., |p| {
            matches!(
                p,
                Predicate::Compare {
                    right: Expr::SignedInteger { .. },
                    ..
                }
            )
        }));
    }
    super::equality::infer_points(optimizer, &mut inputs, &stats, &clauses, filters, local);
    let Some(order) = (optimizer.join_search)(&inputs, &edges, optimizer.probe_cost)
        .filter(|order| valid_order(order, scans.len()))
    else {
        return Ok(SearchResult { layout: None, inputs });
    };
    let inputs = order.iter().map(|&i| inputs[i]).collect();
    let mut positions = vec![0; order.len()];
    let mut tables: Vec<_> = scans
        .iter_mut()
        .map(|scan| std::mem::replace(*scan, LogicalPlan::OneRow))
        .collect();
    for (pos, &id) in order.iter().enumerate() {
        positions[id] = pos;
        std::mem::swap(scans[pos], &mut tables[id]);
        if let LogicalPlan::Scan { relation, .. } = &mut *scans[pos] {
            *relation = RelationIndex(pos);
        }
    }
    // An inner ON comparison can run as soon as both operands exist.
    for p in filters.iter_mut().chain(local) {
        remap(p, &positions);
    }
    let start = filters.len();
    for clause in &mut clauses {
        filters.append(clause);
    }
    for mut p in filters.drain(start..) {
        let last = remap(&mut p, &positions);
        clauses[last - 1].push(p);
    }
    Ok(SearchResult {
        layout: Some(Layout { order, positions }),
        inputs,
    })
}

fn valid_order(order: &[usize], count: usize) -> bool {
    order.len() == count
        && order
            .iter()
            .enumerate()
            .all(|(i, &id)| id < count && !order[..i].contains(&id))
}

/// All operands have been checked above. A WHERE predicate may survive
/// join lowering and then needs its original logical identity again.
fn remap(predicate: &mut Predicate, mapping: &[usize]) -> usize {
    let mut last = 0;
    if let Predicate::Compare { left, right, .. } = predicate {
        for expr in [left, right] {
            if let Expr::Column(ColumnRef::Column(var)) = expr {
                var.relation.0 = mapping[var.relation.0];
                last = last.max(var.relation.0);
            }
        }
    }
    last
}

#[test]
fn a_search_must_return_each_input_once() {
    assert!(valid_order(&[2, 0, 1], 3));
    assert!(!valid_order(&[1, 0], 3));
    assert!(!valid_order(&[0, 0, 2], 3));
    assert!(!valid_order(&[0, 2, 3], 3));
}
