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

//! SQL routines share the session's expression and read engines.
//! Keep invocation state out of the catalog and the PL/pgSQL interpreter.
use super::{
    Notices, Session,
    routine::{check_routine_kind, resolve_function},
};
use crate::session::{Access, Parameters, compile_read, functions, parse};
use catalog::Oid;
use sql_types::postgres::routines::RoutineTarget;
use std::num::NonZeroUsize;
use values::ScalarValue;

impl Session {
    pub(super) fn call_procedure(
        &self,
        target: parser::TableNameSyntax<'_>,
        arguments: &[parser::Node],
        notices: &mut Notices,
    ) -> error::Result<()> {
        let access = self.read_access()?;
        let resolver = access.resolver()?;
        let name = super::opclass::object_name(&target)?;
        // Arguments resolve in the caller's scope. The routine itself may
        // be unqualified, in which case resolution must search the full path.
        let caller = catalog::TableName {
            schema: resolver.current_schema()?.unwrap_or("pg_catalog"),
            table: name.table,
        };
        let mut types = Vec::new();
        let mut parameters = Vec::new();
        for arg in arguments {
            let scope = catalog_types::Table {
                id: catalog::Oid::INVALID,
                schema: caller.schema.as_bytes().to_vec(),
                version: std::num::NonZeroU64::MIN,
                has_triggers: false,
                columns: Vec::new(),
            };
            let value = self.bind_row_expression(
                caller,
                resolver,
                scope,
                arg,
                ddl::ExpressionUse::Routine,
            )?;
            types.push(value.sql_type().ok_or_else(sql_error::unsupported)?);
            parameters
                .push(codegen::row_expression(&value, &[]).map_err(|_| sql_error::unsupported())?);
        }
        let oid = resolve_function(
            resolver,
            name,
            &types,
            RoutineTarget::Procedure,
            false,
            false,
            notices,
        )?
        .ok_or_else(sql_error::unsupported)?;
        check_routine_kind(resolver, oid, RoutineTarget::Procedure, false)?;
        let procedure = resolver.sql_procedure(oid)?;
        let query::FunctionBody::Expression(expr) = &procedure.body else {
            return Err(sql_error::unsupported());
        };
        let columns = (1..=types.len() as u64).collect::<Vec<_>>();
        let statement =
            codegen::row_expression(expr, &columns).map_err(|_| sql_error::unsupported())?;
        crate::session::functions::Calls::new(self, &access).evaluate(|eval| {
            let inputs = parameters
                .iter()
                .map(|p| p.evaluate_with_context(&[], eval))
                .collect::<Result<Vec<_>, _>>()?;
            statement.evaluate_with_context(&inputs, eval)?;
            Ok(())
        })
    }

    pub(super) fn routine_settings(
        &self,
        outer: &Access<'_>,
        role: Oid,
    ) -> error::Result<variables::SessionSettings> {
        let resolver = outer.resolver()?;
        let user = resolver.user_name(role)?;
        let (id, superuser) = resolver.role_identity(&user)?;
        if id != role {
            return Err(catalog::Error::RoleNotFound.into());
        }
        let mut settings = outer
            .settings
            .map_or(&self.settings, |(_, settings)| settings)
            .clone();
        settings.set_identity(false, Some((id.0, user, superuser)), false, false);
        Ok(settings)
    }

    // EXECUTE is checked against the caller by block_function. Keep the
    // effective user confined to this invocation, including on errors.
    pub(super) fn run_sql_body(
        &self,
        outer: &Access<'_>,
        block: &catalog::BlockFunction,
        args: &[ScalarValue],
        guarded: Option<parser::GuardedReturn>,
    ) -> error::Result<ScalarValue> {
        let role = block.role;
        let tx = outer.owner.ok_or_else(sql_error::unsupported)?;
        let mut settings = self.routine_settings(outer, role)?;
        if block.errors_only {
            let key = variables::Key::ClientMinMessages;
            let value = settings
                .parse(key, "error")
                .map_err(crate::diagnostic::configuration)?;
            settings.assign(key, Some(value), false, false);
        }
        let path = catalog::SearchPath::new(settings.search_path(), settings.current_user())
            .with_temporary(self.temporary.get());
        let access = Access {
            path,
            settings: Some((self.config.as_ref(), &settings)),
            bindings: Default::default(),
            owner: Some(tx),
            reads: outer.reads,
            instance: &self.instance,
            snapshot: self.instance.engine().snapshot(Some(tx))?,
        };
        let start = self.notices.borrow().len();
        let run = |sql: &[u8], discard| {
            self.run_routine_statement(&access, role, sql, &block.definition, args, discard)
        };
        let result = if let Some(body) = guarded {
            match self.instance.engine().with_savepoint(tx, || {
                for sql in &body.perform {
                    run(sql, true)?;
                }
                if let Some(message) = &body.warning {
                    let mut notices = Notices::default();
                    notices.warning(
                        sql_error::SqlState::WARNING,
                        String::from_utf8_lossy(message).into_owned(),
                    );
                    self.notices.borrow_mut().extend(notices.0);
                }
                run(&body.query, false)
            }) {
                Ok(value) => Ok(value),
                Err(error) => {
                    let diagnostic = crate::diagnostic::into_diagnostic(error)?;
                    match diagnostic.state.code() {
                        "57014" | "P0004" | "XX000" => Err(diagnostic.into()),
                        _ => run(&body.fallback, false),
                    }
                }
            }
        } else {
            self.run_sql_commands(&access, block, args)
        };
        if block.errors_only {
            self.notices.borrow_mut().truncate(start);
        }
        result
    }

