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
    child: &mut Pull<'_, R::Error>,
    reader: &R,
    control: ExecContext<'_>,
    functions: &sql_function::FunctionContext<'_>,
    memory: &MemoryBudget,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    let Operator::Aggregate { input, expressions, .. } = &plan.root else {
        return Err(Error::InvalidProgram.into());
    };
    let [AggregateExpr::GroupKey(InputSlot(0)), calls @ ..] = expressions.as_slice() else {
        return Err(Error::InvalidProgram.into());
    };
    let projection = match input.as_ref() {
        Operator::Sort { input, .. } => input.as_ref(),
        node => node,
    };
    let (table, slots) = projection.forwarded_scan().ok_or(Error::InvalidProgram)?;
    let slots = slots.as_slice();
    let key_slot = *slots.first().ok_or(Error::MissingInput)?;
    let storage = reader.prepare(table)?;
    let layout = R::layout(&storage);
    let key_type = &layout.column(key_slot).ok_or(Error::MissingInput)?.sql_type;
    crate::operator::nested_loop::join_where(
        child,
        None,
        None,
        |left, _| {
            let probe = left.get(outer.0).ok_or(Error::MissingInput)?.as_i64().map_err(Error::from)?;
            let mut cursor = reader.scan(&storage, ScanBounds::Full)?;
            Ok(Scan(move || loop {
                control.check()?;
                let Some(probe) = probe else { return Ok(None) };
                let Some(row) = cursor.advance()? else { return Ok(None) };
                let key = row.value(key_slot, key_type).map_err(Error::from)?;
                if key.as_i64().map_err(Error::from)? != Some(probe) {
                    continue;
                }
                let mut partial = Vec::with_capacity(1 + calls.len());
                partial.push(key.into_owned());
                for expression in calls {
                    let AggregateExpr::Call(call) = expression else {
                        return Err(Error::InvalidProgram.into());
                    };
                    // COUNT(*) has no slot. A NULL argument to COUNT(column)
                    // must reach the strict transition as a SQL NULL.
                    let argument = call.unary_input().map(|input| {
                        let slot = *slots.get(input.0).ok_or(Error::MissingInput)?;
                        let column = layout.column(slot).ok_or(Error::MissingInput)?;
                        Ok::<_, Error>(row.value(slot, &column.sql_type)?.into_owned())
                    }).transpose()?;
                    let function = call.function();
                    let mut state = function.initial.clone();
                    function.advance_inputs(&mut state, argument.as_ref(), None, functions)
                        .map_err(Error::from)?;
                    partial.push(function.finish(state).map_err(Error::from)?);
                }
                return Ok(Some(partial));
            }))
        },
        memory,
        run,
        JoinOutput::Matches,
        |_| Ok(true),
    )
}
