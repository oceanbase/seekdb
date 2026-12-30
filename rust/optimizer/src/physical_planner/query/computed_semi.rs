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

//! Pull an independent IN out of WHERE when its subject itself needs
//! scalar probes. Project the subject once per outer row, so rescanning
//! the inner table never repeats its evaluation.
use physical_plan::OperatorKind;
use super::*;
use physical_plan::{Projection, ProjectionItem, ScalarProbe, SubqueryTest};
use physical_expr::{PhysicalExpr, PhysicalExprKind as Kind};
use sql_types::Oid;
use std::sync::Arc;

pub(super) struct Estimate {
    hash: bool,
}

pub(super) fn estimate<C: PlanCatalog>(
    outer: &LogicalPlan<'_>,
    probes: &[(usize, crate::ScalarProbe<'_>)],
    catalog: &C,
) -> Result<Option<Estimate>, C::Error> {
    let LogicalPlan::Scan {
        lock: None, table, ..
    } = outer
    else {
        return Ok(None);
    };
    let Some((_, crate::ScalarProbe::Rows(last))) = probes.last() else {
        return Ok(None);
    };
    if !last.independent || last.kind != query::SubqueryKind::Array {
        return Ok(None);
    }
    let LogicalPlan::Scan {
        lock: None,
        table: rhs,
        ..
    } = &last.input
    else {
        return Ok(None);
    };
    let methods = catalog.join_methods();
    let left = catalog.estimated_rows(table)?.unwrap_or(1000.0);
    let right = catalog.estimated_rows(rhs)?.unwrap_or(1000.0);
    // For repeated keys a semi join stops after the first matching row.
    // Estimate sqrt(N) probes before a hit without column statistics.
    let hash = methods.hash && (!methods.nested_loop || left * right.sqrt() >= right);
    Ok(Some(Estimate { hash }))
}

type Node<T, I> = Operator<T, I>;
pub(super) struct Join<T> {
    table: T,
    projection: Projection,
    test: SubqueryTest,
}
impl<T> Join<T> {
    pub(super) fn apply<I>(self, root: Node<T, I>, probes: Vec<ScalarProbe<T, I>>) -> Node<T, I> {
        let input = Node::draft(OperatorKind::ScalarApply {
            outer: Box::new(root),
            probes,
        });
        let outer = Node::draft(OperatorKind::Projection {
            input: Box::new(input),
            expressions: self.projection,
        });
        Node::draft(OperatorKind::SubqueryFilter {
            outer: Box::new(outer),
            inner: Inner::Table(self.table),
            predicates: Default::default(),
            test: self.test,
        })
    }
}

fn direct_column<T, I>(node: &Node<T, I>, width: usize) -> Option<(&T, usize)> {
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = node
    else {
        return None;
    };
    let [ProjectionItem::Forward(slot)] = items.as_slice() else {
        return None;
    };
    let Node { kind: OperatorKind::BindOuter { input }, .. } = &**input else {
        return None;
    };
    let table = super::shape::full_scan(input)?;
    Some((table, slot.0.checked_sub(width)?))
}

pub(super) fn prepare<C: PlanCatalog>(
    catalog: &C,
    cost: Estimate,
    width: usize,
    plans: &mut Vec<ScalarProbe<C::Table, C::Index>>,
    predicate: &PhysicalExpr,
) -> Result<Option<Join<C::Table>>, C::Error> {
    let Kind::Truth(term) = predicate.kind() else {
        return Ok(None);
    };
    let Kind::ArrayAccess {
        array,
        key,
        membership: true,
        ..
    } = term.kind()
    else {
        return Ok(None);
    };
    let Some(last) = plans.last() else {
        return Ok(None);
    };
    let Some((_, inner)) = direct_column(&last.input, width) else {
        return Ok(None);
    };
    let integer = |oid| matches!(oid, Oid::INT2 | Oid::INT4 | Oid::INT8);
    let Some(ty) = array.result_type().oid().array_element() else {
        return Ok(None);
    };
    if !integer(ty)
        || !integer(key.result_type().oid())
        || !last.fixed_for_scan()
        || array.input_slot() != Some(InputSlot(width + plans.len() - 1))
    {
        return Ok(None);
    }
    let mut safe = true;
    key.visit_inputs(&mut |slot| safe &= slot.0 < width + plans.len() - 1);
    if !safe {
        return Ok(None);
    }
    if let Kind::Case {
        selector: None,
        arms,
        ..
    } = key.kind()
    {
        for (condition, _) in arms {
            let Kind::Truth(test) = condition.kind() else {
                continue;
            };
            let Kind::ArrayAccess {
                array,
                membership: true,
                ..
            } = test.kind()
            else {
                continue;
            };
            let Some(slot) = array.input_slot() else {
                continue;
            };
            let Some(i) = slot.0.checked_sub(width) else {
                continue;
            };
            let Some(probe) = plans.get_mut(i) else {
                continue;
            };
            let mut uses = 0;
            key.visit_inputs(&mut |s| uses += usize::from(s == slot));
            if uses != 1 || !probe.fixed_for_scan() {
                continue;
            }
            let Some((table, column)) = direct_column(&probe.input, width) else {
                continue;
            };
            let Some(index) = catalog.positive_key_index(table, column)? else {
                continue;
            };
            // CASE WHEN takes the same arm for FALSE and UNKNOWN. A
            // compact unique index may therefore omit its NULL entries.
            let Node { kind: OperatorKind::Projection { input, .. }, .. } = &mut probe.input else {
                continue;
            };
            let Node { kind: OperatorKind::BindOuter { input }, .. } = input.as_mut() else {
                continue;
            };
            let Node { kind: OperatorKind::Scan { access, .. }, .. } = input.as_mut() else {
                continue;
            };
            *access = ScanAccess::Secondary {
                index,
                key: physical_plan::IndexSearch::Tuple(physical_plan::TupleSearch {
                    heap: None,
                    comparison: sql_types::postgres::Comparison::Eq,
                    bound: Vec::new(),
                    bitmap: false,
                }),
            };
        }
    }
    let mut items: Vec<_> = (0..width)
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    items.push(ProjectionItem::Compute {
        expr: Arc::clone(key),
        result_type: key.result_type().clone(),
    });
    let comparison = PhysicalExpr::try_new(
        Kind::NativeCompare(
            sql_types::postgres::Comparison::Eq,
            None,
            PhysicalExpr::input(InputSlot(width), key.result_type().clone()),
            PhysicalExpr::input(InputSlot(width + 1 + inner), ty.sql_type()),
        ),
        Oid::BOOL.sql_type(),
    )
    .map_err(|_| Unsupported)?;
    let membership = cost.hash.then_some((InputSlot(width), InputSlot(inner)));
    let test = SubqueryTest::Quantified {
        comparison,
        any: true,
        text: None,
        floating: None,
        pair: None,
        membership,
    };
    let Node { kind: OperatorKind::Projection { input, .. }, .. } = plans.pop().ok_or(Unsupported)?.input else {
        return Err(Unsupported.into());
    };
    let Node { kind: OperatorKind::BindOuter { input }, .. } = *input else {
        return Err(Unsupported.into());
    };
    let Node { kind: OperatorKind::Scan { table, .. }, .. } = *input else {
        return Err(Unsupported.into());
    };
    Ok(Some(Join {
        table,
        projection: Projection::from_items(items, 0),
        test,
    }))
}

/// EXISTS over a table filtered by a nested array probe. BindOuter already
/// put the parent before the local row, the same layout used by JOIN ON.
/// Buffer only the table. The dependent probe remains lazy per candidate.
pub(super) fn nested<T, I>(
    plans: &mut Vec<ScalarProbe<T, I>>,
) -> Option<(T, physical_plan::JoinCondition<T, I>)> {
    use physical_plan::{InnerReuse, JoinCondition, JoinOutput, ProbeKind};
    let [ScalarProbe { input, kind: ProbeKind::Exists(_), scope: physical_plan::ProbeScope::Row }] = &mut plans[..]
        else { return None };
    let Node { kind: OperatorKind::Projection { input, expressions: Projection::Expressions { items, .. } }, .. } = input
        else { return None };
    if !matches!(items.as_slice(), [ProjectionItem::Constant(..)]) { return None; }
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = input.as_mut() else { return None };
    let [test] = predicates.as_slice() else { return None };
    let Kind::Truth(test) = test.kind() else { return None };
    let Kind::ArrayAccess { membership: true, array, .. } = test.kind() else { return None };
    array.input_slot()?;
    let Node { kind: OperatorKind::ScalarApply { outer, probes }, .. } = input.as_mut() else { return None };
    if !matches!(probes.as_slice(), [ScalarProbe { kind: ProbeKind::Array { .. }, .. }]) { return None; }
    let Node { kind: OperatorKind::BindOuter { input }, .. } = outer.as_mut() else { return None };
    super::shape::full_scan(input)?;
    let Node { kind: OperatorKind::Scan { table, .. }, .. } = std::mem::replace(input.as_mut(), Node::draft(OperatorKind::OneRow)) else { unreachable!() };
    Some((table, JoinCondition {
        reuse: InnerReuse::Materialize, on_probes: std::mem::take(probes),
        lateral: false, parent_width: 0, predicates: std::mem::take(predicates),
        output: JoinOutput::Semi, left_nulls: None,
    }))
}