    pub(super) fn validate_sql_body(
        &self,
        commands: &[parser::RoutineCommand],
        result: Oid,
    ) -> error::Result<()> {
        for (index, step) in commands.iter().enumerate() {
            let last = index + 1 == commands.len();
            let parser::RoutineCommand::Sql(sql) = step else {
                if last {
                    return Err(sql_error::unsupported());
                }
                continue;
            };
            let parsed = parse(sql, self.compile_settings())?;
            use crate::DdlStatement::*;
            match parsed.classify()? {
                crate::Statement::Select { explain: None, .. } if last && result != Oid::VOID => {}
                crate::Statement::Ddl(
                    RoleMembership(_) | CreateDomain(..) | CreateRange(..) | CreateEnum(..),
                ) if !last || result == Oid::VOID => {}
                crate::Statement::Write(_) if !last || result == Oid::VOID => {}
                _ => return Err(sql_error::unsupported()),
            }
        }
        Ok(())
    }

    fn run_sql_commands(
        &self,
        access: &Access<'_>,
        block: &catalog::BlockFunction,
        args: &[ScalarValue],
    ) -> error::Result<ScalarValue> {
        let commands = parser::routine_commands(
            block.source.as_bytes(),
            parser::StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .ok_or_else(sql_error::syntax)?;
        let mut result = ScalarValue::NULL;
        for (index, step) in commands.iter().enumerate() {
            let value = match step {
                parser::RoutineCommand::Sql(sql) => self.run_routine_statement(
                    access,
                    block.role,
                    sql,
                    &block.definition,
                    args,
                    false,
                ),
                parser::RoutineCommand::HoldCursor => self
                    .check_restricted("create a cursor WITH HOLD")
                    .and_then(|()| Err(sql_error::unsupported())),
            };
            result = match value {
                Ok(value) => value,
                Err(error) => {
                    let mut diagnostic = crate::diagnostic::into_diagnostic(error)?;
                    let frame = format!("SQL function \"{}\" statement {}", block.name, index + 1);
                    diagnostic.context = Some(match diagnostic.context {
                        Some(inner) => format!("{inner}\n{frame}"),
                        None => frame,
                    });
                    return Err(diagnostic.into());
                }
            };
        }
        Ok(result)
    }

    fn run_routine_statement(
        &self,
        access: &Access<'_>,
        role: Oid,
        source: &[u8],
        function: &query::SqlFunction,
        args: &[ScalarValue],
        discard: bool,
    ) -> error::Result<ScalarValue> {
        let parsed = parse(source, self.compile_settings())?;
        match parsed.classify()? {
            crate::Statement::Select {
                query,
                explain: None,
            } => {
                let types = function.args.iter().cloned().map(Some).collect::<Vec<_>>();
                let plan = compile_read(access, query, Parameters::Prepared(&types))?;
                let [column] = plan.columns() else {
                    return Err(sql_error::unsupported());
                };
                let result = function.result.oid();
                if !discard
                    && column.descriptor.sql_type.oid() != result
                    && !(result == Oid::TEXT && column.descriptor.sql_type.oid() == Oid::VARCHAR)
                {
                    return Err(sql_error::Diagnostic::error(
                        sql_error::SqlState::DATATYPE_MISMATCH,
                        "return type mismatch in function declared to return a scalar",
                    )
                    .into());
                }
                functions::Calls::new(self, access).evaluate(|eval| {
                    let mut first = None;
                    plan.execute(
                        args,
                        access,
                        executor::ExecContext::default(),
                        eval,
                        |mut batches| {
                            if first.is_none() {
                                first = batches
                                    .next_batch(NonZeroUsize::MIN)?
                                    .and_then(|mut b| b.pop())
                                    .and_then(|mut row| row.pop());
                            }
                            Ok(())
                        },
                    )?;
                    Ok(first.unwrap_or(ScalarValue::NULL))
                })
            }
            crate::Statement::Write(write) => {
                let types = function.args.iter().cloned().map(Some).collect::<Vec<_>>();
                let mut pending = crate::rows::DeferredChecks::default();
                self.block_write(
                    access,
                    &mut pending,
                    write,
                    (Parameters::Prepared(&types), args),
                )?;
                self.validate_pending(access.owner.ok_or_else(sql_error::invalid_row)?, &pending)?;
                Ok(ScalarValue::binary(Default::default()))
            }
            crate::Statement::Ddl(
                command @ (crate::DdlStatement::RoleMembership(_)
                | crate::DdlStatement::CreateDomain(..)
                | crate::DdlStatement::CreateRange(..)
                | crate::DdlStatement::CreateEnum(..)),
            ) => {
                let mut notices = Notices::default();
                let tx = access.owner.ok_or_else(sql_error::unsupported)?;
                let ddl = self
                    .ddl_context(tx)?
                    .with_search_path(access.path)
                    .as_role(role);
                self.stage_utility(
                    ddl,
                    command,
                    &mut notices,
                    &mut None,
                    &mut Default::default(),
                )?;
                self.notices.borrow_mut().extend(notices.0);
                Ok(ScalarValue::binary(Default::default()))
            }
            _ => Err(sql_error::unsupported()),
        }
    }
}
