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
use physical_expr::PhysicalExpr;
use physical_plan::{ScanAccess, SubqueryTest};
use std::sync::Arc;

mod bitmap;
pub(in super::super) mod driver;
mod overlap;

fn filtered<T, I>(table: T, predicates: &[Arc<PhysicalExpr>]) -> Node<T, I> {
    let scan = outer_node(Inner::Table(table));
    if predicates.is_empty() {
        scan
    } else {
        Node::Filter {
            input: Box::new(scan),
            predicates: physical_expr::ExpressionGroup::predicates(predicates.to_vec()),
        }
    }
}

pub(in super::super) fn build<C: PlanCatalog>(
    catalog: &C,
    path: optimizer::physical_planner::partition::membership::Membership,
    outer: &Node<C::Table, C::Index>,
    slots: &[u64],
    columns: &[catalog_types::Column],
    inner: &Input<C::Table, C::Index>,
    conditions: &[Predicate],
    test: &optimizer::SubqueryTest,
    filters: &[Predicate],
) -> Result<Option<Node<C::Table, C::Index>>, C::Error> {
    let Some(left) = shape::full_scan(outer) else {
        return Ok(None);
    };
    let Inner::Table(right) = &inner.source else {
        return Ok(None);
    };
    use optimizer::physical_planner::partition::membership::Membership;
    let leaves = match path {
        Membership::Computed { leaves, merge } => {
            let optimizer::SubqueryTest::Quantified {
                left: lhs,
                right: rhs,
                ..
            } = test
            else {
                return Err(optimizer::Unsupported.into());
            };
            return computed::semi::build(
                catalog,
                leaves,
                merge,
                left,
                slots,
                columns,
                inner,
                conditions,
                [lhs, rhs],
                filters,
            );
        }
        Membership::Overlap {
            routes,
            groups,
            anti,
        } => {
            return overlap::build(
                catalog,
                [left, right],
                slots,
                inner,
                routes,
                groups,
                anti,
                filters,
            );
        }
        Membership::Bitmap => {
            return bitmap::build(
                catalog,
                [left, right],
                slots,
                inner,
                conditions,
                test,
                filters,
            );
        }
        Membership::Columns(leaves) => leaves,
        Membership::Driver { .. } => return Err(optimizer::Unsupported.into()),
    };
    let mut bindings = PhysicalExprBuilder::join(vec![slots]);
    let (keys, qual, output, rhs) = match test {
        optimizer::SubqueryTest::Quantified {
            left: Expr::Column(ColumnRef::Column(_)),
            right: Expr::Column(ColumnRef::Column(_)) | Expr::OutputRef { .. },
            any: true,
            ..
        } => {
            let (
                _,
                SubqueryTest::Quantified {
                    membership: Some(keys),
                    comparison,
                    ..
                },
            ) = crate::lower::builder::subquery(&mut bindings, &inner.slots, &[], test)?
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
            ) = crate::lower::builder::subquery(&mut bindings, &inner.slots, conditions, test)?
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
    let mut columns = Vec::new();
    inner.append_columns(&mut columns)?;
    let outer_tests = filters
        .iter()
        .map(|p| bindings.predicate(p))
        .collect::<Result<Vec<_>, _>>()?;
    let mut sub = PhysicalExprBuilder::join(vec![&inner.slots]);
    let inner_tests = rhs
        .iter()
        .map(|p| sub.predicate(p))
        .collect::<Result<Vec<_>, _>>()?;
    let mut children = Vec::new();
    for leaf in leaves {
        let left = catalog.bind_leaf(left, leaf.position)?;
        let right = catalog.bind_leaf(right, leaf.position)?;
        let loops = leaf.buffered;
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
                predicates: physical_expr::ExpressionGroup::predicates(vec![qual.clone()]),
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

pub(in super::super) fn extend<C: PlanCatalog>(
    catalog: &C,
    outer: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    inner: &Input<C::Table, C::Index>,
    test: &optimizer::SubqueryTest,
) -> Result<bool, C::Error> {
    let [left, right] = slots else {
        return Ok(false);
    };
    let Node::Append { children } = outer else {
        return Ok(false);
    };
    let Inner::Table(member) = &inner.source else {
        return Ok(false);
    };
    let mut bindings = PhysicalExprBuilder::join(vec![left, right]);
    let (
        _,
        SubqueryTest::Quantified {
            membership: Some((probe, build)),
            comparison,
            ..
        },
    ) = crate::lower::builder::subquery(&mut bindings, &inner.slots, &[], test)?
    else {
        return Ok(false);
    };
    let first = probe.0 < left.len();
    let id = if first {
        left[probe.0]
    } else {
        right[probe.0 - left.len()]
    };
    let mut leaves = Vec::new();
    for child in children.iter() {
        let Node::Join {
            outer,
            inner: Inner::Query(input),
            method: JoinMethod::HashPairs { widths, .. },
            condition,
        } = child
        else {
            return Ok(false);
        };
        if *widths != (left.len(), right.len()) || condition.output != JoinOutput::Matches {
            return Ok(false);
        }
        let Some(table) = shape::full_scan(if first { outer.as_ref() } else { &input.root }) else {
            return Ok(false);
        };
        leaves.push(table);
    }
    let Some(parent) = catalog.complete_parent(&leaves)? else {
        return Ok(false);
    };
    let pairs = catalog.aligned_partitions(
        [&parent, member],
        [id, inner.slots[build.0]],
        i64::MIN..=i64::MAX,
    )?;
    if pairs.is_empty() || pairs.len() != children.len() {
        return Ok(false);
    }
    let mut columns = vec![];
    inner.append_columns(&mut columns)?;
    let output = RowLayout::new(columns);
    *children = std::mem::take(children)
        .into_iter()
        .zip(pairs)
        .map(|(outer, [_, (table, _)])| Node::Join {
            outer: Box::new(outer),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: filtered(table, &[]),
                output: output.clone(),
            })),
            method: JoinMethod::Hash {
                outer: vec![probe],
                inner: build,
            },
            condition: JoinCondition {
                output: JoinOutput::Semi,
                left_nulls: None,
                predicates: physical_expr::ExpressionGroup::predicates(vec![comparison.clone()]),
                lateral: false,
                parent_width: 0,
                on_probes: vec![],
                reuse: InnerReuse::Scan,
            },
        })
        .collect();
    Ok(true)
}
