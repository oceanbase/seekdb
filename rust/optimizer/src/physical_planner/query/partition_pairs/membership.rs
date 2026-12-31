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
use physical_plan::OperatorKind;
use super::super::Input;
use super::*;
use physical_plan::{ScanAccess, SubqueryTest};
use physical_expr::PhysicalExpr;
use std::sync::Arc;

pub(in super::super) mod driver;
mod bitmap;
mod overlap;

fn filtered<T, I>(table: T, predicates: &[Arc<PhysicalExpr>]) -> Node<T, I> {
    let scan = outer_node(Inner::Table(table));
    if predicates.is_empty() {
        scan
    } else {
        Node::draft(OperatorKind::Filter {
            input: Box::new(scan),
            predicates: physical_expr::ExpressionGroup::predicates(predicates.to_vec()),
        })
    }
}

pub(in super::super) fn build<C: PlanCatalog>(
    catalog: &C,
    outer: &Node<C::Table, C::Index>,
    slots: &[u64],
    columns:&[catalog_types::Column],
    inner: &Input<C::Table, C::Index>,
    conditions: &[Predicate],
    test: &crate::SubqueryTest,
    filters: &[Predicate],
) -> Result<Option<Node<C::Table, C::Index>>, C::Error> {
    let Some(left) = shape::full_scan(outer) else {
        return Ok(None);
    };
    let Inner::Table(right) = &inner.source else {
        return Ok(None);
    };
    if let crate::SubqueryTest::Quantified { left: lhs, right: rhs @ Expr::Call { .. }, operator, any:true } = test {
        if access::key_comparison(*operator) == Some(query::Comparison::Eq) {
            return computed::semi::build(catalog, left, slots, columns, inner, conditions, [lhs, rhs], filters);
        }
    }
    if !catalog.join_methods().hash { return Ok(None); }
    let local = |p: &Predicate| product::local_filter(p) == Some(0);
    if !filters.iter().all(local) {
        return Ok(None);
    }
    if let crate::SubqueryTest::Exists { negated } = test {
        if let Some(join) = overlap::build(catalog, [left, right], slots, inner, conditions, *negated, filters)? {
            return Ok(Some(join));
        }
    }
    if matches!(test, crate::SubqueryTest::Exists { negated: true })
        && conditions.len() >= 2 && catalog.join_methods().nested_loop && catalog.index_scans_enabled()
        && conditions.iter().chain(filters).all(Predicate::is_immutable)
    {
        return bitmap::build(catalog, [left, right], slots, inner, conditions, test, filters);
    }
    let mut bindings = PhysicalExprBuilder::join(vec![slots]);
    let (keys, qual, output, rhs) = match test {
        crate::SubqueryTest::Quantified {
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
            ) = bindings.subquery(&inner.slots, &[], test)?
            else {
                return Ok(None);
            };
            (keys, comparison, JoinOutput::Semi, conditions)
        }
        crate::SubqueryTest::Exists { negated }
            if matches!(conditions, [Predicate::Compare { .. }]) =>
        {
            let (
                mut tests,
                SubqueryTest::Exists {
                    membership: Some(keys),
                    ..
                },
            ) = bindings.subquery(&inner.slots, conditions, test)?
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
        .map(|p| bindings.predicate(p))
        .collect::<Result<Vec<_>, _>>()?;
    let mut sub = PhysicalExprBuilder::join(vec![&inner.slots]);
    let inner_tests = rhs
        .iter()
        .map(|p| sub.predicate(p))
        .collect::<Result<Vec<_>, _>>()?;
    let mut children = Vec::new();
    for [(left, n), (right, m)] in pairs {
        let n = Path::filtered_rows(catalog, &left, filters, n)?.round();
        let m = Path::filtered_rows(catalog, &right, rhs, m)?.round();
        // Compare candidate pairs with the cost of hash insertions and probes.
        // Without buffering, every subsequent probe also reads the inner.
        let methods = catalog.join_methods();
        let rescans = if methods.materialize { 0. } else { (n - 1.).max(0.) * m };
        let loops = methods.nested_loop && n * m + rescans < n + m;
        children.push(Node::draft(OperatorKind::Join {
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
                reuse: if loops && methods.materialize {
                    InnerReuse::Materialize
                } else {
                    InnerReuse::Scan
                },
            },
        }));
    }
    Ok(Some(Node::draft(OperatorKind::Append { children })))
}

/// Partition a positive IN above a plain inner join. The member key
/// can come from either input, with its offset in the joined row.
pub(in super::super) fn joined(
    outer: &LogicalPlan<'_>,
    inner: &LogicalPlan<'_>,
    spec: &ProjectionSpec<'_>,
) -> Option<Path> {
    let LogicalPlan::Join {
        kind: JoinKind::Inner,
        conditions,
        ..
    } = outer
    else {
        return None;
    };
    if conditions.len() != 1 || plain_scan(inner) != Some(0) {
        return None;
    }
    Path::request(outer, spec)
}

pub(in super::super) fn extend<C: PlanCatalog>(
    catalog: &C,
    outer: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    inner: &Input<C::Table, C::Index>,
    test: &crate::SubqueryTest,
) -> Result<bool, C::Error> {
    let [left, right] = slots else {
        return Ok(false);
    };
    let Node { kind: OperatorKind::Append { children }, .. } = outer else {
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
    ) = bindings.subquery(&inner.slots, &[], test)?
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
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(input),
            method: JoinMethod::HashPairs { widths, .. },
            condition,
        }, .. } = child
        else {
            return Ok(false);
        };
        if *widths != (left.len(), right.len()) || condition.output != JoinOutput::Matches {
            return Ok(false);
        }
        let Some(table) = shape::full_scan(if first { outer.as_ref() } else { &input.root })
        else {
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
        .map(|(outer, [_, (table, _)])| Node::draft(OperatorKind::Join {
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
        }))
        .collect();
    Ok(true)
}
