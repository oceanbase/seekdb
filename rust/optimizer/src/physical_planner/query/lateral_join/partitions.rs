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

//! Correlated scans on matching partition keys. Keep the rate, seed
//! and scan restrictions bound to the current driver row.
use super::super::{outer_node, PlanCatalog};
use super::*;
use physical_plan::{PrimaryKeySelection, PrimaryScan, ScanAccess};

mod levels;
pub(in super::super) use levels::Groups;

fn table<T, I>(node: &Node<T, I>) -> Option<&T> {
    let Node::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    } = node
    else {
        return None;
    };
    Some(table)
}

pub(in super::super) fn apply<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
) -> Result<(), C::Error> {
    let [driver, _] = slots else { return Ok(()) };
    if levels::probes(catalog,root,driver)? { return Ok(()) }
    let Node::Join {
        outer,
        inner: Inner::Query(q),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
    } = &*root
    else {
        return Ok(());
    };
    if !condition.lateral
        || condition.output != JoinOutput::Matches
        || condition.reuse != InnerReuse::Scan
    {
        return Ok(());
    }
    let width = driver.len();
    let Some((probe, key)) = equality(condition, width) else {
        return Ok(());
    };
    let Node::Projection { input, expressions } = &q.root else {
        return Ok(());
    };
    let Projection::Expressions {
        items,
        memo_slots: 0,
        ..
    } = expressions
    else {
        return Ok(());
    };
    if !items
        .iter()
        .all(|i| matches!(i,Item::Forward(s) if s.0>=width))
    {
        return Ok(());
    }
    let Some(Item::Forward(slot)) = items.get(key.0) else {
        return Ok(());
    };
    let Node::BindOuter { input } = &**input else {
        return Ok(());
    };
    let Node::Sample {
        input,
        block,
        percent,
        seed: Some(seed),
    } = &**input
    else {
        return Ok(());
    };
    let (Some(left), Some(right)) = (table(outer), table(input)) else {
        return Ok(());
    };
    let Some(id) = catalog.stored_column(right, slot.0 - width)? else {
        return Ok(());
    };
    let pairs =
        catalog.aligned_partitions([left, right], [driver[probe.0], id], i64::MIN..=i64::MAX)?;
    if pairs.is_empty() {
        return Ok(());
    }
    let Some(test) = remap(&condition.predicates[0], &|s| {
        if s < width {
            Some(s)
        } else {
            let Item::Forward(field) = items.get(s - width)? else {
                return None;
            };
            Some(field.0)
        }
    }) else {
        return Ok(());
    };
    let children = pairs
        .into_iter()
        .map(|[(l, _), (r, _)]| {
            let sample = Node::Sample {
                input: Box::new(outer_node(Inner::Table(r))),
                block: *block,
                percent: percent.clone(),
                seed: Some(seed.clone()),
            };
            let filtered = Node::Filter {
                input: Box::new(Node::BindOuter {
                    input: Box::new(sample),
                }),
                predicates: physical_expr::ExpressionGroup::predicates(vec![test.clone()]),
            };
            let root = Node::Projection {
                input: Box::new(filtered),
                expressions: expressions.clone(),
            };
            Node::Join {
                outer: Box::new(outer_node(Inner::Table(l))),
                inner: Inner::Query(Box::new(PhysicalPlan {
                    root,
                    output: q.output.clone(),
                })),
                method: JoinMethod::NestedLoop { probe: None },
                condition: JoinCondition {
                    reuse: InnerReuse::Scan,
                    on_probes: vec![],
                    lateral: true,
                    parent_width: 0,
                    predicates: Default::default(),
                    output: JoinOutput::Matches,
                    left_nulls: None,
                },
            }
        })
        .collect();
    *root = Node::Append { children };
    Ok(())
}

fn sides(test: &PhysicalExpr, width: usize) -> Option<Keys> {
    let (query::Comparison::Eq, l, r) = product::operands(test)? else {
        return None;
    };
    if !l.result_type().is_signed_integer() || !r.result_type().is_signed_integer() {
        return None;
    }
    let (l, r) = (l.input_slot()?, r.input_slot()?);
    let (outer, inner) = if l.0 < width { (l, r) } else { (r, l) };
    (outer.0 < width && inner.0 >= width).then_some((outer, inner))
}

