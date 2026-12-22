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
use crate::rows::TriggerCall;
use catalog::TriggerEvent;
use catalog_types::ColumnVisibility;

impl Session {
    pub(crate) fn run_trigger(
        &self,
        tx: &engine::Transaction,
        call: TriggerCall<'_>,
        settings: &crate::session::AttemptSettings,
        pending: &mut DeferredChecks,
    ) -> error::Result<Option<Vec<ScalarValue>>> {
        self.with_block_depth(|| {
            let action = call.action;
            let table = call.table;
            let current = settings.snapshot();
            let snapshot = self.instance.engine().catalog_snapshot(tx)?;
            let resolver = self
                .instance
                .catalog()?
                .resolver(&snapshot)
                .with_search_path(self.path_for(current.as_deref().unwrap_or(&self.settings)));
            let row_oid = resolver
                .type_oid(Some(&table.schema_name), &table.name)?
                .ok_or(catalog::Error::InvalidCatalog)?;
            let row_type = SqlType::composite(row_oid).ok_or(catalog::Error::InvalidCatalog)?;
            let operation = match call.event {
                TriggerEvent::Insert => "INSERT",
                TriggerEvent::Update => "UPDATE",
                TriggerEvent::Delete => "DELETE",
                TriggerEvent::Truncate => "TRUNCATE",
            };
            let columns = table.codec().columns();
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
                .handler(RoutineLanguage::Procedural(action.language))?;
            let ddl = self.ddl_context(tx)?.within_statement(table.oid());
            let mut notices = Notices::default();
            let probe = self.cancellation_probe();
            let host = Invocation {
                session: self,
                ddl: &ddl,
                run: spi::Run {
                    control: self.read_control(&probe),
                    settings,
                },
                pending: RefCell::new(Some(pending)),
                notices: RefCell::new(&mut notices),
                transitions: call
                    .transitions
                    .and_then(|rows| rows.scope(table, &action.transitions)),
                read_only: false,
            };
            let _entry = self.enter_language(handler, &format!("{}()", action.function));
            let result = handler.call(
                &host,
                sql_spi::Invocation::Trigger(sql_spi::Trigger {
                    oid: action.function_oid,
                    function: &action.function,
                    source: action.source.as_bytes(),
                    name: &action.name,
                    table: &table.name,
                    schema: &table.schema_name,
                    table_oid: table.oid(),
                    row_type,
                    columns: &types,
                    operation,
                    before: action.before(),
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
