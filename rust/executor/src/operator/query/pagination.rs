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

//! OFFSET, LIMIT and peer continuation share the same cursor. The only
//! retained values are the final sort keys of the bounded prefix.
use super::{
    batch::{ColumnPull, PullResult},
    row_bytes, Context, Error, Operator, OperatorKind, StatementReader,
};
use crate::operator::{memory::Reservation, MemoryLimit};
use column_batch::DataChunk;
use physical_expr::{compare_for_ordering, ColumnEvaluation};
use physical_plan::{BoundSortKey, SortKey};
use std::num::NonZeroUsize;
use values::{NullOrder, ScalarValue};

pub(super) struct Page {
    skip: u64,
    remaining: u64,
    boundary: Option<(Vec<ScalarValue>, Reservation)>,
}

fn key_value(
    input: &DataChunk,
    position: usize,
    key: &BoundSortKey<'_>,
) -> Result<ScalarValue, Error> {
    let column = input
        .columns()
        .get(key.key.slot.0)
        .ok_or(Error::MissingInput)?;
    Ok(column.read(key.declaration, position)?)
}

fn is_peer(
    input: &DataChunk,
    position: usize,
    previous: &[ScalarValue],
    keys: &[BoundSortKey<'_>],
) -> Result<bool, Error> {
    for (value, key) in previous.iter().zip(keys) {
        let next = key_value(input, position, key)?;
        let order = compare_for_ordering(
            value.view(key.declaration)?,
            next.view(key.declaration)?,
            NullOrder::First,
        )?;
        if !order.is_eq() {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Page {
    pub(super) fn open<R: StatementReader>(
        node: &Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
    ) -> Result<Self, R::Error> {
        let (input, skip, remaining) = match &node.kind {
            OperatorKind::Limit {
                input,
                offset,
                count,
            } => (input, *offset, *count),
            OperatorKind::Page {
                input,
                count,
                offset,
                ..
            } => {
                let params = ctx.inputs.parameters;
                let eval = ctx.eval;
                use physical_plan::RowBound;
                use sql_error::SqlState;
                // Bounds run once when the page opens, before any row is read or locked.
                let resolve = |bound: &RowBound, default, state, message| -> Result<u64, Error> {
                    let value = match bound {
                        RowBound::Constant(n) => return Ok(*n),
                        RowBound::Parameter(slot) => {
                            params.get(*slot).ok_or(Error::MissingInput)?.as_i64()?
                        }
                        RowBound::Expression(expr) => {
                            let outer = eval.outer.unwrap_or_default();
                            let value = ColumnEvaluation::borrowed(&|slot, _| outer.value(slot.0), params, eval)
                                .value(expr)?;
                            value.as_i64()?
                        }
                    };
                    match value {
                        None => Ok(default),
                        Some(n) => u64::try_from(n).map_err(|_| {
                            Error::Function(Box::new(sql_error::Diagnostic::error(state, message)))
                        }),
                    }
                };
                let skip = resolve(
                    offset.as_ref().unwrap_or(&RowBound::Constant(0)),
                    0,
                    SqlState::INVALID_ROW_COUNT_IN_RESULT_OFFSET_CLAUSE,
                    "OFFSET must not be negative",
                )?;
                let remaining = resolve(
                    count,
                    u64::MAX,
                    SqlState::INVALID_ROW_COUNT_IN_LIMIT_CLAUSE,
                    "LIMIT must not be negative",
                )?;

                (input, skip, remaining)
            }
            _ => return Err(Error::InvalidProgram.into()),
        };
        if remaining == 0 {
            super::validate_tables(input, ctx.reader)?;
        }
        Ok(Self {
            skip,
            remaining,
            boundary: None,
        })
    }

    pub(super) fn done(&self) -> bool {
        self.remaining == 0 && self.boundary.is_none()
    }

    pub(super) fn bound(&self) -> Option<usize> {
        self.remaining
            .checked_add(self.skip)
            .and_then(|n| n.try_into().ok())
    }

    pub(super) fn pull<R: StatementReader>(
        &mut self,
        node: &Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        max: NonZeroUsize,
        output: &mut DataChunk,
        child: &mut ColumnPull<'_, R::Error>,
    ) -> Result<bool, R::Error>
    where
        R::Error: From<MemoryLimit>,
    {
        let ties = match &node.kind {
            OperatorKind::Page { ties, .. } => ties.as_ref(),
            _ => None,
        };
        if let Some((keys, _)) = &self.boundary {
            // Stop at the first non-peer, without evaluating or locking
            // later candidates.
            if child(NonZeroUsize::MIN, output)? == PullResult::End {
                return Ok(false);
            }
            let (layout, order) = ties.ok_or(Error::InvalidProgram)?;
            let bound = SortKey::bind_all(order, layout)?;
            let position = output
                .rows()
                .position(0, output.physical_len())
                .ok_or(Error::InvalidRow)?;
            if output.columns().len() != layout.len() {
                return Err(Error::InvalidRow.into());
            }
            return Ok(is_peer(output, position, keys, &bound)?);
        }
        if self.done() {
            return Ok(false);
        }
        let request =
            |n| NonZeroUsize::new(max.get().min(usize::try_from(n).unwrap_or(usize::MAX))).unwrap();
        // Skipped rows never reach the caller. Read a batch at a time,
        // bounded by the remaining offset even for FETCH 1.
        if self.skip != 0 {
            let child_plan = node.unary_input().ok_or(Error::InvalidProgram)?;
            let skip_limit = super::inner::probe_request(
                child_plan, NonZeroUsize::new(column_batch::MAX_ROWS).unwrap(),
            );
            while self.skip != 0 {
                let size = NonZeroUsize::new(self.skip.min(skip_limit.get() as u64) as usize).unwrap();
                if child(size, output)? == PullResult::End {
                    return Ok(false);
                }
                self.skip -= output.logical_len() as u64;
            }
        }
        if child(request(self.remaining), output)? == PullResult::End {
            return Ok(false);
        }
        self.remaining -= output.logical_len() as u64;
        if let Some((layout, order)) = ties.filter(|_| self.remaining == 0) {
            let last = output
                .rows()
                .iter(output.physical_len())
                .last()
                .ok_or(Error::InvalidRow)?;
            let keys = SortKey::bind_all(order, layout)?
                .iter()
                .map(|key| key_value(output, last, key))
                .collect::<Result<Vec<_>, _>>()?;
            let mut charge = ctx.memory.reserve();
            charge.grow(row_bytes(&keys))?;
            self.boundary = Some((keys, charge));
        }
        Ok(true)
    }
}
