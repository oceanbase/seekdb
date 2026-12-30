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

//! A LEFT B ON true LEFT LATERAL C ON strict(B,C) may buffer B LEFT C
//! if C never reads A. A missing B cannot match through the strict key.
//! Rebind C to B alone and leave the match test above C's local joins.
use physical_plan::OperatorKind;
use super::*;

pub(super) fn simple(e: &PhysicalExpr) -> bool {
    match e.kind() {
        Kind::Input(_) | Kind::Constant(_) => true,
        Kind::Call {
            arguments,
            volatility: Volatility::Immutable,
            ..
        } => arguments.iter().all(|a| simple(a)),
        Kind::NativeCompare(_, _, a, b) => simple(a) && simple(b),
        _ => false,
    }
}

pub(super) fn strict(test: &PhysicalExpr, range: std::ops::Range<usize>) -> bool {
    if !simple(test) {
        return false;
    }
    let in_range = |e: &Arc<PhysicalExpr>| e.input_slot().is_some_and(|i| range.contains(&i.0));
    match test.kind() {
        Kind::Call {
            function,
            arguments,
            ..
        } => function.is_strict() && arguments.iter().any(in_range),
        Kind::NativeCompare(_, _, a, b) => in_range(a) || in_range(b),
        _ => false,
    }
}

pub(super) fn unrestricted<T, I>(c: &JoinCondition<T, I>) -> bool {
    !c.lateral
        && c.parent_width == 0
        && c.left_nulls.is_none()
        && c.on_probes.is_empty()
        && matches!(c.output, JoinOutput::PreserveLeft { .. })
        && c.predicates.iter().all(|p| {
            let expr = match p.kind() {
                Kind::Truth(e) => e,
                _ => p,
            };
            matches!(expr.kind(),Kind::Constant(v) if matches!(v.truth(),Ok(values::Truth::True)))
        })
}

// Restrict reuse to a deterministic projection over an equijoin.
fn reusable<T, I>(node: &Node<T, I>) -> bool {
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = node
    else {
        return false;
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(_),
        method: JoinMethod::Hash { .. } | JoinMethod::HashPairs { .. },
        condition,
    }, .. } = input.as_ref()
    else {
        return false;
    };
    !condition.lateral
        && condition.on_probes.is_empty()
        && condition.predicates.iter().all(|p| simple(p))
        && matches!(**outer, Node { kind: OperatorKind::Scan { .. }, .. })
        && items
            .iter()
            .all(|item| matches!(item, Item::Forward(_) | Item::Constant(..)))
}