/// Count-only projections do not consume the right tuple. A strict
/// equality above the nullable projection rejects every unmatched row.
pub(in super::super) fn count<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
) -> Result<(), C::Error> {
    use physical_plan::IndexSearch;
    let [driver, _] = slots else { return Ok(()) };
    let Node::Aggregate { input, .. } = root else {
        return Ok(());
    };
    let Node::Projection {
        input: rows,
        expressions: Projection::Prefix(0),
    } = input.as_mut()
    else {
        return Ok(());
    };
    if levels::probes(catalog,rows,driver)? { return Ok(()) }
    let Node::Filter { input, predicates } = rows.as_ref() else {
        return Ok(());
    };
    let [test] = predicates.as_slice() else {
        return Ok(());
    };
    let Node::Join {
        outer,
        inner: Inner::Query(q),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    } = input.as_ref()
    else {
        return Ok(());
    };
    if !condition.lateral
        || !condition.on_probes.is_empty()
        || condition.parent_width != 0
        || condition.left_nulls.is_some()
        || !matches!(
            condition.output,
            JoinOutput::PreserveLeft { .. } | JoinOutput::Matches
        )
    {
        return Ok(());
    }
    // A memoized lateral projection keeps ON at the join and applies a
    // copy of the strict WHERE equality to its output before caching.
    // Keep this plan intact until the entire partition path is proven.
    let (projection, copied) = match &q.root {
        Node::Filter { input, predicates } if matches!(condition.reuse, InnerReuse::Memoize { .. }) => {
            let [copy] = predicates.as_slice() else { return Ok(()) };
            (input.as_ref(), Some(copy))
        }
        other if qualify::unconditional(condition) => (other, None),
        _ => return Ok(()),
    };
    let Node::Projection { input, expressions } = projection else {
        return Ok(());
    };
    let Projection::Expressions {
        items,
        memo_slots: 0,
        ..
    } = expressions
    else {
        return Ok(());
    };
    if !items.iter().all(|i| matches!(i, Item::Forward(_))) {
        return Ok(());
    }
    let width = driver.len();
    let forward = |slot: usize| {
        let Item::Forward(i) = items.get(slot)? else { return None };
        Some(i.0)
    };
    let Some(filter) = remap(test, &|slot| forward(slot.checked_sub(width)?)) else {
        return Ok(());
    };
    let Some(keys @ (_, check)) = sides(&filter, width) else {
        return Ok(());
    };
    let (input, probe, key) = if let Some(copy) = copied {
        // The cached filter uses projection-local slots. The WHERE above
        // the join uses joined slots. Both must test exactly the same pair.
        if remap(copy, &forward).and_then(|p| sides(&p, width)) != Some(keys) {
            return Ok(());
        }
        let [on] = condition.predicates.as_slice() else { return Ok(()) };
        let Some((probe, field)) = sides(on, width) else { return Ok(()) };
        let Some(Item::Forward(key)) = items.get(field.0 - width) else { return Ok(()) };
        if key.0 < width {
            return Ok(());
        }
        (input.as_ref(), probe, *key)
    } else {
        let Node::Filter { input, predicates } = input.as_ref() else { return Ok(()) };
        let [on] = predicates.as_slice() else { return Ok(()) };
        let Some((probe, key)) = sides(on, width) else { return Ok(()) };
        (input.as_ref(), probe, key)
    };
    let Node::BindOuter { input } = input else {
        return Ok(());
    };
    let (Some(left), Some(right)) = (table(outer), table(input)) else {
        return Ok(());
    };
    let Some(id) = catalog.stored_column(right, key.0 - width)? else {
        return Ok(());
    };
    let pairs =
        catalog.aligned_partitions([left, right], [driver[probe.0], id], i64::MIN..=i64::MAX)?;
    if pairs.is_empty() {
        return Ok(());
    }
    let mut children = Vec::new();
    for [(l, _), (r, _)] in pairs {
        let Some(index) = catalog.leaf_key(&r, id)?.1 else {
            return Ok(());
        };
        let lookup = Node::Scan {
            table: r,
            access: ScanAccess::Secondary {
                index,
                key: IndexSearch::Outer {
                    slot: probe,
                    position: 0,
                    covered: key == check && catalog.covering_scans_enabled(),
                },
            },
        };
        let filtered = Node::Filter {
            input: Box::new(Node::BindOuter {
                input: Box::new(lookup),
            }),
            predicates: physical_expr::ExpressionGroup::predicates(vec![filter.clone()]),
        };
        let root = Node::Projection {
            input: Box::new(filtered),
            expressions: expressions.clone(),
        };
        children.push(Node::Join {
            outer: Box::new(outer_node(Inner::Table(l))),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root,
                output: q.output.clone(),
            })),
            method: JoinMethod::NestedLoop { probe: None },
            condition: JoinCondition {
                reuse: InnerReuse::Scan,
                on_probes: vec![],
                lateral: true,
                parent_width: 0,
                predicates: Default::default(),
                output: JoinOutput::Matches,
                left_nulls: None,
            },
        });
    }
    **rows = Node::Append { children };
    Ok(())
}

