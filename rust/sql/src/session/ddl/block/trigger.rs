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

use super::{Datum, Execution, Frame, Notices, Program, Session};
use crate::rows::{DeferredChecks, TriggerCall};
use crate::system_view::text;
use catalog::{Oid, Relation, Resolver, TriggerEvent};
use catalog_types::ColumnVisibility;
use sql_error::{Diagnostic, SqlState};
use sql_types::{postgres::Array, SqlType};
use values::ScalarValue;

fn image(
    resolver: Resolver<'_, '_>,
    table: &Relation,
    ty: Oid,
    layout: &[Option<(String, SqlType)>],
    row: Option<&[ScalarValue]>,
) -> error::Result<Datum> {
    let Some(row) = row else {
        return Ok(Datum::Null);
    };
    let mut values = table
        .codec()
        .columns()
        .iter()
        .zip(row)
        .filter(|(c, _)| c.visibility == ColumnVisibility::Visible);
    let mut fields = Vec::with_capacity(layout.len());
    for entry in layout {
        fields.push(if let Some((_, field)) = entry {
            let (_, value) = values.next().ok_or(catalog::Error::InvalidCatalog)?;
            Datum::read(resolver, field.clone(), value.clone())?
        } else {
            Datum::Null
        });
    }
    Ok(Datum::Named(ty, fields))
}

fn returned_row(
    resolver: Resolver<'_, '_>,
    call: &TriggerCall<'_>,
    value: Datum,
) -> error::Result<Option<Vec<ScalarValue>>> {
    let Some(original) = call.new.or(call.old) else {
        return Ok(None);
    };
    if matches!(value, Datum::Null) {
        return Ok(None);
    }
    let mismatch = || {
        Diagnostic::error(
            SqlState::DATATYPE_MISMATCH,
            "returned row structure does not match the structure of the triggering table",
        )
    };
    if !matches!(value, Datum::Row(..) | Datum::Named(..)) {
        return Err(mismatch().into());
    }
    let mut fields = value.fields(resolver)?.into_iter();
    let mut row = original.to_vec();
    for (column, dest) in call.table.codec().columns().iter().zip(&mut row) {
        if column.visibility != ColumnVisibility::Visible {
            continue;
        }
        let (_, ty, field) = fields.next().ok_or_else(mismatch)?;
        let target = &column.column_type.sql_type;
        if ty.oid() != target.oid() {
            return Err(mismatch().into());
        }
        *dest = field.clone().return_value(resolver, ty.oid())?;
        if let Some(width) = target.max_chars().filter(|_| !dest.is_null()) {
            let text = scalar::postgres_text(dest, ty.oid())?;
            if text.chars().skip(width as usize).any(|c| c != ' ') {
                return Err(Diagnostic::error(
                    SqlState::STRING_DATA_RIGHT_TRUNCATION,
                    format!(
                        "value too long for type {}({width})",
                        ty.oid().display_name()
                    ),
                )
                .into());
            }
            *dest = scalar::postgres_input(text, ty.oid(), target.typmod())?;
        }
    }
    if fields.next().is_some() {
        return Err(mismatch().into());
    }
    Ok(Some(row))
}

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
            let level = if call.old.is_some() || call.new.is_some() {
                "ROW"
            } else {
                "STATEMENT"
            };
            let when = if action.before() { "BEFORE" } else { "AFTER" };
            let arguments = if action.arguments.is_empty() {
                ScalarValue::NULL
            } else {
                text(
                    Array::vector(0, action.arguments.iter().cloned().map(Some).collect())
                    .to_string(),
                )
            };
            let vars = [
                ("old", row_type.clone(), ScalarValue::NULL),
                ("new", row_type, ScalarValue::NULL),
                ("tg_name", Oid::NAME.sql_type(), text(&action.name)),
                ("tg_op", Oid::TEXT.sql_type(), text(operation)),
                ("tg_level", Oid::TEXT.sql_type(), text(level)),
                ("tg_when", Oid::TEXT.sql_type(), text(when)),
                (
                    "tg_relid",
                    Oid::OID.sql_type(),
                    ScalarValue::bigint(i64::from(table.oid().0)),
                ),
                ("tg_relname", Oid::NAME.sql_type(), text(&table.name)),
                ("tg_table_name", Oid::NAME.sql_type(), text(&table.name)),
                (
                    "tg_table_schema",
                    Oid::NAME.sql_type(),
                    text(table.schema_name.as_ref()),
                ),
                (
                    "tg_nargs",
                    Oid::INT2.sql_type(),
                    ScalarValue::bigint(action.arguments.len() as i64),
                ),
                ("tg_argv", Oid::TEXT_ARRAY.sql_type(), arguments),
            ];
            let names = vars.each_ref().map(|(name, _, _)| name.to_string());
            let types = vars.each_ref().map(|(_, ty, _)| ty.clone());
            let args = vars.map(|(_, _, value)| value);
            let program = Program::compile(
                resolver,
                action.source.as_bytes(),
                &action.function,
                &names,
                &types,
                Oid::TRIGGER,
                false,
            )?;
            let mut frame = Frame::new(&program, resolver, &types, &args)?;
            let layout = &program.namespace.layouts[&row_oid];
            frame.slots[0] = image(resolver, table, row_oid, layout, call.old)?;
            frame.slots[1] = image(resolver, table, row_oid, layout, call.new)?;
            frame.routine_oid = action.function_oid;
            frame.transitions = call
                .transitions
                .and_then(|rows| rows.scope(table, &action.transitions));
            let ddl = self.ddl_context(tx)?.within_statement(table.oid());
            let mut notices = Notices::default();
            let signature = format!("{}()", action.function);
            let result = Execution {
                session: self,
                ddl: &ddl,
                settings,
                notices: &mut notices,
                pending: Some(pending),
                frame,
                signature: &signature,
                read_only: false,
            }
            .run();
            self.notices.borrow_mut().extend(notices.0);
            let value = result?.ok_or_else(|| {
                let mut error = Diagnostic::error(
                    SqlState::FUNCTION_EXECUTED_NO_RETURN_STATEMENT,
                    "control reached end of trigger procedure without RETURN",
                );
                error.context = Some(format!("PL/pgSQL function {signature}"));
                error
            })?;
            returned_row(resolver, &call, value)
        })
    }
}
