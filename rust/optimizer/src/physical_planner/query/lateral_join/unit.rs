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

//! A rejected constant input still has a row type. Its NULL fields can
//! escape through a whole-row reference even though it yields no tuples.
use physical_plan::OperatorKind;
use super::*;
use sql_types::ColumnDesc;

fn pure(e: &PhysicalExpr) -> bool {
    match e.kind() {
        Kind::Input(_) | Kind::Constant(_) => true,
        Kind::Call {
            arguments,
            volatility: Volatility::Immutable,
            ..
        } => arguments.iter().all(|x| pure(x)),
        Kind::Convert { input } => pure(input),
        Kind::Record { inputs, .. } => inputs.iter().all(|e| pure(e)),
        _ => false,
    }
}

// Rebind both projections that prepend BindOuter. Reject any reference
// to the intervening relation, including inside the row constructor.
fn shorten<T, I>(root: &mut Node<T, I>, start: usize, end: usize) -> Option<()> {
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = root
    else {
        return None;
    };
    if !items.iter().all(|v| matches!(v, Item::Constant(..))) {
        return None;
    }
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = input.as_mut() else {
        return None;
    };
    let Node { kind: OperatorKind::BindOuter { input }, .. } = input.as_mut() else {
        return None;
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = input.as_mut()
    else {
        return None;
    };
    let Node { kind: OperatorKind::BindOuter { input }, .. } = input.as_mut() else {
        return None;
    };
    let Node { kind: OperatorKind::Join {
        outer,
        condition: c,
        ..
    }, .. } = input.as_mut()
    else {
        return None;
    };
    if !matches!(c.reuse, InnerReuse::Empty)
        || c.lateral
        || !c.on_probes.is_empty()
        || c.left_nulls.is_some()
        || !c.predicates.iter().all(|p| {
            matches!(p.kind(), Kind::Constant(_))
                || matches!(p.kind(),Kind::Truth(x) if matches!(x.kind(),Kind::Constant(_)))
        })
        || !matches!(c.output, JoinOutput::PreserveLeft { .. })
    {
        return None;
    }
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items: base, .. },
    }, .. } = outer.as_ref()
    else {
        return None;
    };
    if !matches!(input.as_ref(),Node { kind: OperatorKind::BindOuter{input}, .. } if matches!(**input,Node { kind: OperatorKind::OneRow, .. }))
        || !base
            .iter()
            .all(|i| matches!(i,Item::Forward(s) if s.0<start) || matches!(i, Item::Constant(..)))
    {
        return None;
    }
    let map = |i: usize| {
        if i < start {
            Some(i)
        } else {
            Some(start + i.checked_sub(end)?)
        }
    };
    let mapped = predicates
        .iter()
        .map(|p| if pure(p) { remap(p, &map) } else { None })
        .collect::<Option<Vec<_>>>()?;
    let forwarded = items
        .iter()
        .map(|v| match v {
            Item::Forward(s) => Some(Item::Forward(InputSlot(map(s.0)?))),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    // The rejected right plan is never opened, and its ON clause is
    // constant. Neither consumes ancestor slots after the move.
    c.parent_width = 0;
    *items = forwarded;
    *predicates = physical_expr::ExpressionGroup::predicates(mapped);
    Some(())
}

/// For A × B LEFT LATERAL C(A), build B LEFT C once per A. B can
/// reuse C, but the next invocation for A must get fresh storage.
pub(in super::super) fn reuse<T, I>(
    root: &mut Node<T, I>,
    slots: &[Vec<u64>],
    columns: &[ColumnDesc],
) -> Option<()> {
    let [a, b, c] = slots else { return None };
    let start = a.len();
    let end = start + b.len();
    if columns.len() != end + c.len() {
        return None;
    }
    let Node { kind: OperatorKind::Sort {
        input,
        keys,
        presorted: 0,
        window_order: false,
        ..
    }, .. } = root
    else {
        return None;
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = input.as_mut()
    else {
        return None;
    };
    let tree = input.as_mut();
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(probe),
        method: JoinMethod::NestedLoop { probe: None },
        condition: optional,
    }, .. } = tree
    else {
        return None;
    };
    if !optional.lateral
        || optional.parent_width != 0
        || !matches!(optional.output, JoinOutput::PreserveLeft { .. })
        || optional.left_nulls.is_some()
        || !optional.on_probes.is_empty()
        || !qualify::unconditional(optional)
    {
        return None;
    }
    let Node { kind: OperatorKind::Join {
        outer: driver,
        inner: Inner::Table(_),
        method: JoinMethod::NestedLoop { probe: None },
        condition: cross,
    }, .. } = outer.as_ref()
    else {
        return None;
    };
    if cross.lateral
        || cross.output != JoinOutput::Matches
        || !cross.predicates.is_empty()
        || !cross.on_probes.is_empty()
        || cross.left_nulls.is_some()
        || cross.parent_width != 0
    {
        return None;
    }
    let Node { kind: OperatorKind::Filter { predicates, .. }, .. } = driver.as_ref() else {
        return None;
    };
    let [test] = predicates.as_slice() else {
        return None;
    };
    let (query::Comparison::Eq, l, r) = product::operands(test)? else {
        return None;
    };
    let fixed = if matches!(r.kind(), Kind::Constant(_)) {
        l.input_slot()?
    } else if matches!(l.kind(), Kind::Constant(_)) {
        r.input_slot()?
    } else {
        return None;
    };
    shorten(&mut probe.root, start, end)?;
    if keys.len() > 1 && matches!(items.get(keys[0].slot.0),Some(Item::Forward(i)) if *i==fixed) {
        keys.remove(0);
    }
    optional.lateral = false;
    optional.reuse = InnerReuse::Materialize;
    optional.predicates = Default::default();
    let Node { kind: OperatorKind::Join {
        outer,
        inner,
        condition,
        method,
    }, .. } = std::mem::replace(tree, Node::draft(OperatorKind::OneRow))
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(table),
        condition: mut cross,
        method: join,
    }, .. } = *outer
    else {
        unreachable!()
    };
    cross.lateral = true;
    cross.reuse = InnerReuse::Scan;
    let scan = Node::draft(OperatorKind::Scan {
        table,
        access: physical_plan::ScanAccess::Table(physical_plan::PrimaryScan::Serial(
            physical_plan::PrimaryKeySelection::Full,
        )),
    });
    let branch = Node::draft(OperatorKind::Join {
        outer: Box::new(scan),
        inner,
        condition,
        method,
    });
    *tree = Node::draft(OperatorKind::Join {
        outer,
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: branch,
            output: RowLayout::new(columns[start..].to_vec()),
        })),
        condition: cross,
        method: join,
    });
    Some(())
}

