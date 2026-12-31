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

//! A projection keeps its unread input and completed guest outputs
//! together. A short SQL payload batch must never replay a guest call.
use super::{Context, StatementReader, columnar::SCAN_BYTES};
use crate::operator::projection::ProjectionExt;
use column_batch::{BatchError, ColumnWriter, DataChunk, Vector};
use physical_expr::{Error, ExpressionWorkspace};
use physical_plan::{Projection, ProjectionItem, validate_projection_result};
use sql_types::RowLayout;

pub(super) struct Project {
    pub(super) input: DataChunk,
    workspace: ExpressionWorkspace,
    independent: bool,
    expanding: bool,
    aliases: Vec<Option<usize>>,
    completed: Vec<Option<Vector>>,
    ordered_bytes: usize,
}

impl Project {
    pub(super) fn new(projection: &Projection) -> Box<Self> {
        let mut state = Box::new(Self {
            input: DataChunk::default(),
            workspace: projection.workspace(),
            independent: false,
            expanding: false,
            aliases: Vec::new(),
            completed: Vec::new(),
            ordered_bytes: 0,
        });
        let Projection::Expressions { items, .. } = projection else {
            return state;
        };
        state.independent = items.iter().all(|item| match item {
            ProjectionItem::Compute { expr, result_type } => {
                expr.result_type() == result_type && expr.independent()
            }
            _ => true,
        });
        let computations = || {
            items.iter().filter_map(|item| match item {
                ProjectionItem::Compute { expr, .. } => Some(expr.as_ref()),
                _ => None,
            })
        };

        state.expanding = computations().any(|expr| !expr.calls_wasm() && expr.produces_payload());
        let mut owners = std::collections::HashMap::new();
        for (slot, item) in items.iter().enumerate() {
            // Only identical immutable roots with the same declaration
            // can share an output column.
            let alias = match item {
                ProjectionItem::Compute { expr, result_type } => {
                    expr.projection_slot().and_then(|key| {
                        let owner = *owners
                            .entry((key, expr.result_type(), result_type))
                            .or_insert(slot);
                        (owner != slot).then_some(owner)
                    })
                }
                _ => None,
            };
            state.aliases.push(alias);
        }
        state
    }

    pub(super) fn deliver<R: StatementReader>(
        &mut self,
        projection: &Projection,
        output_layout: &RowLayout,
        ctx: &Context<'_, R>,
        max: usize,
        output: &mut DataChunk,
    ) -> Result<(), Error> {
        self.evaluate(projection, output_layout, ctx, max, output)?;
        let consumed = output.logical_len();
        if consumed == self.input.logical_len() {
            self.input.clear();
            self.completed.clear();
            self.ordered_bytes = 0;
        } else {
            let tail = self.input.rows().window(
                self.input.physical_len(),
                consumed..self.input.logical_len(),
            )?;
            self.input.select(tail)?;
        }
        Ok(())
    }

