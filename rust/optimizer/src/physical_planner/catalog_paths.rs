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

//! Restrict catalog nested loops through transparent name projections.
//! Keep the original qualifications as residual checks on the joined row.
use physical_plan::OperatorKind;
use super::PlanCatalog;
use physical_plan::{
    HeapFetch, IndexNestedLoopJoin, IndexProbe, IndexSearch, Inner, JoinMethod, JoinOutput,
    Operator as Node, PrimaryKeySelection, PrimaryScan, Projection, ProjectionItem, ScanAccess,
    TupleSearch,
};

use physical_expr::{PhysicalExpr, PhysicalExprKind as Kind};
use values::ScalarValue;
use sql_types::postgres::{builtins::procedure, routines::SessionFunction, Oid};

pub enum CatalogKey {
    NamePrefix,
    PackedColumn,
}

fn argument(item: &ProjectionItem) -> Option<usize> {
    match item {
        ProjectionItem::Forward(slot) => Some(slot.0),
        ProjectionItem::Compute { expr, .. } => {
            let Kind::SessionCall {
                function: SessionFunction::DomainInput(oid, _),
                arguments,
                ..
            } = expr.kind()
            else {
                return None;
            };
            let [value] = arguments.as_slice() else {
                return None;
            };
            // Only bootstrap text domains with an unchanged, unconstrained
            // base are transparent. A user domain may run arbitrary checks.
            if *oid >= Oid::FIRST_USER || expr.result_type().base_type() != value.result_type() {
                return None;
            }
            Some(value.input_slot()?.0)
        }
        _ => None,
    }
}

fn projected<T, I>(mut node: &Node<T, I>, mut slot: usize) -> Option<(&T, usize)> {
    loop {
        match node {
            Node { kind: OperatorKind::Projection { input, expressions }, .. } => {
                match expressions {
                    Projection::Prefix(n) if slot < *n => {}
                    Projection::Expressions { items, .. }
                        if items.iter().all(|i| argument(i).is_some()) =>
                    {
                        slot = argument(items.get(slot)?)?;
                    }
                    _ => return None,
                }
                node = input;
            }
            Node { kind: OperatorKind::Scan {
                table,
                access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
            }, .. } => return Some((table, slot)),
            _ => return None,
        }
    }
}

fn equality(expr: &PhysicalExpr) -> Option<(Oid, &PhysicalExpr, &PhysicalExpr)> {
    let Kind::Call {
        function,
        arguments,
        ..
    } = expr.kind()
    else {
        return None;
    };
    let [left, right] = arguments.as_ref() else {
        return None;
    };
    Some((function.oid(), left, right))
}

fn constant(expr: &PhysicalExpr) -> Option<(Oid, usize, &ScalarValue)> {
    let (op, x, y) = equality(expr)?;
    let (input, v) = if let Kind::Constant(v) = x.kind() {
        (y, v)
    } else if let Kind::Constant(v) = y.kind() {
        (x, v)
    } else {
        return None;
    };
    Some((op, input.input_slot()?.0, v))
}

pub(super) fn restrict<C: PlanCatalog>(
    catalog: &C,
    mut root: &mut Node<C::Table, C::Index>,
) -> Result<(), C::Error> {
    while let Node { kind: OperatorKind::Projection { input, .. }, .. } = root {
        root = input;
    }
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = root else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(table),
        condition,
        // A preserving merge retains the same ON qualification. The
        // strict name filter and both physical keys below must still
        // justify replacing the join with a parameterized index loop.
        method: JoinMethod::NestedLoop { probe: None } | JoinMethod::Merge { .. },
    }, .. } = input.as_mut()
    else {
        return Ok(());
    };
    if !matches!(condition.output, JoinOutput::Matches)
        || condition.lateral
        || condition.parent_width != 0
        || !condition.on_probes.is_empty()
    {
        return Ok(());
    }
    let Some(width) = condition.left_nulls else {
        return Ok(());
    };
    let [test] = condition.predicates.as_slice() else {
        return Ok(());
    };
    let Some((procedure::OIDEQ, left, right)) = equality(test) else {
        return Ok(());
    };
    let (Some(l), Some(r)) = (left.input_slot(), right.input_slot()) else {
        return Ok(());
    };
    let (slot, inner_slot) = if l.0 < width { (l, r.0) } else { (r, l.0) };
    if slot.0 >= width || inner_slot < width {
        return Ok(());
    }
    let Some((position, name, value)) = predicates.iter().enumerate().find_map(|(position, p)| {
        let (procedure::NAMEEQ, slot, value) = constant(p)? else {
            return None;
        };
        (slot < width && !value.is_null()).then_some((position, slot, value))
    }) else {
        return Ok(());
    };
    let Some((source, key)) = projected(outer, name) else {
        return Ok(());
    };
    let Some(index) = catalog.catalog_index(source, CatalogKey::NamePrefix, &[key])? else {
        return Ok(());
    };
    let Some((second, n)) = predicates.iter().find_map(|p| {
        let (procedure::INT2EQ | procedure::INT24EQ | procedure::INT42EQ, slot, v) = constant(p)?
        else {
            return None;
        };
        Some((
            slot.checked_sub(width)?,
            i16::try_from(v.as_i64().ok()??).ok()?,
        ))
    }) else {
        return Ok(());
    };
    let Some(probe) = catalog.catalog_index(
        table,
        CatalogKey::PackedColumn,
        &[inner_slot - width, second],
    )?
    else {
        return Ok(());
    };
    let mut source = outer.as_mut();
    while let Node { kind: OperatorKind::Projection { input, .. }, .. } = source {
        source = input;
    }
    let Node { kind: OperatorKind::Scan { access, .. }, .. } = source else {
        return Ok(());
    };
    *access = ScanAccess::Secondary {
        index,
        key: IndexSearch::Tuple(TupleSearch {
            bound: vec![value.clone()],
            comparison: sql_types::postgres::Comparison::Eq,
            heap: Some(HeapFetch::NamePrefix(position)),
            bitmap: false,
        }),
    };
    // The strict equality above rejects every null-extended left row.
    // Thus an index loop starting with the name lookup is equivalent.
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(table),
        mut condition,
        ..
    }, .. } = std::mem::replace(input.as_mut(), Node::draft(OperatorKind::OneRow))
    else {
        unreachable!()
    };
    condition.left_nulls = None;
    **input = Node::draft(OperatorKind::IndexNestedLoopJoin(IndexNestedLoopJoin {
        outer,
        inner: IndexProbe {
            table,
            index: probe,
        },
        outer_slot: slot,
        condition,
        suffix: Some(n),
    }));
    Ok(())
}
