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

//! Factor an independent outer join out of a strict lateral restriction.
//! Both nullable inputs must be present for the comparison to succeed.
//! A constant driver can be evaluated on the independent product so the
//! parent still sees exactly the same columns, including function inputs.
use physical_plan::OperatorKind;
use super::super::{LogicalPlan, PlanCatalog, PrimaryKeySelection, PrimaryScan};
use super::*;
use physical_plan::ScanAccess;

pub(in super::super) struct Path {
    width: usize,
    single_driver: bool,
}

pub(in super::super) fn request<C: PlanCatalog>(
    node: &LogicalPlan<'_>,
    catalog: &C,
) -> Result<Option<Path>, C::Error> {
    let Some((source, driver)) = inputs(node) else {
        return Ok(None);
    };
    let Some(width) = catalog.scan_width(source) else {
        return Ok(None);
    };
    let single_driver = catalog.estimated_rows(driver)?.is_some_and(|n| n <= 1.0);
    Ok(Some(Path {
        width,
        single_driver,
    }))
}

fn inputs<'a, 's>(
    node: &'a LogicalPlan<'s>,
) -> Option<(&'a query::RelationRef<'s>, &'a query::RelationRef<'s>)> {
    let mut n = node;
    if let LogicalPlan::Join { left, right, .. } = n {
        if matches!(**right, LogicalPlan::FunctionScan { .. }) {
            n = left;
        }
    }
    let LogicalPlan::Join {
        left,
        right,
        lock: None,
        ..
    } = n
    else {
        return None;
    };
    if !matches!(**right, LogicalPlan::Inline { lateral: true, .. }) {
        return None;
    }
    let LogicalPlan::Join {
        right, lock: None, ..
    } = &**left
    else {
        return None;
    };
    let LogicalPlan::Inline {
        input,
        lateral: false,
        ..
    } = &**right
    else {
        return None;
    };
    let LogicalPlan::Project { input, .. } = &**input else {
        return None;
    };
    let mut first = &**input;
    let mut side = None;
    while let LogicalPlan::Join {
        left,
        right,
        lock: None,
        ..
    } = first
    {
        side = Some(&**right);
        first = left;
    }
    let mut other = side?;
    while let LogicalPlan::Join {
        left, lock: None, ..
    } = other
    {
        other = left;
    }
    let LogicalPlan::Scan {
        table: driver,
        lock: None,
        ..
    } = other
    else {
        return None;
    };
    let LogicalPlan::Scan {
        table, lock: None, ..
    } = first
    else {
        return None;
    };
    Some((table, driver))
}

