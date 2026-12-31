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
use super::{invocation::InvocationSettings, Notices, Session};
use crate::rows::DeferredChecks;
use crate::session::{functions, nested::NestedSql, parse, Access, Parameters};
use catalog::Oid;
use sql_types::postgres::routines::Volatility;
use std::cell::RefCell;
use std::num::NonZeroUsize;
use values::ScalarValue;

impl Session {
    pub(super) fn call_procedure(
        &self,
        access: &Access<'_>,
        target: &parser::TableNameSyntax<'_>,
        arguments: &[parser::Node],
        parameters: (binding::state::Parameters<'_>, &[ScalarValue]),
        checks: &RefCell<DeferredChecks>,
    ) -> error::Result<Option<crate::session::QueryRows>> {
        let name = binding::declaration::object_name(target)?;
        let expression = binding::bind_procedure(
            access.resolver()?,
            name,
            target.table.span().start,
            arguments,
            parameters.0,
            self.compile_settings().binding(b"", false),
        )?;
        let call =
            plan_builder::build_session_expression(&expression, &[]).map_err(|_| sql_error::unsupported())?;
        let value = functions::Calls::new(self, access)
            .with_checks(checks)
            .evaluate(|eval| Ok(call.evaluate_with_values(&[], parameters.1, eval)?))?;
        let fields = expression.output_fields();
        if fields.is_empty() {
            return Ok(None);
        }
        let resolver = access.resolver()?;
        let mut columns = Vec::new();
        let mut types = Vec::new();
        for (label, oid) in fields {
            let ty = resolver.function_type(oid)?;
            types.push(ty.clone());
            columns.push(crate::SelectColumn {
                procedure_labels: None,
                descriptor: sql_types::ColumnDesc::new(ty, true),
                display_length: None,
                computed: true,
                primary_key: false,
                schema: Vec::new(),
                table: Vec::new(),
                original_table: Vec::new(),
                name: label.as_bytes().to_vec(),
                original_name: Vec::new(),
            });
        }
        let row = physical_expr::record::expand(&value, types)?;
        Ok(Some((columns, vec![row])))
    }

    /// Run a body as its effective user with its SET options.
    // EXECUTE is checked against the caller by block_function. Keep the
    // effective user confined to this invocation, including on errors.
    pub(super) fn with_routine_frame(
        &self,
        outer: &Access<'_>,
        block: &catalog::BlockFunction,
        pending: Option<&mut DeferredChecks>,
        parent: &functions::AttemptSettings,
        run: impl FnOnce(
            &Access<'_>,
            &mut DeferredChecks,
            &functions::AttemptSettings,
        ) -> error::Result<ScalarValue>,
    ) -> error::Result<ScalarValue> {
        let tx = outer.owner.ok_or_else(sql_error::unsupported)?;
        let caller = outer
            .settings
            .map_or(self.execution_settings(), |(_, settings)| settings);
        let settings =
            self.function_parameters(outer, block, parent.borrow().as_deref().unwrap_or(caller))?;
        let role = Oid(settings.current_role());
        let frame = InvocationSettings::function(parent, settings.clone());
        // Only a volatile function sees changes made by the calling statement.
        let current = if block.definition.volatility == Volatility::Volatile {
            self.access_for(Some(tx), None)?
        } else {
            outer.with_common(&[])
        };
        let access = Access {
            path: self.path_for(&settings),
            trusted_names: false,
            settings: Some((self.config.as_ref(), &settings)),
            transition_tables: &[],
            reads: outer.reads,
            transaction_micros: Some(self.transaction_timestamp),
            statement_settings: Some(frame.changes()),
            ..current
        };
        let start = self.notices.borrow().len();
        // Keep events local until the complete routine has succeeded.
        let mut checks = DeferredChecks::default();
        let result = self.with_routine_role(tx, role, block.definer, || {
            run(&access, &mut checks, frame.changes())
        });
        if matches!(settings.get(variables::Key::ClientMinMessages),
            Some(variables::Value::Text(level)) if level.eq_ignore_ascii_case("error"))
        {
            self.notices.borrow_mut().truncate(start);
        }
        let value = result?;
        if let Some(pending) = pending {
            pending.append(checks);
        } else {
            checks.validate(self, &self.instance, tx, access.path)?;
        }
        frame.finish()?;
        Ok(value)
    }

    /// Evaluate a RETURN body that cannot be inlined into the calling plan.
    pub(super) fn run_sql_expression(
        &self,
        access: &Access<'_>,
        block: &catalog::BlockFunction,
        body: &query::Expr,
        args: &[ScalarValue],
        pending: &mut DeferredChecks,
    ) -> error::Result<ScalarValue> {
        // The caller needs no privilege on the functions its owner uses.
        let resolver = access.resolver()?;
        for oid in body.called_functions() {
            resolver.require_execute(oid)?;
        }
        let columns = (1..=args.len() as u64).collect::<Vec<_>>();
        let body = plan_builder::build_session_expression(body, &columns)
            .map_err(|_| sql_error::unsupported())?;
        let tx = access.owner.ok_or_else(sql_error::unsupported)?;
        let probe = self.cancellation_probe();
        let control = self.nested_control(tx, &probe)?.execution();
        let checks = RefCell::default();
        let value = functions::Calls::new(self, access)
            .with_checks(&checks)
            .evaluate(|eval| {
                Ok(body.evaluate_with_values(args, &[], eval.with_control(&control))?)
            })
            .or_else(|error| Err(Self::routine_error(error, block, 0)?))?;
        pending.append(checks.into_inner());
        Ok(value)
    }

    pub(super) fn check_volatile_write(
        volatility: Volatility,
        write: &crate::WriteSource<'_>,
    ) -> error::Result<()> {
        if volatility == Volatility::Volatile {
            return Ok(());
        }
        Err(sql_error::Diagnostic::error(
            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            format!(
                "{} is not allowed in a non-volatile function",
                write.command_tag()
            ),
        )
        .into())
    }

    fn routine_error(
        error: error::Error,
        block: &catalog::BlockFunction,
        index: usize,
    ) -> error::Result<error::Error> {
        let mut diagnostic = crate::diagnostic::into_diagnostic(error)?;
        let frame = format!("SQL function \"{}\" statement {}", block.name, index + 1);
        diagnostic.context = Some(match diagnostic.context {
            Some(inner) => format!("{inner}\n{frame}"),
            None => frame,
        });
        Ok(diagnostic.into())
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
            match parsed.classify()? {
                crate::Statement::Select { explain: None, .. } => {}
                crate::Statement::Ddl(command)
                    if command.allowed_in_sql_body() && (!last || result == Oid::VOID) => {}
                crate::Statement::Write(_) if !last || result == Oid::VOID => {}
                crate::Statement::Session(crate::SessionCommand::Cursor(node))
                    if (!last || result == Oid::VOID) && node.cursor_query().is_some()
                        && !node.cursor_hold() && !node.contains_query_lock() => {}
                _ => return Err(sql_error::unsupported()),
            }
        }
        Ok(())
    }

