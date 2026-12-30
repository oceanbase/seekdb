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

//! A strict restriction on the nullable side of a right join discards
//! its synthetic row. Carry a projected scalar to both its output and
//! its lateral consumer, keeping their evaluation in the supplying loop.
use physical_plan::OperatorKind;
use super::*;
use physical_plan::{ProbeKind, ScalarProbe};
use sql_types::ColumnDesc;

fn nested<T, I>(
    node: &Node<T, I>,
) -> Option<(&Node<T, I>, &PhysicalPlan<T, I>, &JoinCondition<T, I>)> {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(plan),
        condition: c,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = node
    else {
        return None;
    };
    if c.parent_width != 0
        || !c.on_probes.is_empty()
        || !qualify::unconditional(c)
        || !matches!(c.reuse, InnerReuse::Scan | InnerReuse::Materialize)
    {
        return None;
    }
    Some((outer, plan, c))
}
fn limited<T, I>(node: &Node<T, I>) -> Option<(&Node<T, I>, &Item)> {
    let Node { kind: OperatorKind::Limit {
        input,
        count: 1,
        offset: 0,
    }, .. } = node
    else {
        return None;
    };
    let (input, [field]) = shape::projection(input)? else {
        return None;
    };
    Some((input, field))
}
fn filter<T, I>(node: &Node<T, I>) -> Option<(&Node<T, I>, &Arc<PhysicalExpr>)> {
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = node else {
        return None;
    };
    let [p] = predicates.as_slice() else {
        return None;
    };
    Some((input, p))
}
fn local(test: &PhysicalExpr, width: usize) -> Option<()> {
    let (_, a, b) = product::operands(test)?;
    let (v, k) = if a.input_slot().is_some() {
        (a, b)
    } else {
        (b, a)
    };
    (v.input_slot()?.0 < width && matches!(k.kind(), Kind::Constant(_))).then_some(())
}
fn one<T, I>(node: &Node<T, I>) -> bool {
    matches!(node,Node { kind: OperatorKind::BindOuter{input}, .. } if matches!(**input,Node { kind: OperatorKind::OneRow, .. }))
}
struct Binding {
    columns: Vec<ColumnDesc>,
    values: Vec<Item>,
    source_width: usize,
    dependent: bool,
    gate: Arc<PhysicalExpr>,
    forwarded: InputSlot,
}