fn plain<T, I>(c: &JoinCondition<T, I>) -> bool {
    c.left_nulls.is_none()
        && c.parent_width == 0
        && c.on_probes.is_empty()
        && matches!(
            c.output,
            JoinOutput::Matches | JoinOutput::PreserveLeft { .. }
        )
        && matches!(c.reuse, InnerReuse::Scan | InnerReuse::Materialize)
        && qualify::unconditional(c)
}
fn parts<T, I>(n: &Node<T, I>) -> Option<(&Node<T, I>, &PhysicalPlan<T, I>, &JoinCondition<T, I>)> {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(plan),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = n
    else {
        return None;
    };
    plain(condition).then_some((outer, plan, condition))
}
fn restriction<T, I>(node: &Node<T, I>, width: usize) -> Option<Arc<PhysicalExpr>> {
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = node else {
        return None;
    };
    let [predicate] = predicates.as_slice() else {
        return None;
    };
    let (_, a, b) = product::operands(predicate)?;
    let (left, right) = (a.input_slot()?.0, b.input_slot()?.0);
    let (base, lateral, c) = parts(input)?;
    if !c.lateral {
        return None;
    }
    let (unit, product, c) = parts(base)?;
    if c.lateral || !unit::constant(unit) {
        return None;
    }
    let (_, driver) = shape::projection(unit)?;
    let offset = driver.len();
    let (scan, items) = shape::projection(&product.root)?;
    if !items.iter().all(|item| match item {
        Item::Constant(..) => true,
        Item::Forward(slot) => slot.0 < width,
        _ => false,
    }) {
        return None;
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(_),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = scan
    else {
        return None;
    };
    if condition.lateral || !plain(condition) {
        return None;
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(_),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = &**outer
    else {
        return None;
    };
    if condition.lateral
        || !plain(condition)
        || condition.output != JoinOutput::Matches
        || shape::full_scan(outer).is_none()
    {
        return None;
    }
    let (bound, [Item::Forward(parameter)]) = shape::projection(&lateral.root)? else {
        return None;
    };
    let Node { kind: OperatorKind::BindOuter { input }, .. } = bound else {
        return None;
    };
    let end = offset + items.len();
    if shape::full_scan(input).is_none() || !(offset..end).contains(&parameter.0) {
        return None;
    }
    // At least one comparison operand must reject each null-extended row.
    if !((left == end && (offset..end).contains(&right))
        || (right == end && (offset..end).contains(&left)))
    {
        return None;
    }
    remap(predicate, &|i| {
        Some(if i == end { parameter.0 } else { i } - offset)
    })
}

pub(in super::super) fn apply<T, I>(root: &mut Node<T, I>, path: Path) -> Option<()> {
    let Node { kind: OperatorKind::Projection { input, .. }, .. } = root else {
        return None;
    };
    let (node, function) = match input.as_mut() {
        Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(q),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
        }, .. } if matches!(q.root, Node { kind: OperatorKind::FunctionScan { .. }, .. })
            && condition.output == JoinOutput::Matches
            && !matches!(
                condition.reuse,
                InnerReuse::Empty | InnerReuse::Filtered { .. }
            ) =>
        {
            (outer.as_mut(), Some(condition))
        }
        other => (other, None),
    };
    let test = restriction(node, path.width)?;
    // The function consumes the surviving rows of the lower loop.
    // Its former cache estimate preceded the strict restriction.
    if let Some(function) = function {
        function.reuse = InnerReuse::Scan;
    }
    let Node { kind: OperatorKind::Filter { input, .. }, .. } = std::mem::replace(node, Node::draft(OperatorKind::OneRow)) else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(mut lateral),
        mut condition,
        method,
    }, .. } = *input
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        outer: unit,
        inner: Inner::Query(mut product),
        condition: mut cross,
        ..
    }, .. } = *outer
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Projection {
        expressions: driver,
        ..
    }, .. } = *unit
    else {
        unreachable!()
    };
    let Projection::Expressions { items: ref d, .. } = driver else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Projection {
        input: mut side,
        expressions,
    }, .. } = product.root
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        outer,
        condition: independent,
        ..
    }, .. } = side.as_mut()
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        outer: first,
        inner: Inner::Table(second),
        ..
    }, .. } = std::mem::replace(outer.as_mut(), Node::draft(OperatorKind::OneRow))
    else {
        unreachable!()
    };
    // The factored join is now driven only by its own left relation.
    // Buffering the right side no longer pays for a single driver row.
    if path.single_driver {
        independent.reuse = InnerReuse::Scan;
    }
    **outer = Node::draft(OperatorKind::Scan {
        table: second,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    });
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = &mut lateral.root
    else {
        unreachable!()
    };
    let Item::Forward(slot) = &mut items[0] else {
        unreachable!()
    };
    slot.0 -= d.len();
    super::super::wrap_filter(input.as_mut(), vec![test]);
    condition.output = JoinOutput::Matches;
    condition.reuse = InnerReuse::Scan;
    product.output = RowLayout::new([product.output.columns(), lateral.output.columns()].concat());
    product.root = Node::draft(OperatorKind::Join {
        outer: Box::new(Node::draft(OperatorKind::Projection {
            input: first,
            expressions,
        })),
        inner: Inner::Query(lateral),
        condition,
        method,
    });
    cross.output = JoinOutput::Matches;
    cross.reuse = InnerReuse::Scan;
    *node = Node::draft(OperatorKind::Join {
        outer: Box::new(Node::draft(OperatorKind::Projection {
            input: side,
            expressions: driver,
        })),
        inner: Inner::Query(product),
        condition: cross,
        method: JoinMethod::NestedLoop { probe: None },
    });
    Some(())
}
