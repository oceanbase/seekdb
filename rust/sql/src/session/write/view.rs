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
use super::{Access, Target, Writer};
use crate::rows::write::ReturnedRow;
use crate::write::ViewCheck;
type TriggerView = std::sync::Arc<crate::write::TriggerView>;
use catalog::TriggerEvent;
use executor::{ExecContext, ScanBounds, StatementWriter};
use values::{Row, ScalarValue};

pub(in crate::session) struct ViewRows<'a, 'tx, 'read> {
    pub joined: Option<join::ActionRows>,
    pub writer: &'a mut Writer<'tx>,
    pub action: Option<&'a crate::rows::UpdateAction>,
    pub access: &'a Access<'read>,
    pub old: Option<&'a [ScalarValue]>,
    pub captured: &'a [ScalarValue],
    pub checks: &'a [ViewCheck],
    pub eval: scalar::EvalContext<'a>,
    pub control: ExecContext<'a>,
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
        if let Some(action) = self.action {
            return action.write(
                writer,
                old.ok_or_else(sql_error::invalid_row)?,
                new.ok_or_else(sql_error::invalid_row)?,
            );
        }
        if let Some(rows) = &mut self.joined {
            let join = view.join.as_deref().ok_or_else(sql_error::invalid_row)?;
            return rows.capture(join, old.ok_or_else(sql_error::invalid_row)?,
                new.ok_or_else(sql_error::invalid_row)?, self.control);
        }
        let Some(row) = writer.session.trigger_row(
            writer.tx,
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
    type Row<'row> = Row;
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

    fn visit(
        &mut self,
        view: &TriggerView,
        selection: ScanBounds,
        mut consume: impl FnMut(Row) -> error::Result<()>,
    ) -> error::Result<()> {
        if !matches!(selection, ScanBounds::Full) {
            return Err(sql_error::invalid_row());
        }
        if let Some(row) = self.old {
            return consume(Row::from_values(row.to_vec()));
        }
        if let Some(join) = view.join.as_deref() {
            return join::visit(self.writer, join, self.control, self.eval, consume);
        }
        let resolver = self.access.resolver()?;
        let oid = view.metadata.id;
        let plan =
            crate::select::plan_stored(resolver, self.access, oid, resolver.view_source(oid)?)?;
        let mut retained = 0;
        plan.execute(&[], self.access, self.control, self.eval, |mut batches| {
            while let Some(batch) = batches.next_batch(std::num::NonZeroUsize::new(64).unwrap())? {
                self.control.account_rows(&mut retained, &batch)?;
                for row in batch {
                    consume(Row::from_values(row))?;
                }
            }
            Ok(())
        })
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
        eval: scalar::EvalContext<'_>,
        control: ExecContext<'_>,
        input_batch: executor::WriteBatch<'_>,
        action: Option<&crate::rows::UpdateAction>,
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
        let joined = if view.join.as_deref().is_some_and(|j| j.action.is_some()) {
            if self.source.is_some() || action.is_some() || !captured.is_empty() { return Err(sql_error::unsupported()); }
            Some(join::ActionRows::default())
        } else { None };
        let mut rows = ViewRows {
            joined, writer,
            access,
            action,
            checks: &self.target.checks,
            eval,
            control,
            old,
            captured,
        };
        let counts = executor::execute_write_batch(
            &self.target.operation,
            mutation,
            &mut rows,
            view,
            eval,
            control,
            input_batch,
            |_, _| Ok(true),
        )?;
        if let Some(joined) = rows.joined {
            let count = joined.execute(rows.writer, view.join.as_deref().ok_or_else(sql_error::invalid_row)?, control)?;
            Ok((count, count))
        } else { Ok(counts) }
    }
}
