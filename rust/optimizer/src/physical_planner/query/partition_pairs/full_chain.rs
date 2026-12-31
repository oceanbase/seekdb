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

//! Partition a left-deep FULL join only when a coalesced key covers
//! every previous input. The next join must see keys from unmatched
//! right rows as well as keys from the first table.
use physical_plan::OperatorKind;
use super::*;
use physical_plan::{Projection, ProjectionItem as Item};
use physical_expr::{PhysicalExpr, PhysicalExprKind as Kind};
use std::sync::Arc;

pub(in super::super) fn candidate(mut node: &LogicalPlan<'_>) -> bool {
    let mut count = 0;
    while let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Full,
        conditions,
        on_probes,
        lock: None,
    } = node
    {
        if plain_scan(right).is_none() || !on_probes.is_empty() || conditions.is_empty() {
            return false;
        }
        count += 1;
        node = left;
    }
    count >= 2 && plain_scan(node) == Some(0)
}

struct Level<'a, T> {
    right: &'a T,
    width: usize,
    keys: Vec<(Arc<PhysicalExpr>, InputSlot)>,
}

// Match the entire prefix, including the nesting of COALESCE. Accepting
// only a proper subset would lose cross-leaf matches at the next level.
fn matches_prefix(e: &PhysicalExpr, slots: &[usize]) -> bool {
    match slots {
        [a] => e.input_slot() == Some(InputSlot(*a)),
        [prefix @ .., last] => {
            let Kind::FirstNonNull { inputs, .. } = e.kind() else {
                return false;
            };
            matches!(&inputs[..],[a,b] if b.input_slot()==Some(InputSlot(*last)) && matches_prefix(a,prefix))
        }
        [] => false,
    }
}

fn levels<'a, T, I>(
    mut node: &'a Node<T, I>,
    slots: &[Vec<u64>],
) -> Option<(&'a T, Vec<Level<'a, T>>, Vec<u64>)> {
    let mut width = slots.iter().map(Vec::len).sum::<usize>();
    let mut levels = Vec::new();
    for side in slots[1..].iter().rev() {
        width -= side.len();
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Table(right),
            condition: c,
            ..
        }, .. } = node
        else {
            return None;
        };
        if c.lateral
            || c.parent_width != 0
            || !c.on_probes.is_empty()
            || c.left_nulls != Some(width)
            || !matches!(c.output,JoinOutput::PreserveLeft{null_width} if null_width==side.len())
            || c.predicates.is_empty()
        {
            return None;
        }
        let mut keys = Vec::new();
        for p in &c.predicates {
            let (a, b) = match p.kind() {
                Kind::Call {
                    function,
                    arguments,
                    ..
                } if function.comparison() == Some(query::Comparison::Eq) => {
                    let [a, b] = arguments.as_ref() else {
                        return None;
                    };
                    (a, b)
                }
                Kind::NativeCompare(query::Comparison::Eq, _, a, b) => (a, b),
                _ => return None,
            };
            if !a.result_type().is_signed_integer() || a.result_type() != b.result_type() {
                return None;
            }
            let (x, y) = if a.input_slot().is_some_and(|i| i.0 >= width) {
                (b, a)
            } else {
                (a, b)
            };
            let local = y.input_slot()?.0.checked_sub(width)?;
            side.get(local)?;
            keys.push((x.clone(), InputSlot(local)));
        }
        levels.push(Level { right, width, keys });
        node = outer;
    }
    levels.reverse();
    let mut paths: Vec<Vec<usize>> = levels
        .first()?
        .keys
        .iter()
        .map(|(x, _)| {
            let i = x.input_slot()?.0;
            slots[0].get(i)?;
            Some(vec![i])
        })
        .collect::<Option<_>>()?;
    for level in &levels {
        if level.keys.len() != paths.len() {
            return None;
        }
        for (path, (expr, r)) in paths.iter_mut().zip(&level.keys) {
            if !matches_prefix(expr, path) {
                return None;
            }
            path.push(level.width + r.0);
        }
    }
    let mut ids = vec![slots[0][paths[0][0]]];
    for (l, s) in levels.iter().zip(&slots[1..]) {
        ids.push(s[l.keys[0].1 .0]);
    }
    Some((shape::full_scan(node)?, levels, ids))
}

