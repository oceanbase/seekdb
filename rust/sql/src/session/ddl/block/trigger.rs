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

//! Translate a scheduled trigger call into the variables understood by
//! the PL interpreter, then translate its result back to a row decision.

use super::{Datum, Notices, Session, Variable};
use crate::session::trigger::{Call, Returned, Target};
use catalog::{Oid, Resolver, TriggerEvent, TriggerProgram, TriggerTiming};
use std::collections::BTreeMap;
use values::ScalarValue;

impl Datum {
    /// Trigger tuples are compatible by position, disregarding dropped
    /// attributes, column names and constraints of the source row type.
    fn trigger_tuple(
        self,
        resolver: Resolver<'_, '_>,
        table: Target<'_>,
        function: Oid,
        input: Option<&[ScalarValue]>,
    ) -> error::Result<Vec<ScalarValue>> {
        let fields = match self {
            Self::Row(fields) => fields,
            Self::Named(oid, values) => resolver
                .composite_slots(oid)?
                .into_iter()
                .zip(values)
                .filter_map(|(slot, value)| slot.map(|(name, ty)| (name, ty, value)))
                .collect(),
            _ => return Err(sql_error::invalid_row()),
        };
        let columns = table
            .columns()
            .iter()
            .enumerate()
            .filter(|(_, c)| c.visibility == catalog_types::ColumnVisibility::Visible);
        let mismatch = |detail| -> error::Result<Vec<ScalarValue>> {
            let name = resolver.object_name(Oid::REGPROCEDURE, function)?;
            let mut error = sql_error::Diagnostic::error(
                sql_error::SqlState::DATATYPE_MISMATCH,
                "returned row structure does not match the structure of the triggering table",
            );
            error.detail = Some(detail);
            error.context = Some(format!("PL/pgSQL function {name} during function exit"));
            Err(error.into())
        };
        let expected = columns.clone().count();
        let actual = fields.len();
        let mut result = input.ok_or_else(sql_error::invalid_row)?.to_vec();
        for (index, ((slot, column), (_, ty, value))) in columns.zip(fields).enumerate() {
            let target = &column.column_type.sql_type;
            if ty.oid() != target.oid() || (target.typmod() >= 0 && ty.typmod() != target.typmod())
            {
                let source = if ty.is_null() {
                    "unknown".to_owned()
                } else {
                    resolver.format_type(ty.oid(), Some(ty.typmod()))?
                };
                let dest = resolver.format_type(target.oid(), Some(target.typmod()))?;
                let name = std::str::from_utf8(&column.name)?;
                return mismatch(format!(
                    r#"Returned type {source} does not match expected type {dest} in column "{name}" (position {})."#,
                    index + 1
                ));
            }
            result[slot] = match value {
                Datum::Null => ScalarValue::NULL,
                Datum::Text(text) => scalar::postgres_input(
                    text,
                    target.builtin().ok_or_else(sql_error::unsupported)?,
                    target.typmod(),
                )?,
                Datum::Named(..) => {
                    ScalarValue::from_bytes(target, value.display(resolver)?.as_bytes())
                        .map_err(|_| sql_error::invalid_row())?
                }
                _ => return Err(sql_error::invalid_row()),
            };
        }
        if expected != actual {
            return mismatch(format!(
                "Number of returned columns ({actual}) does not match expected column count ({expected})."));
        }
        Ok(result)
    }
}

impl Session {
    fn row_records(
        resolver: Resolver<'_, '_>,
        table: Target<'_>,
        old: Option<&[ScalarValue]>,
        new: Option<&[ScalarValue]>,
    ) -> error::Result<BTreeMap<String, Variable>> {
        let mut variables = BTreeMap::new();
        let ty = resolver.relation_type_oid(table.oid())?;
        for (name, values) in [("old", old), ("new", new)] {
            let mut fields = Vec::new();
            for (slot, column) in table.columns().iter().enumerate() {
                if column.visibility != catalog_types::ColumnVisibility::Visible {
                    continue;
                }
                let ty = column.column_type.sql_type.clone();
                let raw = match values {
                    Some(values) => values.get(slot).ok_or_else(sql_error::invalid_row)?.clone(),
                    None => ScalarValue::NULL,
                };
                let value = Datum::read(resolver, ty.clone(), raw)?;
                fields.push((std::str::from_utf8(&column.name)?.to_owned(), ty, value));
            }
            let value = if values.is_some() {
                Datum::Row(fields)
            } else {
                Datum::AbsentRow(fields)
            };
            variables.insert(
                name.to_owned(),
                Variable {
                    ty,
                    value,
                    tableoid: Some(table.oid()),
                },
            );
        }
        Ok(variables)
    }