    fn evaluate<R: StatementReader>(
        &mut self,
        projection: &Projection,
        output_layout: &RowLayout,
        ctx: &Context<'_, R>,
        max: usize,
        output: &mut DataChunk,
    ) -> Result<(), Error> {
        let input = &self.input;
        let workspace = &self.workspace;
        let aliases = &self.aliases;
        let eval = ctx.eval;
        let params = ctx.inputs.parameters;
        let cache = ctx.inputs.cache;
        let physical_len = input.physical_len();
        let rows = input.rows().clone();
        let Projection::Expressions { items, .. } = projection else {
            output.replace(
                output_layout,
                physical_len,
                input.columns().iter().take(output_layout.len()).cloned(),
                rows,
            )?;
            return Ok(());
        };

        // For a single physical position, evaluating each target in order
        // already yields the final vector, even for volatile calls.
        let singleton = physical_len == 1
            && items.iter().all(|item| match item {
                ProjectionItem::Compute { expr, result_type } => expr.result_type() == result_type,
                _ => true,
            });
        if singleton
            || self.independent
                && (!self.expanding || (input.logical_len() == 1 && self.completed.is_empty()))
        {
            let evaluation = workspace.batch(input, params, eval, cache)?;
            let columns = items
                .iter()
                .map(|item| match item {
                    ProjectionItem::Forward(slot) => input
                        .columns()
                        .get(slot.0)
                        .cloned()
                        .ok_or(Error::MissingInput),
                    ProjectionItem::Constant(value, _) => Ok(Vector::Constant(value.clone())),
                    ProjectionItem::Compute { expr, .. } => evaluation.evaluate(expr),
                })
                .collect::<Result<Vec<_>, Error>>()?;
            output.replace(output_layout, physical_len, columns, rows)?;
            return Ok(());
        }

        if self.independent && self.completed.is_empty() {
            let batch = workspace.batch(input, params, eval, cache)?;
            // A variable-width sibling may split delivery. Evaluate guests
            // and independent fixed-width roots once on the input domain.
            for (slot, item) in items.iter().enumerate() {
                if let ProjectionItem::Compute { expr, .. } = item {
                    if aliases[slot].is_none()
                        && (expr.calls_wasm()
                            || !expr.produces_payload() && !expr.has_expanding_operand())
                    {
                        if self.completed.is_empty() {
                            self.completed.resize(items.len(), None);
                        }
                        self.completed[slot] = Some(batch.evaluate(expr)?);
                    }
                }
            }
            if !self.completed.is_empty() {
                // A small shared result can hide a very large intermediate
                // (e.g. a comparison). Reuse completed roots up to one
                // short batch of storage, plus any array already returned
                // by a guest target. Release unrelated wide scratch.
                let retained: std::collections::HashSet<_> = self
                    .completed
                    .iter()
                    .filter_map(|column| match column {
                        Some(Vector::Array(array)) => {
                            Some(std::sync::Arc::as_ptr(array).cast::<()>())
                        }
                        _ => None,
                    })
                    .collect();
                let mut remaining = super::columnar::SCAN_BYTES;
                for (slot, (item, result)) in items.iter().zip(&mut self.completed).enumerate() {
                    if let ProjectionItem::Compute { expr, .. } = item {
                        if aliases[slot].is_none() && result.is_none() {
                            *result = batch.completed(expr).filter(|vector| match vector {
                                Vector::Array(array)
                                    if retained
                                        .contains(&std::sync::Arc::as_ptr(array).cast::<()>()) =>
                                {
                                    true
                                }
                                _ => {
                                    // Simple payloads belong to the current output
                                    // range. Keep an extra root only if rebuilding
                                    // it would also recreate an expanding operand.
                                    if !expr.has_expanding_operand() {
                                        return false;
                                    }
                                    if let Some(left) = remaining.checked_sub(vector.buffer_bytes())
                                    {
                                        remaining = left;
                                        true
                                    } else {
                                        false
                                    }
                                }
                            });
                        }
                    }
                }
            }
        }
        let pending = |slot: usize| {
            aliases[slot].is_none() && self.completed.get(slot).is_none_or(Option::is_none)
        };
        let mut writers = items
            .iter()
            .enumerate()
            .map(|(slot, item)| match item {
                ProjectionItem::Compute { result_type, .. } if pending(slot) => {
                    ColumnWriter::new(result_type, physical_len, cache).map(Some)
                }
                _ => Ok(None),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let roots: Vec<_> = items
            .iter()
            .enumerate()
            .filter_map(|(slot, item)| match item {
                ProjectionItem::Compute { expr, result_type } if pending(slot) => {
                    Some((slot, expr.as_ref(), result_type))
                }
                _ => None,
            })
            .collect();
        let mut shared = Vec::new();
        let mut count = 0;
        for index in rows.iter(physical_len).take(max) {
            eval.check_iteration(index)?;
            let mut emit = |slot: usize, source, target, vector: Vector| -> Result<(), Error> {
                let writer = writers[slot].as_mut().ok_or(Error::InvalidProgram)?;
                if source == target
                    && vector.buffer_bytes() <= ctx.control.memory_budget_bytes() / 2
                {
                    writer.append_from_at(index, &vector, 0)?;
                } else {
                    // Release an oversized temporary before growing the destination.
                    let value = vector.read(source, 0)?;
                    drop(vector);
                    if source != target {
                        validate_projection_result(&value, source, target)?;
                    }
                    writer.append_at(index, &value)?;
                }
                Ok(())
            };
            // Complete effects in target order. Release an unshared root
            // immediately and drop shared operands before copying results.
            let frame = workspace.position(input, index, params, eval, cache)?;
            for &(slot, expr, target) in &roots {
                if expr.projection_slot().is_some() {
                    shared.push((slot, expr.result_type(), target, frame.evaluate(expr)?));
                } else {
                    emit(slot, expr.result_type(), target, frame.evaluate(expr)?)?;
                }
            }
            drop(frame);
            for (slot, source, target, vector) in shared.drain(..) {
                emit(slot, source, target, vector)?;
            }
            count += 1;
            if writers
                .iter()
                .zip(items)
                .filter_map(|(writer, item)| match item {
                    ProjectionItem::Compute { expr, .. } if !expr.calls_wasm() => {
                        writer.as_ref().map(ColumnWriter::bytes_written)
                    }
                    _ => None,
                })
                .sum::<usize>()
                >= SCAN_BYTES
            {
                break;
            }
        }
        let rows = rows.window(physical_len, 0..count)?;
        let mut columns: Vec<Vector> = Vec::with_capacity(items.len());
        for (slot, ((item, writer), alias)) in items.iter().zip(writers).zip(aliases).enumerate() {
            let column = match item {
                ProjectionItem::Forward(slot) => input
                    .columns()
                    .get(slot.0)
                    .cloned()
                    .ok_or(Error::MissingInput)?,
                ProjectionItem::Constant(value, _) => Vector::Constant(value.clone()),
                ProjectionItem::Compute { expr, .. } => match *alias {
                    Some(owner) => columns[owner].clone(),
                    None => {
                        if let Some(writer) = writer {
                            if expr.calls_wasm() {
                                // Ordered calls run once per position. Splitting a
                                // sibling output cannot reset their batch allowance.
                                ctx.control
                                    .account_bytes(&mut self.ordered_bytes, writer.bytes_written())
                                    .map_err(|_| BatchError::MemoryLimit)?;
                            }
                            writer.seal()?
                        } else {
                            self.completed
                                .get(slot)
                                .and_then(Option::as_ref)
                                .ok_or(Error::InvalidProgram)?
                                .clone()
                        }
                    }
                },
            };
            columns.push(column);
        }
        output.replace(output_layout, physical_len, columns, rows)?;
        Ok(())
    }
}