fn join<T, I>(
    mut outer: Node<T, I>,
    right: T,
    level: &Level<'_, T>,
    columns: &[ColumnDesc],
) -> Node<T, I> {
    let w = level.width;
    let extra = if level.keys[0].0.input_slot().is_some() {
        0
    } else {
        level.keys.len()
    };
    if extra > 0 {
        let mut items = (0..w)
            .map(|i| Item::Forward(InputSlot(i)))
            .collect::<Vec<_>>();
        items.extend(level.keys.iter().map(|(expr, _)| Item::Compute {
            expr: expr.clone(),
            result_type: expr.result_type().clone(),
        }));
        outer = Node::draft(OperatorKind::Projection {
            input: Box::new(outer),
            expressions: Projection::from_items(items, 0),
        });
    }
    let keys = level
        .keys
        .iter()
        .enumerate()
        .map(|(i, (e, r))| (e.input_slot().unwrap_or(InputSlot(w + i)), *r))
        .collect();
    let n = columns.len();
    let node = Node::draft(OperatorKind::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: outer_node(Inner::Table(right)),
            output: RowLayout::new(columns.to_vec()),
        })),
        method: JoinMethod::HashPairs {
            keys,
            build_left: false,
            widths: (w + extra, n),
        },
        condition: JoinCondition {
            output: JoinOutput::PreserveLeft { null_width: n },
            left_nulls: Some(w + extra),
            predicates: Default::default(),
            on_probes: vec![],
            reuse: InnerReuse::Scan,
            lateral: false,
            parent_width: 0,
        },
    });
    if extra == 0 {
        return node;
    }
    // Drop the private hash keys before evaluating the next level.
    let items = (0..w)
        .chain(w + extra..w + extra + n)
        .map(|i| Item::Forward(InputSlot(i)))
        .collect();
    Node::draft(OperatorKind::Projection {
        input: Box::new(node),
        expressions: Projection::from_items(items, 0),
    })
}

pub(in super::super) fn apply<C: PlanCatalog>(
    catalog: &C,
    mut root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    columns: &[ColumnDesc],
) -> Result<(), C::Error> {
    if slots.len() < 3 || columns.len() != slots.iter().map(Vec::len).sum::<usize>() {
        return Ok(());
    }
    while let Node { kind: OperatorKind::Aggregate { input, .. }, .. }
    | Node { kind: OperatorKind::Projection { input, .. }, .. }
    | Node { kind: OperatorKind::Sort { input, .. }, .. } = root
    {
        root = input;
    }
    let (input, tests) = match &*root {
        Node { kind: OperatorKind::Filter { input, predicates }, .. } => (input.as_ref(), predicates.as_slice()),
        n => (n, &[][..]),
    };
    let Some((first, levels, ids)) = levels(input, slots) else {
        return Ok(());
    };
    let mut branches = Vec::new();
    for (i, l) in levels.iter().enumerate() {
        let pairs = catalog.aligned_partitions(
            [first, l.right],
            [ids[0], ids[i + 1]],
            i64::MIN..=i64::MAX,
        )?;
        if pairs.is_empty() || i > 0 && branches.len() != pairs.len() {
            return Ok(());
        }
        let fields = &columns[l.width..l.width + slots[i + 1].len()];
        if i == 0 {
            branches = pairs
                .into_iter()
                .map(|[(a, _), (b, _)]| join(outer_node(Inner::Table(a)), b, l, fields))
                .collect();
        } else {
            branches = branches
                .into_iter()
                .zip(pairs)
                .map(|(a, [_, (b, _)])| join(a, b, l, fields))
                .collect();
        }
    }
    if !tests.is_empty() {
        branches = branches
            .into_iter()
            .map(|n| Node::draft(OperatorKind::Filter {
                input: Box::new(n),
                predicates: physical_expr::ExpressionGroup::predicates(tests.to_vec()),
            }))
            .collect();
    }
    *root = Node::draft(OperatorKind::Append { children: branches });
    Ok(())
}