    pub(super) fn run_sql_commands(
        &self,
        access: &Access<'_>,
        block: &catalog::BlockFunction,
        args: &[ScalarValue],
        commands: &[parser::RoutineCommand],
        pending: &mut DeferredChecks,
    ) -> error::Result<ScalarValue> {
        let checks = RefCell::default();
        let resolver = access.resolver()?;
        let result_type = &block.definition.result;
        let result_layout = sql_spi::RecordLayouts::capture([result_type], |oid| {
            Ok(resolver.composite_slots(oid)?)
        })?;
        let mut result = ScalarValue::NULL;
        for (index, step) in commands.iter().enumerate() {
            let value = match step {
                parser::RoutineCommand::Sql(sql) => {
                    if index + 1 == commands.len()
                        && (result_type.oid() == Oid::RECORD || result_type.is_composite())
                    {
                        let tx = access.owner.ok_or_else(sql_error::unsupported)?;
                        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                        let current = self.instance.catalog()?.resolver(&snapshot);
                        result_layout.validate(|oid| Ok(current.composite_slots(oid)?))?;
                        self.sql_record_value(
                            access,
                            &block.definition,
                            sql,
                            &block.names,
                            args,
                            Some(&mut checks.borrow_mut()),
                        )
                    } else {
                        self.run_routine_statement(
                            access,
                            block,
                            sql,
                            args,
                            &checks,
                            index + 1 == commands.len(),
                        )
                    }
                }
                parser::RoutineCommand::HoldCursor => self
                    .check_restricted("create a cursor WITH HOLD")
                    .and_then(|()| Err(sql_error::unsupported())),
            };
            result = match value {
                Ok(value) => value,
                Err(error) => return Err(Self::routine_error(error, block, index)?),
            };
        }
        pending.append(checks.into_inner());
        Ok(result)
    }