pub(in super::super) fn constant<T, I>(n: &Node<T, I>) -> bool {
    matches!(n,Node { kind: OperatorKind::Projection{input,expressions:Projection::Expressions{items,..}}, .. } if matches!(**input,Node { kind: OperatorKind::OneRow, .. }) && items.iter().all(|i|matches!(i,Item::Constant(..))))
}

/// Pull a restriction over an identity projection of a constant row
/// into LEFT JOIN's ON list. Both predicates must run before null padding.
pub(in super::super) fn postpone<T, I>(root: &mut Node<T, I>, slots: &[Vec<u64>]) -> Option<()> {
    let [a, b, c] = slots else { return None };
    let width = a.len() + b.len();
    let direct = |p: &Arc<PhysicalExpr>| {
        product::operands(p)
            .is_some_and(|(_, x, y)| x.input_slot().is_some() && y.input_slot().is_some())
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(right),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
    }, .. } = root
    else {
        return None;
    };
    if !condition.lateral
        || condition.parent_width != 0
        || condition.left_nulls.is_some()
        || !condition.on_probes.is_empty()
        || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        || condition.predicates.is_empty()
        || !condition.predicates.iter().all(direct)
    {
        return None;
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(second),
        condition: cross,
        ..
    }, .. } = outer.as_ref()
    else {
        return None;
    };
    if cross.output != JoinOutput::Matches
        || !cross.predicates.is_empty()
        || !constant(outer)
        || !constant(&second.root)
    {
        return None;
    }
    let Node { kind: OperatorKind::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    }, .. } = &mut right.root
    else {
        return None;
    };
    if items.len() != c.len()
        || !items
            .iter()
            .enumerate()
            .all(|(i, item)| matches!(item,Item::Forward(s) if s.0==width+i))
    {
        return None;
    }
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = input.as_mut() else {
        return None;
    };
    if !predicates.iter().all(direct) {
        return None;
    }
    let Node { kind: OperatorKind::BindOuter { input }, .. } = input.as_mut() else {
        return None;
    };
    let Node { kind: OperatorKind::Projection {
        input: base,
        expressions: Projection::Expressions { items, .. },
    }, .. } = input.as_mut()
    else {
        return None;
    };
    if items.len() != c.len()
        || !items.iter().all(|i| matches!(i, Item::Constant(..)))
        || !matches!(base.as_ref(),Node { kind: OperatorKind::BindOuter{input}, .. } if matches!(**input,Node { kind: OperatorKind::OneRow, .. }))
    {
        return None;
    }
    **base = Node::draft(OperatorKind::OneRow);
    predicates.append_predicates(&mut condition.predicates);
    condition.predicates = std::mem::take(predicates);
    condition.lateral = false;
    condition.reuse = InnerReuse::Scan;
    right.root = std::mem::replace(input.as_mut(), Node::draft(OperatorKind::OneRow));
    Some(())
}

/// Reject a NULL driver key before rescanning a side that only forwards
/// parameters or scan fields. A volatile right side cannot be skipped.
pub(in super::super) fn filter_driver<T, I>(
    root: &mut Node<T, I>,
    slots: &[Vec<u64>],
) -> Option<()> {
    let [left, _] = slots else { return None };
    let Node { kind: OperatorKind::Projection { input: root, .. }, .. } = root else {
        return None;
    };
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = &mut **root else {
        return None;
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(q),
        condition: c,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = &mut **input
    else {
        return None;
    };
    if c.parent_width!=0 || !c.on_probes.is_empty() || c.output!=JoinOutput::Matches || c.left_nulls.is_some()
        || !qualify::unconditional(c) || !matches!(**outer,Node { kind: OperatorKind::Scan{..}, .. })
        || !predicates.iter().all(|p|matches!(p.kind(),Kind::IsNotNull(x) if x.input_slot().is_some_and(|i|i.0<left.len()))) {return None}
    let Node { kind: OperatorKind::Projection {
        input: source,
        expressions: Projection::Expressions { items, .. },
    }, .. } = &q.root
    else {
        return None;
    };
    let scan = match &**source {
        Node { kind: OperatorKind::BindOuter { input }, .. } => input.as_ref(),
        n => n,
    };
    if !matches!(scan, Node { kind: OperatorKind::OneRow, .. } | Node { kind: OperatorKind::Scan { .. }, .. })
        || !items.iter().all(|i| matches!(i, Item::Forward(_)))
    {
        return None;
    }
    let driver = std::mem::replace(outer, Box::new(Node::draft(OperatorKind::OneRow)));
    **outer = Node::draft(OperatorKind::Filter {
        input: driver,
        predicates: std::mem::take(predicates),
    });
    **root = std::mem::replace(&mut **input, Node::draft(OperatorKind::OneRow));
    Some(())
}