    /// Adapt trigger arguments and the returned value at the PL boundary.
    pub(in crate::session) fn execute_trigger_function(
        &self,
        tx: &engine::Transaction,
        call: Call<'_>,
        pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<Returned> {
        let Call {
            table,
            trigger,
            event,
            old,
            new,
            relations,
        } = call;
        let TriggerProgram::Block(source) = &trigger.program else {
            return Err(sql_error::unsupported());
        };
        let depth = self.block_depth.get();
        if depth >= 16 {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::STATEMENT_TOO_COMPLEX,
                "stack depth limit exceeded",
            )
            .into());
        }
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let resolver = self
            .instance
            .catalog()?
            .resolver(&snapshot)
            .with_search_path(self.search_path());
        let mut variables = Self::row_records(resolver, table, old, new)?;
        if trigger.timing() != TriggerTiming::After {
            if let Some(row) = variables.get_mut("new") {
                row.tableoid = Some(Oid::INVALID);
            }
        }
        let mut define = |name: &str, text: &str| {
            variables.insert(
                name.into(),
                Variable {
                    tableoid: None,
                    ty: Oid::TEXT,
                    value: Datum::Text(text.to_owned()),
                },
            );
        };
        define("tg_name", &trigger.name);
        define(
            "tg_op",
            match event {
                TriggerEvent::Insert => "INSERT",
                TriggerEvent::Update => "UPDATE",
                TriggerEvent::Delete => "DELETE",
                TriggerEvent::Truncate => "TRUNCATE",
            },
        );
        define("tg_relname", table.name());
        define("tg_table_name", table.name());
        define("tg_table_schema", table.schema()?);
        define(
            "tg_level",
            if trigger.row_level() {
                "ROW"
            } else {
                "STATEMENT"
            },
        );
        define(
            "tg_when",
            match trigger.timing() {
                TriggerTiming::Before => "BEFORE",
                TriggerTiming::After => "AFTER",
                TriggerTiming::InsteadOf => "INSTEAD OF",
            },
        );
        // PL/pgSQL exposes NULL for no arguments, otherwise a zero-based text[].
        let argv = if trigger.arguments.is_empty() {
            Datum::Null
        } else {
            Datum::Text(
                sql_types::postgres::Array {
                    lower: 0,
                    elements: trigger.arguments.iter().cloned().map(Some).collect(),
                }
                .to_string(),
            )
        };
        variables.insert(
            "tg_argv".into(),
            Variable {
                tableoid: None,
                ty: Oid::TEXT_ARRAY,
                value: argv,
            },
        );
        variables.insert(
            "tg_nargs".into(),
            Variable {
                tableoid: None,
                ty: Oid::INT4,
                value: Datum::Text(trigger.arguments.len().to_string()),
            },
        );
        variables.insert(
            "tg_relid".into(),
            Variable {
                tableoid: None,
                ty: Oid::OID,
                value: Datum::Text(table.oid().0.to_string()),
            },
        );
        let notice = |message| self.function_notice(message);
        let ddl = self.ddl_context(tx)?.with_notice(&notice);
        let mut notices = Notices::default();
        self.block_depth.set(depth + 1);
        let result = self.interpret_block(
            &ddl,
            source.as_bytes(),
            &mut notices,
            &mut None,
            variables,
            Some(pending),
            Some(trigger.function),
            relations,
        );
        self.block_depth.set(depth);
        self.notices.borrow_mut().extend(notices.0);
        let Some(returned) = result? else {
            let mut error = sql_error::Diagnostic::error(
                sql_error::SqlState::FUNCTION_EXECUTED_NO_RETURN_STATEMENT,
                "control reached end of trigger procedure without RETURN",
            );
            let function = resolver.object_name(Oid::REGPROCEDURE, trigger.function)?;
            error.context = Some(format!("PL/pgSQL function {function}"));
            return Err(error.into());
        };
        if !trigger.row_level() {
            if !matches!(returned, Datum::Null) {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::TRIGGER_PROTOCOL_VIOLATED,
                    "statement trigger's function must return null value",
                )
                .into());
            }
            return Ok(Returned::Null);
        }
        match returned {
            Datum::ReturnedRow { .. } if trigger.timing() == TriggerTiming::After => {
                Ok(Returned::Null)
            }
            Datum::ReturnedRow {
                old: restore,
                changes,
            } => {
                if changes.is_empty() {
                    return Ok(if restore {
                        Returned::Old
                    } else {
                        Returned::New
                    });
                }
                let input = if restore { old } else { new };
                let mut candidate = input.map_or_else(
                    || vec![ScalarValue::NULL; table.columns().len()],
                    <[_]>::to_vec,
                );
                for (name, value) in changes {
                    let slot = table
                        .columns()
                        .iter()
                        .position(|c| {
                            c.name == name.as_bytes()
                                && c.visibility == catalog_types::ColumnVisibility::Visible
                        })
                        .ok_or_else(|| sql_error::undefined_column(name.as_bytes()))?;
                    if !matches!(table, Target::Table(t) if t.codec().is_virtual(slot))
                        && !(old.is_some() && table.columns()[slot].generated)
                    {
                        candidate[slot] = value;
                    }
                }
                Ok(Returned::Tuple(candidate))
            }
            Datum::Named(..) | Datum::Row(_) => {
                let values =
                    returned.trigger_tuple(resolver, table, trigger.function, new.or(old))?;
                Ok(if trigger.timing() == TriggerTiming::After {
                    Returned::Null
                } else {
                    Returned::Tuple(values)
                })
            }
            Datum::Null => Ok(Returned::Null),
            _ => Err(sql_error::unsupported()),
        }
    }
}
