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

//! A strict membership test in WHERE needs at most one match. Only
//! EXISTS may invert that test: NOT IN must retain its NULL handling.
use super::super::Input;
use super::*;
use executor::plan::{PrimaryKeySelection, PrimaryScan, ScanAccess, SubqueryTest};
use scalar::PhysicalExpr;
use std::sync::Arc;

fn filtered<T, I>(table: T, predicates: &[Arc<PhysicalExpr>]) -> Node<T, I> {
    let scan = outer_node(Inner::Table(table));
    if predicates.is_empty() {
        scan
    } else {
        Node::Filter {
            input: Box::new(scan),
            predicates: predicates.to_vec(),
        }
    }
}

pub(in super::super) fn build<C: PlanCatalog>(
    catalog: &C,
    outer: &Node<C::Table, C::Index>,
    slots: &[u64],
    inner: &Input<C::Table, C::Index>,
    conditions: &[Predicate],
    test: &optimizer::SubqueryTest,
    filters: &[Predicate],
) -> Result<Option<Node<C::Table, C::Index>>, C::Error> {
    let Node::Scan {
        table: left,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    } = outer
    else {
        return Ok(None);
    };
    let Inner::Table(right) = &inner.source else {
        return Ok(None);
    };
    let local = |p: &Predicate| product::local_filter(p) == Some(0);
    if !filters.iter().all(local) {
        return Ok(None);
    }
    let mut lower = Lowering::join(vec![slots]);
    let (keys, qual, output, rhs) = match test {
        optimizer::SubqueryTest::Quantified {
            left: Expr::Column(ColumnRef::Column(_)),
            right: Expr::Column(ColumnRef::Column(_)) | Expr::OutputRef { .. },
            any: true,
            ..
        } if conditions.iter().all(local) => {
            let (
                _,
                SubqueryTest::Quantified {
                    membership: Some(keys),
                    comparison,
                    ..
                },
            ) = lower.subquery(&inner.slots, &[], test)?
            else {
                return Ok(None);
            };
            (keys, comparison, JoinOutput::Semi, conditions)
        }
        optimizer::SubqueryTest::Exists { negated }
            if matches!(conditions, [Predicate::Compare { .. }]) =>
        {
            let (
                mut tests,
                SubqueryTest::Exists {
                    membership: Some(keys),
                    ..
                },
            ) = lower.subquery(&inner.slots, conditions, test)?
            else {
                return Ok(None);
            };
            (
                keys,
                tests.remove(0),
                if *negated {
                    JoinOutput::Anti
                } else {
                    JoinOutput::Semi
                },
                &[][..],
            )
        }
        _ => return Ok(None),
    };
    let (l, r) = keys;
    let pairs = catalog.aligned_partitions(
        [left, right],
        [slots[l.0], inner.slots[r.0]],
        i64::MIN..=i64::MAX,
    )?;
    if pairs.is_empty() {
        return Ok(None);
    }
    let mut columns = Vec::new();
    inner.append_columns(&mut columns)?;
    let outer_tests = filters
        .iter()
        .map(|p| lower.predicate(p))
        .collect::<Result<Vec<_>, _>>()?;
    let mut sub = Lowering::join(vec![&inner.slots]);
    let inner_tests = rhs
        .iter()
        .map(|p| sub.predicate(p))
        .collect::<Result<Vec<_>, _>>()?;
    let mut children = Vec::new();
    for [(left, n), (right, m)] in pairs {
        let n = Path::filtered_rows(catalog, &left, filters, n)?.round();
        let m = Path::filtered_rows(catalog, &right, rhs, m)?.round();
        // Prefer a buffered scan if there are fewer candidate comparisons
        // than key insertions and probes for a hash table.
        let loops = catalog.join_methods().nested_loop && n * m < n + m;
        children.push(Node::Join {
            outer: Box::new(filtered(left, &outer_tests)),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: filtered(right, &inner_tests),
                output: RowLayout::new(columns.clone()),
            })),
            method: if loops {
                JoinMethod::NestedLoop { probe: None }
            } else {
                JoinMethod::Hash {
                    outer: vec![l],
                    inner: r,
                }
            },
            condition: JoinCondition {
                output,
                left_nulls: None,
                predicates: vec![qual.clone()],
                lateral: false,
                parent_width: 0,
                on_probes: vec![],
                reuse: if loops {
                    InnerReuse::Materialize
                } else {
                    InnerReuse::Scan
                },
            },
        });
    }
    Ok(Some(Node::Append { children }))
}