fn rebind<T, I>(root: &mut Node<T, I>, skip: usize, width: usize) -> Option<()> {
    let (node, build) = match root {
        Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Table(_),
            method,
            condition,
        }, .. } if !condition.lateral
            && condition.output == JoinOutput::Matches
            && matches!(
                method,
                JoinMethod::Hash { .. } | JoinMethod::HashPairs { .. }
            ) =>
        {
            let Node { kind: OperatorKind::Projection {
                expressions: Projection::Expressions { items, .. },
                ..
            }, .. } = outer.as_ref()
            else {
                return None;
            };
            let keys = equality(condition, items.len())?;
            let count = items.len();
            (
                outer.as_mut(),
                Some((method, keys, (count, width.checked_sub(count)?))),
            )
        }
        other => (other, None),
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = node
    else {
        return None;
    };
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = input.as_mut() else {
        return None;
    };
    let Node { kind: OperatorKind::BindOuter { input }, .. } = input.as_ref() else {
        return None;
    };
    if !matches!(**input, Node { kind: OperatorKind::Scan { .. }, .. }) || !predicates.iter().all(|p| simple(p)) {
        return None;
    }
    let local = predicates
        .iter()
        .map(|p| remap(p, &|i| i.checked_sub(skip)))
        .collect::<Option<Vec<_>>>()?;
    let shifted = items
        .iter()
        .map(|item| match item {
            Item::Forward(i) => Some(Item::Forward(InputSlot(i.0.checked_sub(skip)?))),
            Item::Constant(v, column) => Some(Item::Constant(v.clone(), column.clone())),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    *items = shifted;
    *predicates = physical_expr::ExpressionGroup::predicates(local);
    if let Some((method, key, widths)) = build {
        *method = JoinMethod::HashPairs {
            keys: vec![key],
            build_left: true,
            widths,
        };
    }
    Some(())
}

/// Repeated equality keys in the preserved scan can emit the same
/// matching tuple many times. A plain probe can reuse the whole projected
/// row as its binary key, covering both scan and post-join conditions.
pub(in super::super) fn repeated<C: super::super::PlanCatalog>(
    node: &super::super::LogicalPlan<'_>,
    catalog: &C,
) -> Result<bool, C::Error> {
    use super::super::{access, LogicalPlan};
    let LogicalPlan::Join { left, right, .. } = node else {
        return Ok(false);
    };
    if !matches!(**right, LogicalPlan::Inline { lateral: true, .. }) || !catalog.memoize_enabled() {
        return Ok(false);
    }
    let LogicalPlan::Join { right, .. } = left.as_ref() else {
        return Ok(false);
    };
    let LogicalPlan::Inline {
        input,
        lateral: false,
        ..
    } = right.as_ref()
    else {
        return Ok(false);
    };
    let LogicalPlan::Project { input, .. } = input.as_ref() else {
        return Ok(false);
    };
    let LogicalPlan::Join {
        left,
        right,
        conditions,
        kind: query::JoinKind::Left,
        ..
    } = input.as_ref()
    else {
        return Ok(false);
    };
    let (
        LogicalPlan::Scan {
            table, relation: a, ..
        },
        LogicalPlan::Scan { relation: b, .. },
        [test],
    ) = (left.as_ref(), right.as_ref(), conditions.as_slice())
    else {
        return Ok(false);
    };
    let Some((var, _)) = access::hash_equality(test, *b) else {
        return Ok(false);
    };
    let Some(column) = var.catalog_id().filter(|_| var.relation == *a) else {
        return Ok(false);
    };
    Ok(
        matches!((catalog.estimated_rows(table)?,catalog.estimated_groups(table,column.0)?),
        (Some(rows),Some(groups)) if groups>0.0 && groups<rows),
    )
}

pub(super) fn regroup<T, I>(
    root: &mut Node<T, I>,
    slots: &[Vec<u64>],
    repeated: bool,
) -> Option<()> {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(probe),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = root
    else {
        return None;
    };
    let Node { kind: OperatorKind::Join {
        outer: driver,
        inner: Inner::Query(side),
        condition: prefix,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = outer.as_ref()
    else {
        return None;
    };
    if !condition.lateral
        || condition.parent_width != 0
        || condition.left_nulls.is_some()
        || !condition.on_probes.is_empty()
        || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        || !unrestricted(prefix)
        || !matches!(**driver, Node { kind: OperatorKind::Scan { .. }, .. })
        || !reusable(&side.root)
        || !matches!(condition.reuse, InnerReuse::Scan)
    {
        return None;
    }
    let [test] = condition.predicates.as_slice() else {
        return None;
    };
    let skip = slots.first()?.len();
    let width = side.output.len();
    if !strict(test, skip..skip + width) {
        return None;
    }
    let check = remap(test, &|i| i.checked_sub(skip))?;
    let n = probe.output.len();
    let mut columns = side.output.columns().to_vec();
    columns.extend(probe.output.columns().iter().cloned().map(|mut c| {
        c.nullable = true;
        c
    }));
    let cache = repeated
        && (1..=2).contains(&width)
        && matches!(probe.root, Node { kind: OperatorKind::Projection { .. }, .. })
        && side
            .output
            .columns()
            .iter()
            .all(|c| c.sql_type.is_signed_integer());
    rebind(&mut probe.root, skip, n)?;
    if cache {
        condition.reuse = InnerReuse::MemoizeBinary {
            first: InputSlot(0),
            second: (width == 2).then_some(InputSlot(1)),
        };
    }
    let original = std::mem::replace(&mut probe.root, Node::draft(OperatorKind::OneRow));
    probe.root = Node::draft(OperatorKind::Projection {
        input: Box::new(Node::draft(OperatorKind::Filter {
            input: Box::new(Node::draft(OperatorKind::BindOuter {
                input: Box::new(original),
            })),
            predicates: physical_expr::ExpressionGroup::predicates(vec![check]),
        })),
        expressions: Projection::from_items(
            (width..width + n)
                .map(|i| Item::Forward(InputSlot(i)))
                .collect(),
            0,
        ),
    });
    condition.predicates = Default::default();
    let Node { kind: OperatorKind::Join {
        outer,
        inner,
        condition,
        method,
    }, .. } = std::mem::replace(root, Node::draft(OperatorKind::OneRow))
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        outer: driver,
        inner: Inner::Query(side),
        condition: mut prefix,
        method: strategy,
    }, .. } = *outer
    else {
        unreachable!()
    };
    prefix.output = JoinOutput::PreserveLeft {
        null_width: columns.len(),
    };
    prefix.reuse = InnerReuse::Materialize;
    let branch = Node::draft(OperatorKind::Join {
        outer: Box::new(side.root),
        inner,
        condition,
        method,
    });
    *root = Node::draft(OperatorKind::Join {
        outer: driver,
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: branch,
            output: RowLayout::new(columns),
        })),
        condition: prefix,
        method: strategy,
    });
    Some(())
}

