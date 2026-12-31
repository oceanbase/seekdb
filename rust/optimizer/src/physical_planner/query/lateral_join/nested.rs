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

//! Hash a chain of optional inputs under a buffered LEFT JOIN.
//! In B LEFT (C LEFT D) ON B.k = D.k the strict test cannot match a
//! null-extended D. A plain D scan may therefore use an inner hash join.
//! Keep a joined D intact when building on the smaller C scan instead.
use physical_plan::OperatorKind;
use super::*;

fn left<T, I>(condition: &JoinCondition<T, I>) -> bool {
    !condition.lateral
        && condition.left_nulls.is_none()
        && condition.parent_width == 0
        && condition.on_probes.is_empty()
        && matches!(condition.output, JoinOutput::PreserveLeft { .. })
}

fn hash<T, I>(
    method: &mut JoinMethod,
    condition: &mut JoinCondition<T, I>,
    keys: Keys,
    widths: (usize, usize),
    build_left: bool,
) {
    condition.reuse = InnerReuse::Scan;
    *method = JoinMethod::HashPairs {
        keys: vec![keys],
        widths,
        build_left,
    };
}

pub(super) fn reduce<T, I>(root: &mut Node<T, I>) -> Option<()> {
    let Node { kind: OperatorKind::Join {
        outer, condition, ..
    }, .. } = root
    else {
        return None;
    };
    if !left(condition) {
        return None;
    }
    let Node { kind: OperatorKind::Join {
        inner: Inner::Query(side),
        condition: top,
        method: JoinMethod::NestedLoop { probe: None },
        ..
    }, .. } = outer.as_mut()
    else {
        return None;
    };
    if !left(top) {
        return None;
    }
    let Node { kind: OperatorKind::Join {
        outer: b,
        inner: Inner::Query(pair),
        condition: middle,
        method: upper,
    }, .. } = &mut side.root
    else {
        return None;
    };
    if !left(middle) || !matches!(**b, Node { kind: OperatorKind::Projection { .. }, .. }) {
        return None;
    }
    let b_width = side.output.len().checked_sub(pair.output.len())?;
    let key = equality(middle, b_width)?;
    let Node { kind: OperatorKind::Join {
        outer: c,
        inner: Inner::Query(d),
        condition: lower,
        method: bottom,
    }, .. } = &mut pair.root
    else {
        return None;
    };
    if !left(lower)
        || !matches!(**c, Node { kind: OperatorKind::Scan { .. }, .. })
        || !matches!(bottom, JoinMethod::NestedLoop { probe: None })
    {
        return None;
    }
    let c_width = pair.output.len().checked_sub(d.output.len())?;
    let match_key = equality(lower, c_width)?;
    if key.1 .0 < c_width || key.1 .0 >= pair.output.len() {
        return None;
    }
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = &mut d.root
    else {
        return None;
    };
    if !matches!(items.get(match_key.1 .0), Some(Item::Forward(_))) {
        return None;
    }
    let combined = match input.as_mut() {
        Node { kind: OperatorKind::Scan { .. }, .. } => false,
        Node { kind: OperatorKind::Join {
            condition,
            method: JoinMethod::NestedLoop { probe: None },
            ..
        }, .. } if !condition.lateral && condition.predicates.is_empty() => {
            condition.reuse = InnerReuse::Materialize;
            true
        }
        Node { kind: OperatorKind::Filter { input, .. }, .. } if matches!(**input, Node { kind: OperatorKind::Join { .. }, .. }) => true,
        _ => return None,
    };
    if !combined {
        lower.output = JoinOutput::Matches;
    }
    hash(
        bottom,
        lower,
        match_key,
        (c_width, d.output.len()),
        combined,
    );
    hash(upper, middle, key, (b_width, pair.output.len()), true);
    top.reuse = InnerReuse::Materialize;
    Some(())
}

