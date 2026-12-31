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

//! An underestimated eager build can exhaust the budget before the hash
//! join starts probing. Rescan in table order and send one partial state
//! per matching row to the existing final aggregate.

use super::*;
use physical_expr::InputSlot;
use physical_plan::{AggregateExpr, JoinOutput};

pub(super) fn rescan<R: StatementReader>(
    plan: &PhysicalPlan<R::Table, R::Index>,
    outer: InputSlot,
    child: &mut ColumnPull<'_, R::Error>,
    layout: &RowLayout,
    active: &mut crate::operator::nested_loop::JoinState<inner::ProbeScan<R::Error>>,
    ctx: &Context<'_, R>,
    max: NonZeroUsize,
    columns: &mut columnar::Columns<'_>,
) -> Result<(), R::Error> {
    let OperatorKind::Aggregate {
        input, expressions, ..
    } = &plan.root.kind
    else {
        return Err(Error::InvalidProgram.into());
    };
    let [AggregateExpr::GroupKey(InputSlot(0)), calls @ ..] = expressions.as_slice() else {
        return Err(Error::InvalidProgram.into());
    };
    let projection = match &input.kind {
        OperatorKind::Sort { input, .. } => input.as_ref(),
        _ => input.as_ref(),
    };
    let (table, slots) = projection.forwarded_scan().ok_or(Error::InvalidProgram)?;
    let key_slot = *slots.first().ok_or(Error::MissingInput)?;
    active.pull_with(
        child,
        layout,
        NonZeroUsize::MIN,
        Some(outer),
        None,
        |_, _| {
            ctx.reader
                .resume_scan(ctx.memory, table, None, None, ScanBounds::Full, None)
                .map(ScanRows::Visible)
                .map(inner::ProbeScan::Storage)
        },
        |rows, left, visit| {
            let inner::ProbeScan::Storage(rows) = rows else {
                return Err(Error::InvalidProgram.into());
            };
            let probe = left.value(outer.0)?.as_i64().map_err(Error::from)?;
            while let Some(row) = rows.next_row(ctx.control)? {
                let key = row.get(key_slot).ok_or(Error::MissingInput)?;
                if key.as_i64().map_err(Error::from)? != probe {
                    continue;
                }
                let partial = |slot: usize| -> Result<ScalarValue, Error> {
                    let Some(slot) = slot.checked_sub(1) else {
                        return Ok(key.clone());
                    };
                    let Some(AggregateExpr::Call(call)) = calls.get(slot) else {
                        return Err(Error::InvalidProgram);
                    };
                    // Preserve the distinction between COUNT(*) and a NULL input.
                    let argument = call
                        .unary_input()
                        .map(|input| {
                            let slot = *slots.get(input.0).ok_or(Error::MissingInput)?;
                            row.get(slot).ok_or(Error::MissingInput)
                        })
                        .transpose()?;
                    let function = call.function();
                    let state = function
                        .advance(function.initial.clone(), argument)
                        .map_err(Error::from)?;
                    function.finish(state).map_err(Error::from)
                };
                visit(crate::operator::nested_loop::Side::Partial(
                    1 + calls.len(),
                    &partial,
                ))?;
                return Ok(true);
            }
            Ok(false)
        },
        JoinOutput::Matches,
        |_| Ok(true),
        max,
        columns,
    )
}
