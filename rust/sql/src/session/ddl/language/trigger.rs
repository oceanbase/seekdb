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

use super::*;
use crate::session::trigger::Call as TriggerCall;
use catalog::TriggerEvent;
use catalog_types::ColumnVisibility;

impl Session {
    pub(in crate::session) fn execute_trigger_function(
        &self,
        tx: &engine::Transaction,
        call: TriggerCall<'_>,
        pending: &mut DeferredChecks,
    ) -> error::Result<Option<Vec<ScalarValue>>> {
        self.with_block_depth(|| {
            let action = call.trigger;
            let catalog::TriggerProgram::Block(source) = &action.program else { return Err(sql_error::invalid_row()) };
            // A nested statement takes its access identity from its settings.
            // Never replace a temporary role with the caller or publish it back.
            let active = self.execution_settings();
            let local;
            let settings = match call.settings {
                Some(shared) if !self.security_definer.get()
                    && !self.security_restricted.get()
                    && active.current_role() == self.settings.current_role() => shared,
                _ => {
                    let mut frame = active.clone();
                    if let Some(shared) = call.settings {
                        if let Some(pending) = shared.borrow().as_deref() {
                            // A role switch must not turn a requested row-security
                            // error into a silently filtered read in the trigger.
                            for key in [variables::Key::EffectiveIoConcurrency, variables::Key::RowSecurity] {
                                frame.assign(key, pending.get(key).cloned(), true, true);
                            }
                        }
                    }
                    local = functions::AttemptSettings::new(Some(Box::new(frame)));
                    &local
                }
            };
            let table = call.table;
            let snapshot = self.instance.engine().catalog_snapshot(tx)?;
            let resolver = self
                .instance
                .catalog()?
                .resolver(&snapshot)
                .with_search_path(self.path_for(self.execution_settings()));
            let row_oid = resolver
                .type_oid(Some(table.schema()?), table.name())?
                .ok_or(catalog::Error::InvalidCatalog)?;
            let row_type = SqlType::composite(row_oid).ok_or(catalog::Error::InvalidCatalog)?;
            let operation = match call.event {
                TriggerEvent::Insert => "INSERT",
                TriggerEvent::Update => "UPDATE",
                TriggerEvent::Delete => "DELETE",
                TriggerEvent::Truncate => "TRUNCATE",
            };
            let columns = table.columns();
            let visible = |row: &[ScalarValue]| -> Row {
                columns
                    .iter()
                    .zip(row)
                    .filter(|(column, _)| column.visibility == ColumnVisibility::Visible)
                    .map(|(_, v)| v.clone())
                    .collect()
            };
            let types: Vec<_> = columns
                .iter()
                .filter(|column| column.visibility == ColumnVisibility::Visible)
                .map(|column| column.column_type.sql_type.clone())
                .collect();
            let handler = self
                .instance
                .languages
                .resolve(resolver, b"plpgsql")?;
            let mut notices = Notices::default();
            let probe = self.cancellation_probe();
            let host = Invocation {
                session: self,
                tx,
                transactions: None,
                routine: action.function,
                records: &self.routine_records,
                run: spi::Run {
                    // Every row trigger shares the outer command's deadline.
                    control: self.nested_control(tx, &probe)?,
                    settings,
                },
                pending: RefCell::new(Some(pending)),
                notices: RefCell::new(&mut notices),
                transitions: call.relations,
                caller_snapshot: None,
            };
            let name = resolver.function_scan_name(action.function, false)?;
            let _entry = self.enter_language(handler, &format!("{name}()"));
            let result = handler.call(
                &host,
                sql_spi::Invocation::Trigger(sql_spi::Trigger {
                    oid: action.function,
                    function: &name,
                    source: source.as_bytes(),
                    name: &action.name,
                    table: table.name(),
                    schema: table.schema()?,
                    table_oid: table.oid(),
                    row_type,
                    columns: &types,
                    operation,
                    timing: match action.timing() {
                        catalog::TriggerTiming::Before => sql_spi::TriggerTiming::Before,
                        catalog::TriggerTiming::After => sql_spi::TriggerTiming::After,
                        catalog::TriggerTiming::InsteadOf => sql_spi::TriggerTiming::InsteadOf,
                    },
                    arguments: &action.arguments,
                    old: call.old.map(visible),
                    new: call.new.map(visible),
                    types: &Schema(resolver),
                }),
            );
            self.notices.borrow_mut().extend(notices.0);
            let sql_spi::Returned::Trigger(values) = result? else {
                return Err(sql_error::invalid_row());
            };
            let Some(values) = values else {
                return Ok(None);
            };
            let mut row = call
                .new
                .or(call.old)
                .ok_or_else(sql_error::invalid_row)?
                .to_vec();
            let mut values = values.into_iter();
            for (column, dest) in columns.iter().zip(&mut row) {
                if column.visibility == ColumnVisibility::Visible {
                    *dest = values.next().ok_or_else(sql_error::invalid_row)?;
                }
            }
            if values.next().is_some() {
                return Err(sql_error::invalid_row());
            }
            Ok(Some(row))
        })
    }
}
