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

//! INSTEAD OF receives a view tuple. Only the SQL run by the
//! trigger function can turn that tuple into stored rows.
mod join;
pub(crate) use join::JoinMetrics;
use super::{Access, Target, Writer};
use crate::rows::write::ReturnedRow;
use crate::write::ViewCheck;
type TriggerView = std::sync::Arc<crate::write::TriggerView>;
use catalog::TriggerEvent;
use executor::{ExecContext, ScanBounds, StatementWriter};
use values::{Row, ScalarValue};

pub(in crate::session) struct ViewRows<'a, 'tx, 'read> {
    pub terms: Option<&'a crate::write::WriteTerms>,
    pub writer: &'a mut Writer<'tx>,
    pub access: &'a Access<'read>,
    pub old: Option<&'a [ScalarValue]>,
    pub captured: &'a [ScalarValue],
    pub checks: &'a [ViewCheck],
    pub eval: physical_expr::EvalContext<'a>,
    pub control: ExecContext<'a>,
}

// The result aliases NEW on insert/update and OLD on delete. Charge
// the extra slots, but only count the payload again if it is distinct.
pub(super) fn image_bytes(values: &Vec<ScalarValue>, width: usize, versions: bool) -> usize {
    let mut bytes = values.capacity() * size_of::<ScalarValue>();
    for (slot, value) in values.iter().enumerate() {
        if versions && (width..3 * width).contains(&slot) && value.shares_payload(&values[slot % width]) {
            continue;
        }
        bytes = bytes.saturating_add(value.retained_payload_bytes());
    }
    bytes
}

impl ViewRows<'_, '_, '_> {
    fn apply(
        &mut self,
        view: &TriggerView,
        event: TriggerEvent,
        old: Option<&[ScalarValue]>,
        new: Option<&[ScalarValue]>,
        assigned: &[u64],
    ) -> error::Result<bool> {
        let writer = &mut self.writer;
        let Some(row) = writer.session.trigger_row(
            writer.tx,
            writer.statement_settings,
            Target::View(view),
            None,
            old,
            new,
            assigned,
            &mut writer.trigger_checks,
        )?
        else {
            return Ok(false);
        };
        if new.is_some() {
            for check in self.checks {
                if !check.accepts(&row, self.eval)? {
                    let mut error = sql_error::Diagnostic::error(
                        sql_error::SqlState::WITH_CHECK_OPTION_VIOLATION,
                        format!(r#"new row violates check option for view "{}""#, check.name),
                    );
                    error.detail = crate::diagnostic::failing_fields(
                        &writer.details,
                        writer.date_style,
                        &view.metadata.columns,
                        &row,
                        0..row.len(),
                        None,
                    );
                    return Err(error.into());
                }
            }
        }
        if let Some(output) = &mut writer.returned {
            let mut values = row.into_owned();
            if writer.return_images {
                let width = values.len();
                if let Some(old) = old {
                    values.extend_from_slice(old);
                } else {
                    values.resize(width * 2, ScalarValue::NULL);
                }
                if new.is_some() {
                    values.extend_from_within(..width);
                } else {
                    values.resize(width * 3, ScalarValue::NULL);
                }
            }
            values.extend_from_slice(self.captured);
            let held = writer.view_images.get_or_insert_with(|| self.access.memory.for_execution(self.control).reserve());
            held.reserve_slot(output)?;
            held.grow(image_bytes(&values, view.metadata.columns.len(), writer.return_images))?;
            output.push(ReturnedRow {
                row: Row::from_values(values),
                event,
                old_xmin: None,
                old_table: view.metadata.id,
                table: view.metadata.id,
            });
        }
        Ok(true)
    }
}