/// A lateral expression can depend on the *result* of an optional
/// projection. Hash the two equijoins without pulling either expression
/// through the join that can null it. Build on the scan opposite a
/// product so that the expanded rows need not be indexed.
pub(super) fn parameters<T, I>(root: &mut Node<T, I>, slots: &[Vec<u64>]) -> Option<()> {
    let [driver, base, optional, dependent, _] = slots else {
        return None;
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(tail),
        condition: last,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = root
    else {
        return None;
    };
    if !last.lateral
        || last.output != JoinOutput::Matches
        || !last.on_probes.is_empty()
        || last.parent_width != 0
        || last.left_nulls.is_some()
        || !qualify::unconditional(last)
    {
        return None;
    }
    let Node { kind: OperatorKind::Join {
        outer: scan,
        inner: Inner::Query(side),
        condition: top,
        method: upper,
    }, .. } = outer.as_mut()
    else {
        return None;
    };
    if !left(top)
        || !matches!(**scan, Node { kind: OperatorKind::Scan { .. }, .. })
        || !matches!(
            upper,
            JoinMethod::Hash { .. } | JoinMethod::NestedLoop { probe: None }
        )
    {
        return None;
    }
    let first = driver.len();
    let a = base.len();
    let b = optional.len();
    let d = dependent.len();
    if side.output.len() != a + b + d {
        return None;
    }
    let key = equality(top, first)?;
    let index = key.1 .0.checked_sub(a + b)?;
    let Node { kind: OperatorKind::Join {
        outer: pair,
        inner: Inner::Query(projection),
        condition: cross,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = &mut side.root
    else {
        return None;
    };
    if !cross.lateral
        || cross.output != JoinOutput::Matches
        || !cross.on_probes.is_empty()
        || !qualify::unconditional(cross)
    {
        return None;
    }
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = &projection.root
    else {
        return None;
    };
    if !matches!(input.as_ref(),Node { kind: OperatorKind::BindOuter{input}, .. } if matches!(**input,Node { kind: OperatorKind::Scan{..}, .. }))
        || !matches!(items.get(index),Some(Item::Forward(i)) if i.0>=a+b)
    {
        return None;
    }
    let Node { kind: OperatorKind::Join {
        outer: base,
        inner: Inner::Query(derived),
        condition: lower,
        method: bottom,
    }, .. } = pair.as_mut()
    else {
        return None;
    };
    if !left(lower)
        || !matches!(**base, Node { kind: OperatorKind::Scan { .. }, .. })
        || !matches!(bottom, JoinMethod::NestedLoop { probe: None })
    {
        return None;
    }
    let local = equality(lower, a)?;
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = &mut derived.root
    else {
        return None;
    };
    if !matches!(items.get(local.1 .0), Some(Item::Forward(_))) {
        return None;
    }
    let product = match input.as_mut() {
        Node { kind: OperatorKind::Scan { .. }, .. } => false,
        // Range planning may already have moved the comparison into the join.
        Node { kind: OperatorKind::Join {
            condition: c,
            method: JoinMethod::NestedLoop { probe: None },
            inner: Inner::Table(_),
            ..
        }, .. } if !c.lateral
            && c.reuse == InnerReuse::Materialize
            && c.on_probes.is_empty()
            && c.output == JoinOutput::Matches
            && c.parent_width == 0
            && c.left_nulls.is_none()
            && matches!(c.predicates.as_slice(), [test]
                if physical_plan::integer_slot_comparison(test).is_some()) =>
        {
            true
        }
        Node { kind: OperatorKind::Filter { input, predicates }, .. } => {
            let Node { kind: OperatorKind::Join {
                condition: c,
                method: JoinMethod::NestedLoop { probe: None },
                inner: Inner::Table(_),
                ..
            }, .. } = input.as_mut()
            else {
                return None;
            };
            if c.lateral
                || !c.predicates.is_empty()
                || !c.on_probes.is_empty()
                || c.output != JoinOutput::Matches
                || c.parent_width != 0
                || c.left_nulls.is_some()
                || !predicates.iter().all(|p| {
                    product::operands(p).is_some_and(|(_, x, y)| {
                        x.input_slot().is_some() && y.input_slot().is_some()
                    })
                })
            {
                return None;
            }
            c.predicates = std::mem::take(predicates);
            c.reuse = InnerReuse::Materialize;
            true
        }
        _ => return None,
    };
    if let Node { kind: OperatorKind::Filter { input: join, .. }, .. } = input.as_mut() {
        **input = std::mem::replace(join.as_mut(), Node::draft(OperatorKind::OneRow));
    }
    hash(bottom, lower, local, (a, b), product);
    hash(upper, top, key, (first, a + b + d), true);
    // The final scan is independent if only a simple comparison reads
    // the preceding inputs and its local operand is in the projection.
    lift_scan(&mut tail.root, last, first + a + b + d);
    Some(())
}

fn lift_scan<T, I>(
    root: &mut Node<T, I>,
    last: &mut JoinCondition<T, I>,
    width: usize,
) -> Option<()> {
    let Node { kind: OperatorKind::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    }, .. } = root
    else {
        return None;
    };
    let Node { kind: OperatorKind::Filter {
        input: bound,
        predicates,
    }, .. } = input.as_mut()
    else {
        return None;
    };
    let Node { kind: OperatorKind::BindOuter { input: scan }, .. } = bound.as_mut() else {
        return None;
    };
    if !matches!(**scan, Node { kind: OperatorKind::Scan { .. }, .. }) {
        return None;
    }
    let local = items
        .iter()
        .map(|item| match item {
            Item::Forward(i) => Some(InputSlot(i.0.checked_sub(width)?)),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let [test] = predicates.as_slice() else {
        return None;
    };
    let (_, x, y) = product::operands(test)?;
    if (x.input_slot()?.0 < width) == (y.input_slot()?.0 < width) {
        return None;
    }
    let test = remap(test, &|slot| {
        if slot < width {
            Some(slot)
        } else {
            Some(width + local.iter().position(|s| s.0 == slot - width)?)
        }
    })?;
    *items = local.into_iter().map(Item::Forward).collect();
    **input = std::mem::replace(scan.as_mut(), Node::draft(OperatorKind::OneRow));
    last.predicates = physical_expr::ExpressionGroup::predicates(vec![test]);
    last.lateral = false;
    last.reuse = InnerReuse::Materialize;
    Some(())
}
