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
use crate::session::{Access, Parameters, functions, nested::NestedSql, parse};
use crate::rows::DeferredChecks;
use catalog::Oid;
use std::cell::RefCell;
use sql_types::postgres::routines::RoutineTarget;
use values::ScalarValue;

impl Session {
    pub(super) fn call_procedure(
        &self,
        tx: &engine::Transaction,
        target: parser::TableNameSyntax<'_>,
        arguments: &[parser::Node],
        notices: &mut Notices,
        pending: &mut DeferredChecks,
        settings: &functions::AttemptSettings,
    ) -> error::Result<()> {
        let access = self.access_for(Some(tx), None)?;
        let resolver = access.resolver()?;
        let name = super::opclass::object_name(&target)?;
        let context = self.compile_settings().binding(b"", false);
        let catalog = binding::state::Binder::simple(resolver);
        let mut types = Vec::new();
        let mut parameters = Vec::new();
        for arg in arguments {
            let value = binding::bind_scalar_expression(
                arg, context, &catalog, binding::ScalarUse::ExecuteArgument,
            )?;
            types.push(value.sql_type().ok_or_else(sql_error::unsupported)?);
            parameters
                .push(plan_builder::build_row_expression(&value, &[]).map_err(|_| sql_error::unsupported())?);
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
        functions::Calls::new(self, &access).evaluate(|eval| {
            let inputs = parameters.iter()
                .map(|p| p.evaluate_with_context(&[], eval))
                .collect::<Result<Vec<_>, _>>()?;
            match procedure.language {
                sql_types::postgres::routines::RoutineLanguage::Sql => {
                    let query::FunctionBody::Expression(expr) = &procedure.body else {
                        return Err(sql_error::unsupported());
                    };
                    let columns = (1..=types.len() as u64).collect::<Vec<_>>();
                    let statement = plan_builder::build_row_expression(expr, &columns)
                        .map_err(|_| sql_error::unsupported())?;
                    statement.evaluate_with_context(&inputs, eval)?;
                }
                language => {
                    self.invoke_language(
                        language, functions::RoutineCaller::Standalone(&access, settings),
                        oid, Default::default(), &inputs, None, Some(pending),
                    )?;
                }
            }
            Ok(())
        })
    }

    pub(super) fn invocation_settings(
        &self,
        outer: &Access<'_>,
        block: &catalog::BlockFunction,
        caller: &variables::SessionSettings,
    ) -> error::Result<variables::SessionSettings> {
        let mut settings = caller.clone();
        let mut options = Vec::with_capacity(block.config.len());
        for item in &block.config {
            let (name, raw) = item.split_once('=').ok_or(catalog::Error::InvalidCatalog)?;
            let key = Self::session_key(name.as_bytes())?;
            let value = Self::parse_parameter(&settings, key, raw)?;
            options.push((key, value));
        }
        settings.enter_function(options);
        if block.definer {
            let resolver = outer.resolver()?;
            let user = resolver.user_name(block.role)?;
            let (id, superuser) = resolver.role_identity(&user)?;
            if id != block.role {
                return Err(catalog::Error::RoleNotFound.into());
            }
            settings.set_identity(false, Some((id.0, user, superuser)), false, true);
        }
        Ok(settings)
    }

    // EXECUTE is checked against the caller by block_function. Keep the
    // effective user confined to this invocation, including on errors.
    pub(super) fn run_sql_body(
        &self,
        outer: &Access<'_>,
        block: &catalog::BlockFunction,
        args: &[ScalarValue],
        commands: &[parser::RoutineCommand],
        pending: Option<&mut DeferredChecks>,
        parent: &functions::AttemptSettings,
    ) -> error::Result<ScalarValue> {
        let tx = outer.owner.ok_or_else(sql_error::unsupported)?;
        let caller = outer.settings.map_or(self.execution_settings(), |(_, settings)| settings);
        let settings = self.invocation_settings(outer, block, parent.borrow().as_deref().unwrap_or(caller))?;
        let local = RefCell::new(Some(Box::new(settings.clone())));
        let path = self.path_for(&settings);
        let access = Access {
            path,
            settings: Some((self.config.as_ref(), &settings)),
            reads: outer.reads,
            statement_settings: Some(&local),
            ..self.access_for(Some(tx), None)?
        };
        let start = self.notices.borrow().len();
        // Keep events local until the complete routine has succeeded.
        let checks = RefCell::default();
        let result = self.with_execution_role(tx, block.role, || {
            self.run_sql_commands(&access, block, args, commands, &checks)
        });
        if matches!(settings.get(variables::Key::ClientMinMessages),
            Some(variables::Value::Text(level)) if level.eq_ignore_ascii_case("error"))
        {
            self.notices.borrow_mut().truncate(start);
        }
        let value = result?;
        let checks = checks.into_inner();
        if let Some(pending) = pending {
            pending.append(checks);
        } else {
            checks.validate(self, &self.instance, tx, access.path)?;
        }
        let mut updated = local.into_inner().ok_or_else(sql_error::invalid_row)?;
        updated.exit_function();
        parent.replace(Some(updated));
        Ok(value)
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
                crate::Statement::Session(crate::SessionCommand::Cursor(node))
                    if (!last || result == Oid::VOID) && node.cursor_query().is_some()
                        && !node.cursor_hold() && !node.contains_query_lock() => {}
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
        commands: &[parser::RoutineCommand],
        checks: &RefCell<DeferredChecks>,
    ) -> error::Result<ScalarValue> {
        let mut result = ScalarValue::NULL;
        for (index, step) in commands.iter().enumerate() {
            let value = match step {
                parser::RoutineCommand::Sql(sql) => self.run_routine_statement(
                    access,
                    block,
                    sql,
                    args,
                    checks,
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
        block: &catalog::BlockFunction,
        source: &[u8],
        args: &[ScalarValue],
        checks: &RefCell<DeferredChecks>,
    ) -> error::Result<ScalarValue> {
        let function = &block.definition;
        let parsed = parse(source, self.compile_settings())?;
        match parsed.classify()? {
            crate::Statement::Select { explain: None, .. } => {
                let tx = access.owner.ok_or_else(sql_error::unsupported)?;
                let probe = self.cancellation_probe();
                let control = self.nested_control(tx, &probe)?;
                // Routine options change the environment, not argument resolution.
                self.function_query(access, source, &block.name, &block.names, &function.args, &function.result,
                    Some((args, control)), None, Some(checks))?.ok_or_else(sql_error::invalid_row)
            }
            crate::Statement::Session(crate::SessionCommand::Cursor(node)) => {
                if self.active.is_none() {
                    return Err(sql_error::Diagnostic::error(sql_error::SqlState::NO_ACTIVE_SQL_TRANSACTION,
                        "DECLARE CURSOR can only be used in transaction blocks").into());
                }
                let types = function.args.iter().cloned().map(Some).collect::<Vec<_>>();
                self.declare_nested_cursor(node, source, access, Parameters::Prepared(&types), args)?;
                Ok(ScalarValue::binary(Default::default()))
            }
            crate::Statement::Write(write) => {
                let types = function.args.iter().cloned().map(Some).collect::<Vec<_>>();
                let tx = access.owner.ok_or_else(sql_error::unsupported)?;
                let probe = self.cancellation_probe();
                let control = self.nested_control(tx, &probe)?;
                NestedSql::new(self, tx, control).write(
                    &mut checks.borrow_mut(),
                    write,
                    (Parameters::Prepared(&types), args),
                )?;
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
                    .as_role(block.role);
                let probe = self.cancellation_probe();
                let control = self.nested_control(tx, &probe)?;
                NestedSql::new(self, tx, control).utility(
                    &ddl,
                    command,
                    &mut notices,
                    &mut None,
                    &mut checks.borrow_mut(),
                )?;
                self.notices.borrow_mut().extend(notices.0);
                Ok(ScalarValue::binary(Default::default()))
            }
            _ => Err(sql_error::unsupported()),
        }
    }
}
