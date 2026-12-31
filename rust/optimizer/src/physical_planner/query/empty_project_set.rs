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

//! Prune the input of an empty ProjectSet after binding table handles.
use physical_plan::OperatorKind;
use super::PlanCatalog;
use physical_expr::{PhysicalExpr, PhysicalExprKind};
use physical_plan::{Inner, JoinMethod, JoinOutput, Operator, PrimaryKeySelection, PrimaryScan, ScanAccess};
use sql_types::Oid;

fn empty_unnest(target: &PhysicalExpr) -> bool {
    use sql_types::postgres::routines::SessionFunction;
    let arguments = match target.kind() {
        PhysicalExprKind::Call { function, arguments, .. }
            if matches!(function.row_function(), Some(SessionFunction::Unnest(_))) => arguments.as_ref(),
        PhysicalExprKind::SessionCall { function: SessionFunction::Unnest(_), arguments, .. } => arguments.as_slice(),
        _ => return false,
    };
    let [array] = arguments else { return false };
    let Some(oid) = array.result_type().builtin() else { return false };
    if !oid.is_true_array() || oid == Oid::RECORD_ARRAY || oid.array_element() != target.result_type().builtin() {
        return false;
    }
    match array.kind() {
        PhysicalExprKind::Array { inputs, .. } => inputs.is_empty(),
        // Stored arrays use canonical text. A strict unnest of NULL is empty too.
        PhysicalExprKind::Constant(value) => matches!(value.as_bytes(), Ok(None | Some(b"{}"))),
        // Explicitly typed literals still carry a conversion. Only elide a
        // text conversion if the array input routine can accept it.
        PhysicalExprKind::Convert { input } => {
            let PhysicalExprKind::Constant(value) = input.kind() else { return false };
            value.is_null()
                || matches!(input.result_type().builtin(), Some(Oid::UNKNOWN | Oid::TEXT | Oid::VARCHAR))
                    && matches!(value.as_bytes(), Ok(Some(b"{}")))
                    && sql_function::conversion::input_value(None, "{}".into(), array.result_type()).is_ok()
        }
        _ => false,
    }
}

/// Even a full scan can run row policies or virtual column expressions.
/// Require catalog approval for both sides of every Cartesian product.
fn plain_scans<C: PlanCatalog>(
    catalog: &C,
    input: &Operator<C::Table, C::Index>,
) -> Result<bool, C::Error> {
    match input {
        Operator { kind: OperatorKind::Scan { table, access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)) }, .. } => {
            catalog.can_prefilter_scan(table)
        }
        Operator { kind: OperatorKind::Join { outer, inner: Inner::Table(table), method: JoinMethod::NestedLoop { probe: None }, condition }, .. } => {
            Ok(matches!(condition.output, JoinOutput::Matches)
                && condition.left_nulls.is_none()
                && !condition.lateral
                && condition.on_probes.is_empty()
                && condition.predicates.iter().all(|predicate| {
                    matches!(predicate.kind(), PhysicalExprKind::Truth(value)
                        if matches!(value.kind(), PhysicalExprKind::Constant(_))
                            && value.result_type().builtin() == Some(Oid::BOOL))
                })
                && catalog.can_prefilter_scan(table)?
                && plain_scans(catalog, outer)?)
        }
        _ => Ok(false),
    }
}

pub(super) fn apply<C: PlanCatalog>(
    catalog: &C,
    mut root: &mut Operator<C::Table, C::Index>,
) -> Result<(), C::Error> {
    loop {
        match root {
            Operator { kind: OperatorKind::Projection { input, .. }, .. } | Operator { kind: OperatorKind::Sort { input, .. }, .. }
            | Operator { kind: OperatorKind::Distinct { input, .. }, .. } | Operator { kind: OperatorKind::Limit { input, .. }, .. } => root = input,
            Operator { kind: OperatorKind::ProjectSet { input, targets }, .. } => {
                // Every sibling set must be empty. Even the final unsuccessful
                // expansion evaluates scalar siblings, including volatile calls.
                if targets.iter().all(|target| match target.kind() {
                    PhysicalExprKind::Constant(_) => true,
                    PhysicalExprKind::Input(_) => target.result_type().builtin().is_some(),
                    _ => empty_unnest(target),
                }) && plain_scans(catalog, input)? {
                    // Keep bound outputs and validate tables without opening scans.
                    let source = std::mem::replace(input.as_mut(), Operator::draft(OperatorKind::OneRow));
                    **input = Operator::draft(OperatorKind::Limit { input: Box::new(source), count: 0, offset: 0 });
                    return Ok(());
                }
                root = input;
            }
            _ => return Ok(()),
        }
    }
}
