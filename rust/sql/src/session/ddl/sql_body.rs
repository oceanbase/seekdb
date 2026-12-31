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

    // EXECUTE is checked against the caller by block_function. Keep the
    // effective user confined to this invocation, including on errors.
    fn with_sql_invocation(
        &self,
        outer: &Access<'_>,
        block: &catalog::BlockFunction,
        pending: Option<&mut DeferredChecks>,
        parent: &functions::AttemptSettings,
        run: impl FnOnce(&Access<'_>, &RefCell<DeferredChecks>) -> error::Result<ScalarValue>,
    ) -> error::Result<ScalarValue> {
        let tx = outer.owner.ok_or_else(sql_error::unsupported)?;
        let caller = outer.settings.map_or(self.execution_settings(), |(_, settings)| settings);
        let settings = self.function_parameters(outer, block, parent.borrow().as_deref().unwrap_or(caller))?;
        let role = Oid(settings.current_role());
        let frame = InvocationSettings::function(parent, settings.clone());
        let path = self.path_for(&settings);
        let access = Access {
            path,
            settings: Some((self.config.as_ref(), &settings)),
            reads: outer.reads,
            transaction_micros: Some(self.transaction_timestamp),
            statement_settings: Some(frame.changes()),
            ..self.access_for(Some(tx), None)?
        };
        let start = self.notices.borrow().len();
        // Keep events local until the complete routine has succeeded.
        let checks = RefCell::default();
        let result = self.with_routine_role(tx, role, block.definer, || run(&access, &checks));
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
        frame.finish()?;
        Ok(value)
    }

    pub(super) fn run_sql_expression(
        &self,
        outer: &Access<'_>,
        block: &catalog::BlockFunction,
        expr: &query::Expr,
        args: &[ScalarValue],
        pending: Option<&mut DeferredChecks>,
        parent: &functions::AttemptSettings,
    ) -> error::Result<ScalarValue> {
        let ids: Vec<_> = (1..=block.definition.args.len() as u64).collect();
        let program = plan_builder::build_session_expression(expr, &ids)
            .map_err(|_| sql_error::unsupported())?;
        self.with_sql_invocation(outer, block, pending, parent, |access, checks| {
            let resolver = access.resolver()?;
            for oid in expr.called_functions() {
                resolver.require_execute(oid)?;
            }
            let value = functions::Calls::new(self, access)
                .with_checks(checks)
                .evaluate(|eval| Ok(program.evaluate_with_context(args, eval)?))?;
            Ok(if block.definition.result.oid() == Oid::VOID {
                ScalarValue::NULL
            } else {
                value
            })
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_sql_body(
        &self,
        outer: &Access<'_>,
        block: &catalog::BlockFunction,
        args: &[ScalarValue],
        commands: &[parser::RoutineCommand],
        rows: Option<&mut Vec<Vec<ScalarValue>>>,
        pending: Option<&mut DeferredChecks>,
        parent: &functions::AttemptSettings,
    ) -> error::Result<ScalarValue> {
        self.with_sql_invocation(outer, block, pending, parent, |access, checks| {
            self.run_sql_commands(access, block, args, commands, rows, checks)
        })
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

    fn run_sql_commands(
        &self,
        access: &Access<'_>,
        block: &catalog::BlockFunction,
        args: &[ScalarValue],
        commands: &[parser::RoutineCommand],
        mut rows: Option<&mut Vec<Vec<ScalarValue>>>,
        checks: &RefCell<DeferredChecks>,
    ) -> error::Result<ScalarValue> {
        let resolver = access.resolver()?;
        let result_type = &block.definition.result;
        let result_layout = sql_spi::RecordLayouts::capture([result_type], |oid| {
            Ok(resolver.composite_slots(oid)?)
        })?;
        let mut result = ScalarValue::NULL;
        for (index, step) in commands.iter().enumerate() {
            let value = match step {
                parser::RoutineCommand::Sql(sql) => {
                    if index + 1 == commands.len() && block.definition.returns_set {
                        let tx = access.owner.ok_or_else(sql_error::unsupported)?;
                        let mut view = access.with_common(&[]);
                        view.snapshot = self.instance.engine().catalog_snapshot(tx)?;
                        let probe = self.cancellation_probe();
                        let control = self.nested_control(tx, &probe)?;
                        self.function_query(
                            &view,
                            &block.name,
                            sql,
                            &block.names,
                            &block.definition.args,
                            &block.definition.result,
                            Some((args, control)),
                            rows.take(),
                            Some(checks),
                        )
                        .and_then(|value| value.ok_or_else(sql_error::invalid_row))
                    } else if index + 1 == commands.len()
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
                            checks,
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
        view.snapshot = self.instance.engine().catalog_snapshot(tx)?;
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
                    column.sql_type = Some(
                        column
                            .expression
                            .try_return_type()
                            .unwrap_or(&function.result)
                            .clone(),
                    );
                }
                let plan = analyzed.plan(current)?;
                self.check_worker_read(access, &plan)?;
                self.routine_records.borrow_mut().bind(block.oid, source, &plan, current)?;
                let probe = self.cancellation_probe();
                let control = self.nested_control(tx, &probe)?;
                let value = functions::Calls::new(self, access)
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
                    })?;
                if result != Oid::VOID && function.result.is_domain() {
                    functions::Calls::new(self, access)
                        .with_checks(checks)
                        .invoke(
                            sql_types::postgres::routines::SessionFunction::DomainInput(
                                function.result.oid(),
                                None,
                            ),
                            std::slice::from_ref(&value),
                        )?;
                }
                Ok(value)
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
                let tx = access.owner.ok_or_else(sql_error::unsupported)?;
                let probe = self.cancellation_probe();
                let control = self.nested_control(tx, &probe)?;
                let mut nested = NestedSql::new(self, tx, control);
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