fn inspect<T, I>(node: &Node<T, I>, width: usize, columns: &[ColumnDesc]) -> Option<Binding> {
    let (filtered, targets) = shape::projection(node)?;
    let (chain, where_clause) = filter(filtered)?;
    local(where_clause, width)?;
    let (right, consumer, c) = nested(chain)?;
    if !c.lateral || c.left_nulls.is_some() || c.output != JoinOutput::Matches {
        return None;
    }
    let (test, Item::Forward(field)) = limited(&consumer.root)? else {
        return None;
    };
    let (row, guard) = filter(test)?;
    let Kind::Truth(x) = guard.kind() else {
        return None;
    };
    if x.input_slot()?.0 != width || field.0 >= width || !one(row) {
        return None;
    }
    let (pair, unit, c) = nested(right)?;
    if c.lateral
        || !matches!(
            c.output,
            JoinOutput::Matches | JoinOutput::PreserveLeft { .. }
        )
    {
        return None;
    }
    let (Node { kind: OperatorKind::OneRow, .. }, [Item::Constant(unit, declaration)]) = shape::projection(&unit.root)? else {
        return None;
    };
    let (scan, source, c) = nested(pair)?;
    shape::full_scan(scan)?;
    if c.lateral || c.output != JoinOutput::Matches || c.left_nulls.is_some() {
        return None;
    }
    let (Node { kind: OperatorKind::ScalarApply { outer, probes }, .. }, [Item::Forward(scalar)]) = shape::projection(&source.root)?
    else {
        return None;
    };
    let [probe] = probes.as_slice() else {
        return None;
    };
    probe.literal()?;
    let (base, limited_row, c) = nested(outer)?;
    if c.output != JoinOutput::Matches || c.left_nulls.is_some() || limited_row.output.len() != 1 {
        return None;
    }
    let (base, test) = filter(base)?;
    let source_width = scalar.0.checked_sub(1)?;
    local(test, source_width)?;
    shape::full_scan(base)?;
    let (row, expression) = limited(&limited_row.root)?;
    if !one(row) {
        return None;
    }
    // A dead reference still constrains where the lateral row is produced.
    let dependent = match expression {
        Item::Forward(slot) if slot.0 < source_width => true,
        Item::Constant(..) => false,
        _ => return None,
    };
    let prefix = usize::from(dependent);
    let carried = prefix + 2;
    let gate = remap(guard, &|i| (i == width).then_some(prefix + 1))?;
    let mut output = vec![];
    if dependent {
        let mut dead = limited_row.output.columns()[0].clone();
        dead.nullable = true;
        output.push(dead);
    }
    let x = columns.get(width)?;
    output.extend([x.clone(), x.clone()]);
    output.extend_from_slice(&columns[..width]);
    output.extend_from_slice(consumer.output.columns());
    let values = targets
        .iter()
        .map(|item| {
            let Item::Forward(slot) = item else {
                return None;
            };
            Some(if slot.0 < width {
                Item::Forward(InputSlot(carried + slot.0))
            } else if slot.0 == width {
                Item::Forward(InputSlot(prefix))
            } else if slot.0 == width + 1 {
                Item::Constant(unit.clone(), declaration.clone())
            } else if slot.0 == width + 2 {
                Item::Forward(InputSlot(carried + width))
            } else {
                return None;
            })
        })
        .collect::<Option<Vec<_>>>()?;
    if !targets
        .iter()
        .any(|i| matches!(i,Item::Forward(s) if s.0==width))
    {
        return None;
    }
    Some(Binding {
        columns: output,
        values,
        source_width,
        dependent,
        gate,
        forwarded: InputSlot(carried + field.0),
    })
}
fn join<T, I>(
    left: Node<T, I>,
    right: PhysicalPlan<T, I>,
    lateral: bool,
    parent_width: usize,
) -> Node<T, I> {
    Node::draft(OperatorKind::Join {
        outer: Box::new(left),
        inner: Inner::Query(Box::new(right)),
        method: JoinMethod::NestedLoop { probe: None },
        condition: JoinCondition {
            output: JoinOutput::Matches,
            left_nulls: None,
            on_probes: vec![],
            predicates: Default::default(),
            reuse: InnerReuse::Scan,
            lateral,
            parent_width,
        },
    })
}
fn split<T, I>(node: Node<T, I>) -> (Node<T, I>, PhysicalPlan<T, I>) {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(plan),
        ..
    }, .. } = node
    else {
        unreachable!()
    };
    (*outer, *plan)
}
pub(in super::super) fn apply<T, I>(
    node: &mut Node<T, I>,
    slots: &[Vec<u64>],
    columns: &[ColumnDesc],
) -> Option<()> {
    let [table, _, _, _] = slots else { return None };
    let width = table.len();
    if slots[1..].iter().any(|s| s.len() != 1) || columns.len() != width + 3 {
        return None;
    }
    let path = inspect(node, width, columns)?;
    let Node { kind: OperatorKind::Projection { input, .. }, .. } = std::mem::replace(node, Node::draft(OperatorKind::OneRow)) else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = *input else {
        unreachable!()
    };
    let (right, mut consumer) = split(*input);
    let (pair, _) = split(right);
    let (scan, source) = split(pair);
    let Node { kind: OperatorKind::Projection { input, .. }, .. } = source.root else {
        unreachable!()
    };
    let Node { kind: OperatorKind::ScalarApply { outer, mut probes }, .. } = *input else {
        unreachable!()
    };
    let (driver, limited) = split(*outer);
    let mut dead_column = limited.output.columns()[0].clone();
    dead_column.nullable = true;
    let dead = Node::draft(OperatorKind::Limit {
        input: Box::new(project(
            Node::draft(OperatorKind::OneRow),
            vec![Item::Constant(values::ScalarValue::NULL, dead_column)],
        )),
        count: 1,
        offset: 0,
    });
    let (outer, carrier, base) = if path.dependent {
        (driver, dead, 1)
    } else {
        (dead, driver, path.source_width)
    };
    // Pulling the scalar into the lateral guard creates a second
    // independently addressable parameter. The executor resolves equal
    // literal parameters to the same lazy slot.
    let (value, column) = probes[0].literal().unwrap();
    let ProbeKind::Scalar(layout) = &probes[0].kind else { return None };
    probes.push(ScalarProbe {
        input: project(Node::draft(OperatorKind::OneRow), vec![Item::Constant(value.clone(), column.clone())]),
        kind: ProbeKind::Scalar(layout.clone()),
        scope: physical_plan::ProbeScope::Statement,
    });
    let mut refs = vec![];
    if path.dependent {
        refs.push(Item::Forward(InputSlot(0)))
    }
    refs.extend([
        Item::Forward(InputSlot(base)),
        Item::Forward(InputSlot(base + 1)),
    ]);
    let prefix = refs.len();
    let carrier = project(
        Node::draft(OperatorKind::ScalarApply {
            outer: Box::new(carrier),
            probes,
        }),
        refs,
    );
    let Node { kind: OperatorKind::Limit { input, .. }, .. } = &mut consumer.root else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = input.as_mut()
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Filter {
        predicates: gate, ..
    }, .. } = input.as_mut()
    else {
        unreachable!()
    };
    *gate = physical_expr::ExpressionGroup::predicates(vec![path.gate]);
    items[0] = Item::Forward(path.forwarded);
    let scan = Node::draft(OperatorKind::Filter {
        input: Box::new(scan),
        predicates,
    });
    let body = join(scan, consumer, true, prefix);
    let inner = join(
        carrier,
        PhysicalPlan {
            root: body,
            output: RowLayout::new(path.columns[prefix..].to_vec()),
        },
        true,
        0,
    );
    let driver = Node::draft(OperatorKind::Projection {
        input: Box::new(outer),
        expressions: Projection::Prefix(0),
    });
    *node = project(
        join(
            driver,
            PhysicalPlan {
                root: inner,
                output: RowLayout::new(path.columns),
            },
            false,
            0,
        ),
        path.values,
    );
    Some(())
}