    fn run_routine_statement(
        &self,
        access: &Access<'_>,
        block: &catalog::BlockFunction,
        source: &[u8],
        args: &[ScalarValue],
        checks: &RefCell<DeferredChecks>,
        last: bool,
    ) -> error::Result<ScalarValue> {
        let function = &block.definition;
        let (parsed, slots) = self.routine_statement(
            source,
            &block.names,
            &function.args,
            access.resolver()?,
            &block.name,
        )?;
        let initial = access.resolver()?;
        let tx = access.owner.ok_or_else(sql_error::unsupported)?;
        let mut view = access.with_common(&[]);
        // Earlier statements of a volatile body have changed the view.
        if function.volatility == Volatility::Volatile {
            view.snapshot = self.instance.engine().catalog_snapshot(tx)?;
        }
        let access = &view;
        let current = access.resolver()?;
        let used = slots
            .iter()
            .filter(|&&i| !args[i].is_null())
            .map(|&i| &function.args[i]);
        let inputs =
            sql_spi::RecordLayouts::capture(used, |oid| Ok(initial.composite_slots(oid)?))?;
        inputs.validate(|oid| Ok(current.composite_slots(oid)?))?;
        let types = slots
            .iter()
            .map(|&i| Some(function.args[i].clone()))
            .collect::<Vec<_>>();
        let values = slots.iter().map(|&i| args[i].clone()).collect::<Vec<_>>();
        let args = values.as_slice();
        match parsed.classify()? {
            crate::Statement::Select {
                query,
                explain: None,
            } => {
                let result = if last { function.result.oid() } else { Oid::VOID };
                let mut analyzed = crate::select::analyze_select(
                    current, b"", query,
                    crate::select::SelectPurpose::Execute(Parameters::Prepared(&types)),
                    || Ok(access),
                )?;
                if result != Oid::VOID {
                    let [column] = analyzed.query.projection.as_mut_slice() else {
                        return Err(sql_error::unsupported());
                    };
                    let binder = binding::state::Binder::simple(current);
                    column.expression = binding::assignment_expression(
                        &binder, column.expression.clone(), function.result.clone(),
                    )?;
                    column.sql_type = Some(function.result.clone());
                }
                let plan = analyzed.plan(current)?;
                self.check_worker_read(access, &plan)?;
                self.routine_records.borrow_mut().bind(block.oid, source, &plan, current)?;
                let probe = self.cancellation_probe();
                let control = self.nested_control(tx, &probe)?;
                functions::Calls::new(self, access)
                    .with_checks(checks)
                    .evaluate(|eval| {
                        let mut first = None;
                        plan.execute(
                            args,
                            access,
                            control,
                            eval,
                            |mut batches| {
                                if result == Oid::VOID {
                                    while batches.next_batch(NonZeroUsize::MIN)?.is_some() {}
                                } else if first.is_none() {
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
            crate::Statement::Session(crate::SessionCommand::Cursor(node)) => {
                if self.active.is_none() {
                    return Err(sql_error::Diagnostic::error(sql_error::SqlState::NO_ACTIVE_SQL_TRANSACTION,
                        "DECLARE CURSOR can only be used in transaction blocks").into());
                }
                self.declare_nested_cursor(node, source, access, Parameters::Prepared(&types), args)?;
                Ok(ScalarValue::binary(Default::default()))
            }
            crate::Statement::Write(write) => {
                Self::check_volatile_write(function.volatility, &write)?;
                let tx = access.owner.ok_or_else(sql_error::unsupported)?;
                let probe = self.cancellation_probe();
                let control = self.nested_control(tx, &probe)?;
                let mut nested = NestedSql::new(self, tx, control)
                    .with_trusted_names(access.trusted_names);
                if let Some(settings) = access.statement_settings {
                    nested = nested.with_settings(settings);
                }
                nested.write(
                    &mut checks.borrow_mut(),
                    write,
                    (Parameters::Prepared(&types), args),
                )?;
                Ok(ScalarValue::binary(Default::default()))
            }
            crate::Statement::Ddl(command) if command.allowed_in_sql_body() => {
                if let Some((target, arguments)) = command.procedure_call() {
                    let result = self.call_procedure(
                        access,
                        target,
                        arguments,
                        (binding::state::Parameters::Prepared(&types), args),
                        checks,
                    )?;
                    if result.is_some() {
                        return Err(sql_error::Diagnostic::error(
                            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                            "calling procedures with output arguments is not supported in SQL functions",
                        ).into());
                    }
                    return Ok(ScalarValue::binary(Default::default()));
                }
                let mut notices = Notices::default();
                let tx = access.owner.ok_or_else(sql_error::unsupported)?;
                let probe = self.cancellation_probe();
                let control = self.nested_control(tx, &probe)?;
                NestedSql::new(self, tx, control)
                    .with_settings(access.statement_settings.ok_or_else(sql_error::invalid_row)?)
                    .utility(command, &mut notices, &mut checks.borrow_mut())?;
                self.notices.borrow_mut().extend(notices.0);
                Ok(ScalarValue::binary(Default::default()))
            }
            _ => Err(sql_error::unsupported()),
        }
    }
}