/// The projected key can parameterize both local scans if it is also
/// their join key. Keep the lateral target list inside the left join so
/// an unmatched driver row never evaluates the computed expressions.
pub(in super::super) fn chain<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    driver: &[u64],
    widths: (usize, usize),
) -> Result<(), C::Error> {
    use physical_plan::{IndexNestedLoopJoin, IndexProbe, IndexSearch};
    let Node::Join {
        outer,
        inner: Inner::Query(q),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
    } = &*root
    else {
        return Ok(());
    };
    if !condition.lateral
        || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        || condition.reuse != InnerReuse::Scan
    {
        return Ok(());
    }
    let width = driver.len();
    let Some((probe, output)) = equality(condition, width) else {
        return Ok(());
    };
    let (scan, filters) = match outer.as_ref() {
        Node::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        n => (n, &[][..]),
    };
    let Some(base) = table(scan) else {
        return Ok(());
    };
    let Node::Projection { input, expressions } = &q.root else {
        return Ok(());
    };
    let Projection::Expressions {
        items,
        memo_slots: 0,
        ..
    } = expressions
    else {
        return Ok(());
    };
    let Node::BindOuter { input } = input.as_ref() else {
        return Ok(());
    };
    let Node::Join {
        outer,
        inner: Inner::Table(right),
        condition: local,
        method,
    } = input.as_ref()
    else {
        return Ok(());
    };
    if local.lateral || local.output != JoinOutput::Matches {
        return Ok(());
    }
    let Some(left) = table(outer) else {
        return Ok(());
    };
    if local.left_nulls.is_some() || !local.on_probes.is_empty() || local.predicates.len() != 1 {
        return Ok(());
    }
    // The local hash slots exclude the enclosing row. The ON predicate
    // retains that row in its input when rechecked by the index join.
    let (a, b) = match method {
        JoinMethod::Hash { outer, inner } if outer.len() == 1 => (outer[0], *inner),
        JoinMethod::HashPairs { keys, .. } if keys.len() == 1 => keys[0],
        _ => return Ok(()),
    };
    if !matches!(items.get(output.0),Some(Item::Forward(i)) if i.0==width+a.0) {
        return Ok(());
    }
    let (Some(x), Some(y)) = (
        catalog.stored_column(left, a.0)?,
        catalog.stored_column(right, b.0)?,
    ) else {
        return Ok(());
    };
    let pairs =
        catalog.aligned_partitions([base, left], [driver[probe.0], x], i64::MIN..=i64::MAX)?;
    if pairs.is_empty() {
        return Ok(());
    }
    let others = catalog.aligned_partitions([left, right], [x, y], i64::MIN..=i64::MAX)?;
    if others.len() != pairs.len() {
        return Ok(());
    }
    let mut covered = catalog.covering_scans_enabled();
    let mut check = |slot: InputSlot| {
        if (width..width + widths.0).contains(&slot.0) && slot.0 != width + a.0 {
            covered = false
        }
    };
    for item in items {
        match item {
            Item::Forward(i) => check(*i),
            Item::Compute { expr, .. } => expr.visit_inputs(&mut check),
            Item::Constant(_) => {}
        }
    }
    let mut children = vec![];
    for ([(d, _), (l, _)], [_, (r, _)]) in pairs.into_iter().zip(others) {
        let (Some(li), Some(ri)) = (catalog.leaf_key(&l, x)?.1, catalog.leaf_key(&r, y)?.1) else {
            return Ok(());
        };
        let mut outer = outer_node(Inner::Table(d));
        if !filters.is_empty() {
            outer = Node::Filter {
                input: Box::new(outer),
                predicates: physical_expr::ExpressionGroup::predicates(filters.to_vec()),
            }
        }
        let seek = Node::Scan {
            table: l,
            access: ScanAccess::Secondary {
                index: li,
                key: IndexSearch::Outer {
                    slot: probe,
                    position: 0,
                    covered,
                },
            },
        };
        let pair = Node::IndexNestedLoopJoin(IndexNestedLoopJoin {
            outer: Box::new(seek),
            inner: IndexProbe {
                table: r,
                index: ri,
            },
            outer_slot: a,
            suffix: None,
            condition: JoinCondition {
                reuse: InnerReuse::Scan,
                on_probes: vec![],
                lateral: false,
                parent_width: local.parent_width,
                predicates: local.predicates.clone(),
                output: JoinOutput::Matches,
                left_nulls: None,
            },
        });
        let root = Node::Projection {
            input: Box::new(Node::BindOuter {
                input: Box::new(pair),
            }),
            expressions: expressions.clone(),
        };
        children.push(Node::Join {
            outer: Box::new(outer),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root,
                output: q.output.clone(),
            })),
            condition: JoinCondition {
                reuse: InnerReuse::Scan,
                on_probes: vec![],
                lateral: true,
                parent_width: 0,
                predicates: condition.predicates.clone(),
                output: condition.output,
                left_nulls: None,
            },
            method: JoinMethod::NestedLoop { probe: None },
        });
    }
    *root = Node::Append { children };
    Ok(())
}
