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

//! Parameter dependencies of UNION ALL branches in lateral joins.
use physical_plan::OperatorKind;
use super::*;
use dependent::{simple, strict, unrestricted};

fn push<T, I>(children: &mut [Node<T, I>], test: &Arc<PhysicalExpr>, width: usize) -> Option<()> {
    let (_, a, b) = product::operands(test)?;
    let (key, value) = if a.input_slot()?.0 == width {
        (b, a)
    } else {
        (a, b)
    };
    if key.input_slot()?.0 >= width || value.input_slot()?.0 != width {
        return None;
    }
    // Validate every branch before changing any of them. Projection over a
    // single bound row can be tested without reading another input.
    let mut pending = Vec::new();
    for child in children {
        let Node { kind: OperatorKind::Projection { input, expressions }, .. } = child else {
            return None;
        };
        let Projection::Expressions { items, memo_slots: 0, .. } = expressions else {
            return None;
        };
        if !matches!(&**input,Node { kind: OperatorKind::BindOuter{input}, .. } if matches!(**input,Node { kind: OperatorKind::OneRow, .. })) {
            return None;
        }
        let expr = match items.as_slice() {
            [Item::Forward(slot)] => PhysicalExpr::input(*slot, value.result_type().clone()),
            [Item::Compute { expr, .. }]
                if simple(expr) && expr.result_type() == value.result_type() =>
            {
                expr.clone()
            }
            _ => return None,
        };
        let kind = test
            .try_map_children(|arg| {
                Ok::<_, ()>(if arg.input_slot() == Some(InputSlot(width)) {
                    expr.clone()
                } else {
                    arg
                })
            })
            .ok()?;
        pending.push((
            input,
            PhysicalExpr::try_new(kind, test.result_type().clone()).ok()?,
        ));
    }
    for (input, check) in pending {
        let source = std::mem::replace(input.as_mut(), Node::draft(OperatorKind::OneRow));
        **input = Node::draft(OperatorKind::Filter {
            input: Box::new(source),
            predicates: physical_expr::ExpressionGroup::predicates(vec![check]),
        });
    }
    Some(())
}

fn branches<'a, T, I>(
    root: &'a mut Node<T, I>,
) -> Option<(
    &'a mut Node<T, I>,
    &'a mut [Node<T, I>],
    &'a mut JoinCondition<T, I>,
)> {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(plan),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
    }, .. } = root
    else {
        return None;
    };
    if !condition.lateral
        || !condition.on_probes.is_empty()
        || condition.left_nulls.is_some()
        || condition.output != JoinOutput::Matches
        || plan.output.len() != 1
    {
        return None;
    }
    let Node { kind: OperatorKind::Append { children }, .. } = &mut plan.root else {
        return None;
    };
    Some((outer, children, condition))
}

pub(in super::super) fn filter<T, I>(root: &mut Node<T, I>, slots: &[Vec<u64>]) -> Option<()> {
    let Node { kind: OperatorKind::Projection { input: source, .. }, .. } = root else {
        return None;
    };
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = source.as_mut() else {
        return None;
    };
    let [test] = predicates.as_slice() else {
        return None;
    };
    let (output, prefix) = slots.split_last()?;
    let (outer, children, c) = branches(input)?;
    if output.len() != 1 || c.parent_width != 0 || !c.predicates.is_empty() {
        return None;
    }
    push(children, test, prefix.iter().map(Vec::len).sum())?;
    // Preserve the probe stream of the driving join and walk matching
    // hash chains in bucket order before evaluating its dependent branches.
    if let (
        [left, right],
        Node { kind: OperatorKind::Join {
            inner: Inner::Table(_),
            method,
            condition,
            ..
        }, .. },
    ) = (prefix, outer)
    {
        if matches!(method, JoinMethod::Hash { .. })
            && matches!(condition.output, JoinOutput::PreserveLeft { .. })
        {
            if let Some(key) = equality(condition, left.len()) {
                *method = JoinMethod::HashPairs {
                    keys: vec![key],
                    build_left: false,
                    widths: (left.len(), right.len()),
                };
            }
        }
    }
    **source = std::mem::replace(input.as_mut(), Node::draft(OperatorKind::OneRow));
    Some(())
}

