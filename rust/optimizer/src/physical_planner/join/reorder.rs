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

use super::{search::MAX, Edge, IndexKeys, Input, JoinStats};
use crate::{LogicalPlan, Optimizer};
use query::{ColumnRef, Comparison, ComparisonType, Expr, JoinKind, Predicate, RelationIndex};

/// Retain estimates even when the chosen order is the original SQL order.
#[derive(Default)]
pub(super) struct SearchResult {
    pub layout: Option<Layout>,
    pub inputs: Vec<Input>,
}

impl JoinStats {
    fn index_keys(&self, id: u64) -> IndexKeys {
        let mut keys = IndexKeys::default();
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
pub(super) struct Layout {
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

pub(super) fn apply<E>(
    optimizer: &Optimizer,
    node: &mut LogicalPlan<'_>,
    filters: &mut Vec<Predicate>,
    local: &mut [Predicate],
    lookup: impl Fn(&query::RelationRef<'_>) -> Result<Option<JoinStats>, E>,
) -> Result<SearchResult, E> {
    let Some(mut join) = InnerJoin::collect(node) else {
        return Ok(SearchResult::default());
    };
    for clause in &mut join.clauses {
        optimizer.predicates.run(clause);
    }
    let Some(stats) = join.stats(lookup)? else {
        return Ok(SearchResult::default());
    };
    let predicates = join
        .clauses
        .iter()
        .flat_map(|c| c.iter())
        .chain(filters.iter())
        .chain(local.iter());
    let Some((mut inputs, edges)) = build_graph(optimizer, &stats, predicates) else {
        return Ok(SearchResult::default());
    };

    // Only validated inner joins may move ON filters and infer new points.
    join.extract_constants(filters);
    super::equality::infer_points(
        optimizer,
        &mut inputs,
        &stats,
        &join.clauses,
        filters,
        local,
    );
    let Some(order) = (optimizer.join_search)(&inputs, &edges, optimizer.probe_cost)
        .filter(|order| valid_order(order, inputs.len()))
    else {
        return Ok(SearchResult {
            layout: None,
            inputs,
        });
    };
    let inputs = order.iter().map(|&i| inputs[i]).collect();
    let layout = join.reorder(order, filters, local);
    Ok(SearchResult {
        layout: Some(layout),
        inputs,
    })
}

/// Borrow the left-deep spine. No scan moves until the search returns a permutation.
struct InnerJoin<'a, 'sql> {
    scans: Vec<&'a mut LogicalPlan<'sql>>,
    clauses: Vec<&'a mut Vec<Predicate>>,
}

impl<'a, 'sql> InnerJoin<'a, 'sql> {
    fn collect(mut node: &'a mut LogicalPlan<'sql>) -> Option<Self> {
        let mut scans = Vec::new();
        let mut clauses = Vec::new();
        while let LogicalPlan::Join {
            left,
            right,
            kind: JoinKind::Inner,
            conditions,
        } = node
        {
            if scans.len() + 1 == MAX {
                return None;
            }
            scans.push(&mut **right);
            clauses.push(conditions);
            node = left;
        }
        if scans.is_empty() {
            return None;
        }
        scans.push(node);
        scans.reverse();
        clauses.reverse();

        Some(Self { scans, clauses })
    }

    fn stats<E>(
        &self,
        lookup: impl Fn(&query::RelationRef<'_>) -> Result<Option<JoinStats>, E>,
    ) -> Result<Option<Vec<JoinStats>>, E> {
        let mut stats = Vec::with_capacity(self.scans.len());
        for (id, scan) in self.scans.iter().enumerate() {
            let LogicalPlan::Scan { relation, table } = &**scan else {
                return Ok(None);
            };
            if relation.0 != id || table.index_hints.is_some() {
                return Ok(None);
            }
            // StorageCatalog consumes equal table IDs in binding order.
            if self.scans[..id].iter().any(|prior| {
                matches!(&**prior, LogicalPlan::Scan { table: other, .. } if other.id == table.id)
            }) {
                return Ok(None);
            }
            let Some(info) = lookup(table)? else {
                return Ok(None);
            };
            stats.push(info);
        }
        Ok(Some(stats))
    }

    fn extract_constants(&mut self, filters: &mut Vec<Predicate>) {
        for clause in &mut self.clauses {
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
    }

    fn reorder(
        self,
        order: Vec<usize>,
        filters: &mut Vec<Predicate>,
        local: &mut [Predicate],
    ) -> Layout {
        let Self {
            mut scans,
            mut clauses,
        } = self;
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
        Layout { order, positions }
    }
}

/// Reject the entire search if any predicate cannot be mapped to this graph.
fn build_graph<'a>(
    optimizer: &Optimizer,
    stats: &[JoinStats],
    predicates: impl Iterator<Item = &'a Predicate>,
) -> Option<(Vec<Input>, Vec<Edge>)> {
    let mut inputs: Vec<_> = stats
        .iter()
        .map(|s| Input {
            rows: s.rows,
            point: false,
        })
        .collect();
    let mut edges = Vec::new();
    for p in predicates {
        let Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(a)),
            right,
            operator,
            comparison_type: ComparisonType::Value,
        } = p
        else {
            return None;
        };
        if !a.column_type.sql_type.is_signed_integer() {
            return None;
        }
        let i = a.relation.0;
        let left = stats.get(i)?;
        let aid = a.catalog_id()?.0;
        let operator = crate::access::key_comparison(*operator)?;
        let a_primary = left.primary == aid;
        match right {
            Expr::SignedInteger { .. } => {
                inputs[i].point |=
                    a_primary && operator == Comparison::Eq && optimizer.can_drive(p);
            }
            Expr::Column(ColumnRef::Column(b))
                if operator == Comparison::Eq
                    && a.column_type.sql_type == b.column_type.sql_type =>
            {
                let j = b.relation.0;
                if j == i {
                    return None;
                }
                let right = stats.get(j)?;
                let bid = b.catalog_id()?.0;
                edges.push(Edge {
                    left: i,
                    right: j,
                    left_primary: a_primary,
                    right_primary: right.primary == bid,
                    left_index: left.index_keys(aid),
                    right_index: right.index_keys(bid),
                });
            }
            _ => return None,
        }
    }
    Some((inputs, edges))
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