/// A lateral scan that projects only the driver key is independent of
/// the middle relation. Build it once per driver and preserve unmatched
/// rows of the middle input inside that same parameter scope.
pub(in super::super) fn inject<T, I>(
    root: &mut Node<T, I>,
    slots: &[Vec<u64>],
    mut columns: Vec<sql_types::ColumnDesc>,
) -> Option<()> {
    let [a, b, c] = slots else { return None };
    if b.len() != columns.len() || c.len() != 1 {
        return None;
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(probe),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = &*root
    else {
        return None;
    };
    let Node { kind: OperatorKind::Join {
        outer: driver,
        inner: Inner::Table(_),
        condition: cross,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = outer.as_ref()
    else {
        return None;
    };
    if !matches!(**driver, Node { kind: OperatorKind::Scan { .. }, .. })
        || cross.lateral
        || !cross.predicates.is_empty()
        || cross.left_nulls.is_some()
        || cross.parent_width != 0
        || !cross.on_probes.is_empty()
        || !matches!(cross.output, JoinOutput::Matches)
        || !matches!(cross.reuse, InnerReuse::Scan | InnerReuse::Materialize)
        || !condition.lateral
        || condition.reuse != InnerReuse::Scan
        || !matches!(condition.output, JoinOutput::PreserveLeft { null_width: 1 })
    {
        return None;
    }
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = &probe.root
    else {
        return None;
    };
    if !matches!(items.as_slice(),[Item::Forward(f)] if f.0<a.len())
        || !matches!(&**input,Node { kind: OperatorKind::BindOuter{input}, .. } if matches!(**input,Node { kind: OperatorKind::Scan{..}, .. }))
    {
        return None;
    }
    let (key, inner) = equality(condition, a.len() + b.len())?;
    if key.0 < a.len() || key.0 >= a.len() + b.len() || inner.0 != 0 {
        return None;
    }
    let check = remap(&condition.predicates[0], &|i| i.checked_sub(a.len()))?;
    let mut col = probe.output.columns().first()?.clone();
    col.nullable = true;
    columns.push(col);
    let Node { kind: OperatorKind::Join {
        outer,
        inner: probe,
        mut condition,
        method,
    }, .. } = std::mem::replace(root, Node::draft(OperatorKind::OneRow))
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        outer: driver,
        inner: side,
        condition: mut cross,
        ..
    }, .. } = *outer
    else {
        unreachable!()
    };
    condition.lateral = false;
    condition.predicates = physical_expr::ExpressionGroup::predicates(vec![check]);
    let branch = Node::draft(OperatorKind::Join {
        outer: Box::new(super::super::outer_node(side)),
        inner: probe,
        method: JoinMethod::Hash {
            outer: vec![InputSlot(key.0 - a.len())],
            inner,
        },
        condition,
    });
    cross.lateral = true;
    cross.reuse = InnerReuse::Scan;
    *root = Node::draft(OperatorKind::Join {
        outer: driver,
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: branch,
            output: RowLayout::new(columns),
        })),
        method,
        condition: cross,
    });
    Some(())
}