// Eliminate a range of unused parameters, including from the projection.
// A reference to even one removed column makes the entire shift unsafe.
fn shift<T, I>(
    children: &mut [Node<T, I>],
    skip: std::ops::Range<usize>,
    result: bool,
) -> Option<()> {
    let map = |i: usize| {
        if i < skip.start {
            Some(i)
        } else if i >= skip.end {
            Some(i - skip.len())
        } else {
            None
        }
    };
    let mut pending = Vec::new();
    for child in children {
        let Node { kind: OperatorKind::Projection { input, expressions }, .. } = child else {
            return None;
        };
        let Projection::Expressions { items, memo_slots: 0, .. } = expressions else {
            return None;
        };
        let Node { kind: OperatorKind::Filter { input, predicates }, .. } = input.as_mut() else {
            return None;
        };
        let Node { kind: OperatorKind::BindOuter { input }, .. } = input.as_ref() else {
            return None;
        };
        if !(if result {
            matches!(**input, Node { kind: OperatorKind::OneRow, .. })
        } else {
            matches!(**input, Node { kind: OperatorKind::Scan { .. }, .. })
        }) {
            return None;
        }
        let [item] = items.as_mut_slice() else {
            return None;
        };
        let shifted = match item {
            Item::Forward(slot) => Item::Forward(InputSlot(map(slot.0)?)),
            Item::Compute { expr, result_type } if simple(expr) => Item::Compute {
                expr: remap(expr, &map)?,
                result_type: result_type.clone(),
            },
            _ => return None,
        };
        let tests = predicates
            .iter()
            .map(|p| simple(p).then(|| remap(p, &map))?)
            .collect::<Option<Vec<_>>>()?;
        pending.push((expressions, shifted, predicates, tests));
    }
    for (expressions, shifted, predicates, tests) in pending {
        *expressions = Projection::from_items(vec![shifted], 0);
        *predicates = physical_expr::ExpressionGroup::predicates(tests);
    }
    Some(())
}

pub(in super::super) fn nested<T, I>(root: &mut Node<T, I>, slots: &[Vec<u64>]) -> Option<()> {
    let [local, output] = slots else { return None };
    let (_, children, c) = branches(root)?;
    let parent = c.parent_width;
    if parent == 0 || output.len() != 1 {
        return None;
    }
    match c.predicates.as_slice() {
        [test] => {
            push(children, test, parent + local.len())?;
            c.predicates = Default::default();
        }
        [] => {
            // The enclosing join supplies the remaining parameters. Its
            // rescan starts a fresh buffer for each enclosing row.
            shift(children, parent..parent + local.len(), false)?;
            c.lateral = false;
            c.parent_width = 0;
            c.reuse = InnerReuse::Materialize;
        }
        _ => return None,
    }
    Some(())
}

pub(in super::super) fn buffer<T, I>(
    root: &mut Node<T, I>,
    slots: &[Vec<u64>],
    mut columns: Vec<sql_types::ColumnDesc>,
) -> Option<()> {
    let [a, b, _, _] = slots else { return None };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(plan),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = root
    else {
        return None;
    };
    let Node { kind: OperatorKind::Join {
        outer: driver,
        inner: Inner::Table(_),
        condition: prefix,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = outer.as_ref()
    else {
        return None;
    };
    if !matches!(**driver, Node { kind: OperatorKind::Scan { .. }, .. })
        || !unrestricted(prefix)
        || columns.len() != b.len()
        || !condition.lateral
        || !condition.on_probes.is_empty()
        || condition.parent_width != 0
        || condition.left_nulls.is_some()
        || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
    {
        return None;
    }
    let [test] = condition.predicates.as_slice() else {
        return None;
    };
    let skip = a.len();
    if !strict(test, skip..skip + b.len()) {
        return None;
    }
    let check = remap(test, &|i| i.checked_sub(skip))?;
    let (scan, children, c) = branches(&mut plan.root)?;
    if !matches!(scan, Node { kind: OperatorKind::Scan { .. }, .. })
        || c.parent_width != skip + b.len()
        || !c.predicates.is_empty()
    {
        return None;
    }
    shift(children, 0..skip, true)?;
    c.parent_width -= skip;
    condition.predicates = physical_expr::ExpressionGroup::predicates(vec![check]);
    columns.extend(plan.output.columns().iter().cloned().map(|mut col| {
        col.nullable = true;
        col
    }));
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
        outer,
        inner: Inner::Table(table),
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
        outer: Box::new(Node::draft(OperatorKind::Scan {
            table,
            access: physical_plan::ScanAccess::Table(super::super::PrimaryScan::Serial(
                super::super::PrimaryKeySelection::Full,
            )),
        })),
        inner,
        condition,
        method,
    });
    *root = Node::draft(OperatorKind::Join {
        outer,
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: branch,
            output: RowLayout::new(columns),
        })),
        condition: prefix,
        method: strategy,
    });
    Some(())
}
