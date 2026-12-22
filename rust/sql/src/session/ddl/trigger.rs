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

//! Statement triggers execute once around the DML statement, even if it
//! affects zero rows. Dynamic utility commands share its transaction.
use super::{Ddl, Notices, Session};
use crate::rows::table_name;
use catalog::{Resolver, TableName};
use parser::{StatementTrigger, TableNameSyntax};
use sql_error::{Diagnostic, SqlState};

fn object(syntax: TableNameSyntax<'_>) -> error::Result<TableName<'_>> {
    table_name(crate::TableReference {
        name: syntax.table.as_text(),
        schema: syntax.schema.map(parser::Node::as_text),
    })
}

fn text(data: &[u8]) -> error::Result<&str> {
    std::str::from_utf8(data).map_err(|_| sql_error::syntax())
}

fn transition_names(
    event: i64,
    names: Vec<(bool, &[u8])>,
) -> error::Result<catalog::TransitionNames> {
    let mut result = catalog::TransitionNames::default();
    let invalid = |message| Diagnostic::error(SqlState::INVALID_OBJECT_DEFINITION, message);
    let unsupported = |message| Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, message);
    for (new, alias) in names {
        if event & 2 != 0 {
            return Err(invalid(
                "transition table name can only be specified for an AFTER trigger",
            )
            .into());
        }
        if event & 32 != 0 {
            return Err(
                unsupported("TRUNCATE triggers with transition tables are not supported").into(),
            );
        }
        if (event & 28).count_ones() != 1 {
            return Err(unsupported(
                "transition tables cannot be specified for triggers with more than one event",
            )
            .into());
        }
        let name = text(alias)?.to_owned();
        if new {
            if event & (4 | 16) == 0 {
                return Err(invalid(
                    "NEW TABLE can only be specified for an INSERT or UPDATE trigger",
                )
                .into());
            }
            if result.new.replace(name).is_some() {
                return Err(invalid("NEW TABLE cannot be specified multiple times").into());
            }
        } else {
            if event & (8 | 16) == 0 {
                return Err(invalid(
                    "OLD TABLE can only be specified for a DELETE or UPDATE trigger",
                )
                .into());
            }
            if result.old.replace(name).is_some() {
                return Err(invalid("OLD TABLE cannot be specified multiple times").into());
            }
        }
    }
    if result.new.is_some() && result.new == result.old {
        return Err(invalid("OLD TABLE name and NEW TABLE name cannot be the same").into());
    }
    Ok(result)
}

pub(super) fn execute(
    languages: crate::LanguageRegistry,
    ddl: &Ddl<'_>,
    resolver: Resolver<'_, '_>,
    syntax: StatementTrigger<'_>,
    notices: &mut Notices,
) -> error::Result<&'static str> {
    match syntax {
        StatementTrigger::Function {
            name,
            language,
            source,
            replace,
        } => {
            let target = resolver.creation_target(object(name)?)?;
            let source = text(source)?;
            let handler = languages.resolve(resolver, language)?;
            let sql_types::postgres::routines::RoutineLanguage::Procedural(language) = handler.language() else {
                return Err(sql_error::unsupported());
            };
            handler.validate(sql_spi::Validation::Trigger(source.as_bytes()))?;
            ddl.create_trigger_function(target, language, source.into(), replace)?;
            Ok("CREATE FUNCTION")
        }
        StatementTrigger::Create {
            name,
            table,
            function,
            event,
            transitions,
            arguments,
        } => {
            let target = resolver
                .relation(object(table)?)?
                .ok_or(catalog::Error::TableNotFound)?;
            let signature = object(function)?;
            let schema = (!signature.schema.is_empty()).then_some(signature.schema);
            let oid = resolver
                .function_oid(schema, signature.table, &[])?
                .ok_or_else(|| {
                    Diagnostic::error(
                        SqlState::UNDEFINED_FUNCTION,
                        format!("function {}() does not exist", signature.table),
                    )
                })?;
            resolver.require_execute(oid)?;
            let arguments = arguments
                .iter()
                .map(|node| text(node.as_text()))
                .collect::<error::Result<Vec<_>>>()?;
            ddl.create_trigger(
                target.name(),
                text(name)?,
                oid,
                event,
                &arguments,
                transition_names(event, transitions)?,
            )?;
            Ok("CREATE TRIGGER")
        }
        StatementTrigger::Drop {
            name,
            table,
            if_exists,
        } => {
            let name = text(name)?;
            let target = resolver
                .relation(object(table)?)?
                .ok_or(catalog::Error::TableNotFound)?;
            if !ddl.drop_trigger(target.name(), name)? {
                let message = format!(
                    r#"trigger "{name}" for table "{}" does not exist"#,
                    target.name().table
                );
                if !if_exists {
                    return Err(Diagnostic::error(SqlState::UNDEFINED_OBJECT, message).into());
                }
                notices.push((
                    SqlState::SUCCESSFUL_COMPLETION,
                    format!("{message}, skipping"),
                ));
            }
            Ok("DROP TRIGGER")
        }
    }
}

impl Session {
    pub(in crate::session) fn fire_triggers(
        &self,
        writer: &crate::rows::Writer<'_>,
        table: &catalog::Relation,
        event: catalog::TriggerEvent,
        before: bool,
        pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<()> {
        let tx = writer.tx;
        for action in table.statement_triggers(event, before) {
            let call = crate::rows::TriggerCall {
                table,
                action,
                event,
                old: None,
                new: None,
                transitions: Some(&writer.triggers.transitions),
            };
            self.run_trigger(tx, call, writer.triggers.settings, pending)?;
        }
        Ok(())
    }

    pub(super) fn fire_truncate(
        &self,
        tx: &engine::Transaction,
        oid: catalog::Oid,
        before: bool,
        settings: &crate::session::AttemptSettings,
        pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<()> {
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let table = self
            .instance
            .catalog()?
            .resolver(&snapshot)
            .with_search_path(self.search_path())
            .cascade_target(oid)?;
        for action in table.statement_triggers(catalog::TriggerEvent::Truncate, before) {
            let call = crate::rows::TriggerCall {
                table: &table,
                action,
                event: catalog::TriggerEvent::Truncate,
                old: None,
                new: None,
                transitions: None,
            };
            self.run_trigger(tx, call, settings, pending)?;
        }
        Ok(())
    }
}
