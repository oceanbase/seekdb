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

//! A parameter-only gate on an inner product can run once at its driver.
//! Flatten the product only if no gate crosses a null-extending boundary.
use super::*;
use qualify::unconditional;

fn parameter(test: &Arc<PhysicalExpr>, width: usize) -> Option<Arc<PhysicalExpr>> {
    product::operands(test)?;
    let mut bound = false;
    let kind = test
        .try_map_children(|child| match child.kind() {
            Kind::OuterInput(i) if i.0 < width => {
                bound = true;
                Ok(PhysicalExpr::input(*i, child.result_type().clone()))
            }
            Kind::Constant(_) => Ok(child),
            _ => Err(()),
        })
        .ok()?;
    if !bound {
        return None;
    }
    PhysicalExpr::try_new(kind, test.result_type().clone()).ok()
}

fn inspect<T, I>(
    node: &Node<T, I>,
    width: usize,
    tests: &mut Vec<Arc<PhysicalExpr>>,
) -> Option<()> {
    match node {
        Node::Scan {
            access:
                physical_plan::ScanAccess::Table(super::super::PrimaryScan::Serial(
                    super::super::PrimaryKeySelection::Full,
                )),
            ..
        } => Some(()),
        Node::Filter { input, predicates } => {
            for p in predicates {
                tests.push(parameter(p, width)?);
            }
            inspect(input, width, tests)
        }
        Node::Join {
            outer,
            inner,
            condition: c,
            method: JoinMethod::NestedLoop { probe: None },
        } if !c.lateral
            && c.on_probes.is_empty()
            && c.left_nulls.is_none()
            && matches!(
                c.output,
                JoinOutput::PreserveLeft { .. } | JoinOutput::Matches
            )
            && unconditional(c)
            && matches!(c.reuse, InnerReuse::Scan | InnerReuse::Materialize) =>
        {
            inspect(outer, width, tests)?;
            match inner {
                Inner::Table(_) => Some(()),
                Inner::Query(branch) if c.output == JoinOutput::Matches => {
                    inspect(&branch.root, width, tests)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

// Each join introduces the leftmost scan of its right input. Inner
// products can associate to the left without changing physical slots.
fn collect<T, I>(
    node: Node<T, I>,
    prefix: JoinCondition<T, I>,
    steps: &mut Vec<(T, JoinCondition<T, I>)>,
) {
    match node {
        Node::Scan { table, .. } => steps.push((table, prefix)),
        Node::Filter { input, .. } => collect(*input, prefix, steps),
        Node::Join {
            outer,
            inner,
            condition,
            ..
        } => {
            collect(*outer, prefix, steps);
            match inner {
                Inner::Table(table) => steps.push((table, condition)),
                Inner::Query(branch) => collect(branch.root, condition, steps),
            }
        }
        _ => unreachable!(),
    }
}

pub(in super::super) fn flatten<T, I>(root: &mut Node<T, I>, slots: &[Vec<u64>]) -> Option<()> {
    let [driver, output] = slots else { return None };
    let Node::Join {
        outer,
        inner: Inner::Query(plan),
        condition: c,
        method: JoinMethod::NestedLoop { probe: None },
    } = root
    else {
        return None;
    };
    if !c.lateral
        || c.output != JoinOutput::Matches
        || !c.on_probes.is_empty()
        || c.parent_width != 0
        || c.left_nulls.is_some()
        || !c.predicates.is_empty()
        || !matches!(**outer, Node::Scan { .. })
    {
        return None;
    }
    let Node::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    } = &plan.root
    else {
        return None;
    };
    let Node::BindOuter { input } = input.as_ref() else {
        return None;
    };
    if items.len() != output.len() || !items.iter().all(|item| matches!(item, Item::Forward(_))) {
        return None;
    }
    let width = driver.len();
    let mut predicates = Vec::new();
    inspect(input, width, &mut predicates)?;
    if predicates.is_empty() {
        return None;
    }
    let Node::Join {
        outer,
        inner: Inner::Query(plan),
        condition,
        ..
    } = std::mem::replace(root, Node::OneRow)
    else {
        unreachable!()
    };
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    } = plan.root
    else {
        unreachable!()
    };
    let Node::BindOuter { input } = *input else {
        unreachable!()
    };
    let mut steps = Vec::new();
    collect(*input, condition, &mut steps);
    let mut source = Node::Filter {
        input: outer,
        predicates: physical_expr::ExpressionGroup::predicates(predicates),
    };
    for (i, (table, mut condition)) in steps.into_iter().enumerate() {
        condition.lateral = false;
        condition.parent_width = 0;
        condition.predicates = Default::default();
        condition.reuse = if i == 0 {
            InnerReuse::Scan
        } else {
            InnerReuse::Materialize
        };
        source = Node::Join {
            outer: Box::new(source),
            inner: Inner::Table(table),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
        };
    }
    *root = Node::Projection {
        input: Box::new(source),
        expressions: Projection::from_items(
            (0..width)
                .map(|i| Item::Forward(InputSlot(i)))
                .chain(items)
                .collect(),
            0,
        ),
    };
    Some(())
}

/// A scalar comparison of bound integers can gate the scan if it is a
/// mandatory conjunct. Leave short-circuit expressions and references
/// to any local slot in the ordinary lazy probe path.
pub(in super::super) fn startup<T, I>(
    node: &mut Node<T, I>,
    prefix: usize,
    slots: &[Vec<u64>],
    tests: &mut Vec<Arc<PhysicalExpr>>,
) -> Option<()> {
    use physical_plan::ProbeKind;
    let [local] = slots else { return None };
    let Node::ScalarApply { outer, probes } = node else {
        return None;
    };
    if !matches!(outer.as_ref(),Node::BindOuter{input} if matches!(**input,Node::Scan{..})) {
        return None;
    }
    let end = prefix + local.len();
    let (at, index) = tests.iter().enumerate().find_map(|(at, p)| {
        let Kind::Truth(e) = p.kind() else {
            return None;
        };
        Some((at, e.input_slot()?.0.checked_sub(end)?))
    })?;
    let probe = probes.get_mut(index)?;
    if !probe.fixed_for_scan() || !matches!(probe.kind, ProbeKind::Scalar(_)) {
        return None;
    }
    let Node::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    } = &probe.input
    else {
        return None;
    };
    if !matches!(input.as_ref(),Node::BindOuter{input} if matches!(**input,Node::OneRow)) {
        return None;
    }
    let [Item::Compute { expr, .. }] = items.as_slice() else {
        return None;
    };
    let (_, a, b) = product::operands(expr)?;
    if ![a, b].iter().all(|e| {
        matches!(e.kind(), Kind::Constant(_)) || e.input_slot().is_some_and(|s| s.0 < prefix)
    }) {
        return None;
    }
    probe.kind = ProbeKind::StartupFilter;
    tests.remove(at);
    Some(())
}
