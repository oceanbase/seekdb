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
    active: &mut crate::operator::nested_loop::JoinState<ScanRows<R::Error>>,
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
        Some(outer),
        None,
        |_, _| {
            ctx.reader
                .resume_scan(ctx.memory, table, None, None, ScanBounds::Full, None)
                .map(ScanRows::Visible)
        },
        |rows, left| {
            let probe = left
                .get(outer.0)
                .ok_or(Error::MissingInput)?
                .as_i64()
                .map_err(Error::from)?;
            while let Some(row) = rows.next_row(ctx.control)? {
                let key = row.get(key_slot).ok_or(Error::MissingInput)?;
                if key.as_i64().map_err(Error::from)? != probe {
                    continue;
                }
                let mut partial = Vec::with_capacity(1 + calls.len());
                partial.push(key.clone());
                for expression in calls {
                    let AggregateExpr::Call(call) = expression else {
                        return Err(Error::InvalidProgram.into());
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
                    partial.push(function.finish(state).map_err(Error::from)?);
                }
                return Ok(Some(partial));
            }
            Ok(None)
        },
        JoinOutput::Matches,
        |_| Ok(true),
        max,
        columns,
    )
}