impl StatementWriter for ViewRows<'_, '_, '_> {
    type Storage = TriggerView;
    const MAX_ROW_BYTES: usize = engine::MAX_ROW_BYTES;
    type Error = error::Error;

    fn layout(view: &TriggerView) -> &sql_types::RowLayout {
        &view.layout
    }

    fn column_id(view: &TriggerView, slot: usize) -> u64 {
        view.metadata.columns[slot].id
    }

    fn next_value(&self, _: &TriggerView, _: usize) -> error::Result<ScalarValue> {
        Err(catalog::Error::InvalidCatalog.into())
    }

    fn visit_images(
        &mut self,
        view: &TriggerView,
        selection: ScanBounds,
        _sample: Option<&std::cell::Cell<executor::ImageStats>>,
        mut consume: impl FnMut(executor::WriteInput<'_>) -> error::Result<()>,
    ) -> error::Result<()> {
        if !matches!(selection, ScanBounds::Full) {
            return Err(sql_error::invalid_row());
        }
        if let Some(row) = self.old {
            return consume(executor::WriteInput::Stored(Row::from_values(row.to_vec())));
        }
        if let Some(join) = view.join.as_deref() {
            let consume = |row| consume(executor::WriteInput::Stored(row));
            if let Some(stats) = self.terms.and_then(|t| t.view_join.as_deref()) {
                return join::visit::<true>(&mut stats.borrow_mut(),
                    self.writer, join, self.control, self.eval, consume);
            }
            return join::visit::<false>(&mut JoinMetrics::default(), self.writer, join, self.control, self.eval, consume);
        }
        let stored;
        let (plan, control) = if let Some(input) = self.terms.and_then(|t| t.view_input.as_deref()) {
            let control = input.metrics.as_ref().map_or(self.control, |m| self.control.with_metrics(m));
            (input.plan.as_ref(), control)
        } else {
            let resolver = self.access.resolver()?;
            let oid = view.metadata.id;
            stored = crate::select::plan_stored(resolver, self.access, oid, resolver.view_source(oid)?)?;
            (&stored, self.control)
        };
        plan.execute(&[], self.access, control, self.eval, |mut batches| {
            let mut chunk = column_batch::DataChunk::default();
            while batches.next(std::num::NonZeroUsize::new(64).unwrap(), &mut chunk)? {
                consume(executor::WriteInput::Batch(&chunk, batches.layout()))?;
            }
            Ok(())
        })
    }

    fn image_budget(&self) -> Option<&executor::MemoryBudget> { Some(self.access.memory) }

    fn image_stats(&self) -> Option<&std::cell::Cell<executor::ImageStats>> {
        self.terms.map(|t| &t.images)
    }

    fn finish_insert(&mut self, inputs: usize) {
        if let Some(terms) = self.terms {
            terms.finish_insert(inputs);
        }
    }

    fn insert(&mut self, view: &TriggerView, row: &[ScalarValue], _: bool) -> error::Result<bool> {
        self.apply(view, TriggerEvent::Insert, None, Some(row), &[])
    }

    fn delete(&mut self, view: &TriggerView, row: &[ScalarValue]) -> error::Result<bool> {
        self.apply(view, TriggerEvent::Delete, Some(row), None, &[])
    }

    fn update(
        &mut self,
        view: &TriggerView,
        old: &[ScalarValue],
        new: &[ScalarValue],
        columns: &[u64],
    ) -> error::Result<bool> {
        self.apply(view, TriggerEvent::Update, Some(old), Some(new), columns)
    }
}

impl super::WritePlan {
    pub(super) fn apply_view(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        view: &TriggerView,
        parameters: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        control: ExecContext<'_>,
        input_batch: executor::WriteBatch<'_>,
        terms: Option<&crate::write::WriteTerms>,
    ) -> error::Result<(u64, u64)> {
        let (input, old) =
            if self.source.is_some() && !matches!(self.target.kind, crate::WriteKind::Insert) {
                let width = view.metadata.columns.len();
                let split = parameters
                    .len()
                    .checked_sub(width)
                    .ok_or_else(sql_error::invalid_row)?;
                let (params, image) = parameters.split_at(split);
                (params, Some(image))
            } else {
                (parameters, None)
            };
        let width = self
            .returning
            .as_ref()
            .map_or(0, |output| output.source_width);
        let split = input
            .len()
            .checked_sub(width)
            .ok_or_else(sql_error::invalid_row)?;
        let (mutation, captured) = input.split_at(split);
        let mut rows = ViewRows {
            terms,
            writer,
            access,
            checks: &self.target.checks,
            eval,
            control,
            old,
            captured,
        };
        executor::WriteState {
            operation: &self.target.operation, writer: &mut rows, storage: view, eval, control,
        }.execute(mutation, input_batch)
    }
}
