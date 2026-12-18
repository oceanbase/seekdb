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
use super::{Ddl, DdlStatement, Notices, Session};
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

pub(super) fn execute(
    session: &Session,
    tx: &engine::Transaction,
    ddl: &Ddl<'_>,
    resolver: Resolver<'_, '_>,
    syntax: StatementTrigger<'_>,
    notices: &mut Notices,
) -> error::Result<&'static str> {
    match syntax {
        StatementTrigger::Function {
            name,
            source,
            replace,
        } => {
            let target = resolver.creation_target(object(name)?)?;
            let source = text(source)?;
            let commands = if let Some(body) = parser::transition_loop(source) {
                catalog::TriggerProgram::TransitionLoop {
                    parts: super::routine::notice_parts(&body.format, body.fields.len())?,
                    fields: body.fields, table: body.table, info: body.info,
                }
            } else {
                parser::trigger_program(source).map(catalog::TriggerProgram::Statement)
                .or_else(|| parser::row_trigger_inserts(source).map(catalog::TriggerProgram::UpdateRow))
                .or_else(|| parser::anonymous_block(source.as_bytes(), parser::StackBounds {
                    low: 0, high: usize::MAX,
                }).map(|_| catalog::TriggerProgram::Block(source.into())))
                .ok_or_else(|| {
                Diagnostic::error(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "unsupported PL/pgSQL trigger body",
                )
            })?
            };
            ddl.create_trigger_function(target, source.into(), &commands, replace)?;
            Ok("CREATE FUNCTION")
        }
        StatementTrigger::Create {
            timing, replace,
            name,
            table,
            function,
            event,
            columns,
            old_table,
            condition,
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
            let arguments = arguments.iter().map(|node| text(node.as_text())).collect::<error::Result<Vec<_>>>()?;
            let columns = columns.iter().map(|node| text(node.as_text())).collect::<error::Result<Vec<_>>>()?;
            if let Some((source, expr)) = condition {
                let table = target.open()?;
                let columns = table.codec().columns();
                if event & 2 != 0 && columns.iter().any(|column| column.generated) {
                    if let Some((row, field)) = expr.find_row_reference(b"new", |name|
                        columns.iter().any(|c| c.generated && c.name == name)) {
                        let mut report = Diagnostic::error(SqlState::INVALID_OBJECT_DEFINITION,
                            "BEFORE trigger's WHEN condition cannot reference NEW generated columns")
                            .at_offset(row.span().start);
                        report.diagnostic.detail = Some(match field {
                            Some(field) => format!(r#"Column "{}" is a generated column."#, text(field.as_text())?),
                            None => "A whole-row reference is used and the table contains generated columns.".into(),
                        });
                        return Err(report.into());
                    }
                }
                session.validate_row_condition(tx, &table, event, text(source)?)?;
            }
            let condition = condition.map(|(source, _)| text(source)).transpose()?;
            ddl.create_trigger(target.name(), text(name)?, oid, event, &arguments,
                old_table.map(text).transpose()?, &columns, condition, replace, timing.map(crate::ddl::definition::key_timing))?;
            Ok("CREATE TRIGGER")
        }
        StatementTrigger::Drop {
            name,
            table,
            if_exists,
        } => {
            let name = text(name)?;
            let Some(target) = super::member_owner(resolver, object(table)?, if_exists, notices)? else {
                return Ok("DROP TRIGGER");
            };
            if !ddl.drop_trigger(target, name)? {
                let kind = if if_exists { "relation" } else { "table" };
                let message = format!(r#"trigger "{name}" for {kind} "{}" does not exist"#, target.table);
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

pub(super) fn image_expression(node: &parser::Node) -> Option<catalog::ImageExpression> {
    use parser::BinaryOperator::*;
    use sql_types::postgres::Comparison;
    let image = |value: &parser::Node| match value.column_path()? {
        [name] if name.as_text() == b"old" => Some(true),
        [name] if name.as_text() == b"new" => Some(false),
        _ => None,
    };
    if let Some(old) = image(node) {
        return Some(catalog::ImageExpression::Row { old });
    }
    let (op, left, right) = node.binary_expression()?;
    let op = match op {
        Equal => Comparison::Eq, NotEqual => Comparison::Ne,
        Less => Comparison::Lt, LessEqual => Comparison::Le,
        Greater => Comparison::Gt, GreaterEqual => Comparison::Ge,
        _ => return None,
    };
    let (a, b) = (left.row_expression()?, right.row_expression()?);
    if a.len() != b.len() || a.is_empty() { return None; }
    let pairs = a.iter().zip(b).map(|(x,y)| Some((image(x)?, image(y)?))).collect::<Option<_>>()?;
    Some(catalog::ImageExpression::Compare { op, pairs })
}

impl Session {
    pub(crate) fn evaluate_rule(
        &self, tx: &engine::Transaction, expression: &scalar::PhysicalExpr, row: &[values::ScalarValue],
    ) -> error::Result<values::ScalarValue> {
        let mut access = self.read_access()?;
        access.owner = Some(tx);
        access.snapshot = self.instance.engine().snapshot(Some(tx))?;
        super::super::functions::Calls::new(self, &access).evaluate(|context| {
            Ok(expression.evaluate_with_context(row,context)?)
        })
    }

    pub(in crate::session) fn prepare_row_actions(
        &self,
        access: &crate::rows::Access<'_>,
        writer: &mut crate::rows::Writer<'_>,
        source: &catalog::Relation,
        event: catalog::TriggerEvent,
        binding: Option<&crate::rows::BindingId>,
    ) -> error::Result<()> {
        use crate::rows::{RowInput, RowAction};
        let mut actions = Vec::new();
        writer.update_rule = None;
        writer.suppress.clear();
        if source.has_rules {
            let ids = source.codec().columns().iter().map(|c| c.id).collect::<Vec<_>>();
            if let Some(rule) = access.resolver()?.table_update_rule(source.oid(), event)? {
                if writer.returned.is_some() || source.has_descendants() { return Err(sql_error::unsupported()); }
                let slot = |id| ids.iter().position(|&column| column == id).ok_or(catalog::Error::InvalidCatalog);
                let key = slot(rule.key.ok_or(catalog::Error::InvalidCatalog)?.0)?;
                let mut fields = Vec::new();
                for (id, mut expr) in rule.assignments {
                    source.virtual_columns().expand_row(&mut expr);
                    for oid in expr.called_functions() { access.resolver()?.require_execute(oid)?; }
                    fields.push((slot(id)?, codegen::row_expression(&expr, &ids)?));
                }
                writer.update_rule = Some(crate::rows::KeyUpdate { key, fields });
            }
            let delete = matches!(event, catalog::TriggerEvent::Delete);
            for rule in access.resolver()?.row_rules(source.oid(), event)? {
                let mut fields = Vec::new();
                for (old, mut expr) in rule.fields {
                    source.virtual_columns().expand_row(&mut expr);
                    let program = codegen::row_expression(&expr, &ids).map_err(|_| sql_error::unsupported())?;
                    fields.push((old, program));
                }
                if let Some(dest) = rule.target {
                    let target = access.rule_target(&dest, delete)?;
                    let mut projection = Vec::new();
                    for (id, (old, program)) in dest.columns.into_iter().zip(fields) {
                        let slot = target.codec().columns().iter().position(|c| c.id == id)
                            .ok_or(catalog::Error::InvalidCatalog)?;
                        projection.push((slot, old, program));
                    }
                    let input = if delete {
                        let [(slot, true, key)]: [_; 1] = projection.try_into().map_err(|_| sql_error::invalid_row())? else {
                            return Err(sql_error::invalid_row());
                        };
                        RowInput::Delete { slot, key, seen: Default::default() }
                    } else {
                        RowInput::Rule(projection)
                    };
                    actions.push((false, Vec::new(), target, input));
                } else {
                    writer.suppress.extend(fields);
                }
            }
        }
        for trigger in source.row_triggers(event) {
            if matches!(trigger.program, catalog::TriggerProgram::Block(_) | catalog::TriggerProgram::SuppressRedundantUpdates) {
                if matches!(event, catalog::TriggerEvent::Truncate) {
                    return Err(sql_error::unsupported());
                }
                continue;
            }
            let catalog::TriggerProgram::UpdateRow(inserts) = &trigger.program else {
                return Err(sql_error::unsupported());
            };
            let oid = access.resolver()?.type_oid(Some(&source.schema_name), &source.name)?
                .ok_or(catalog::Error::InvalidCatalog)?;
            let row_type=sql_types::SqlType::composite(oid).ok_or_else(sql_error::unsupported)?;
            for (sql, old) in inserts {
                let parsed = super::super::parse(sql.as_bytes(), self.compile_settings())?;
                let crate::Statement::Write(write) = parsed.classify()? else {
                    return Err(sql_error::unsupported());
                };
                let types = [Some(row_type.clone())];
                let plan = super::super::compile_write(access, write, binding::state::Parameters::Prepared(&types))?;
                let target = access.resolve(&plan.table)?;
                if target.has_triggers() || source.oid() == target.oid() {
                    return Err(sql_error::unsupported());
                }
                actions.push((trigger.before(), trigger.columns.clone(), target, RowInput::Record { old: *old, plan }));
            }
        }
        if let Some(binding) = binding {
            for action in &access.binding(binding)?.update_actions {
                actions.push((false, Vec::new(), action.target.clone(), RowInput::Projection(action.clone())));
            }
        }
        for (before, columns, target, input) in actions {
            let mut nested = writer.nested();
            if let RowInput::Record { plan, .. } = &input {
                nested.details.clone_from(&plan.details);
            }
            nested.prepare_references(self.instance.catalog()?, &target)?;
            writer.row_actions.push(RowAction { before, columns, input, target, writer: nested });
        }
        Ok(())
    }

    pub(in crate::session) fn fire_triggers(
        &self,
        writer: &crate::rows::Writer<'_>,
        table: &catalog::Relation,
        event: catalog::TriggerEvent,
        before: bool,
        pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<()> {
        let tx = writer.tx;
        let mut reports = writer.transitions.iter();
        for action in table.statement_triggers(event, before) {
            if let catalog::TriggerProgram::TransitionLoop { info, .. } = &action.program {
                let report = reports.next().ok_or(catalog::Error::InvalidCatalog)?;
                let severity = if *info { "INFO" } else { "NOTICE" };
                for message in &report.messages {
                    self.notices.borrow_mut().push(super::super::Notice::new(
                        severity, SqlState::SUCCESSFUL_COMPLETION, message.clone(),
                    ));
                }
                continue;
            }
            self.fire_utility_trigger(tx, table, action, pending)?;
        }
        Ok(())
    }

    pub(super) fn fire_truncate(
        &self,
        tx: &engine::Transaction,
        oid: catalog::Oid,
        before: bool,
        pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<()> {
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let table = self.instance.catalog()?.resolver(&snapshot)
            .with_search_path(self.search_path()).cascade_target(oid)?;
        for action in table.statement_triggers(catalog::TriggerEvent::Truncate, before) {
            if let catalog::TriggerProgram::Block(source) = &action.program {
                self.run_truncate_block(tx, &table, source, before, &action.arguments, pending)?;
            } else {
                self.fire_utility_trigger(tx, &table, action, pending)?;
            }
        }
        Ok(())
    }

    fn fire_utility_trigger(
        &self,
        tx: &engine::Transaction,
        table: &catalog::Relation,
        action: &catalog::StatementTrigger,
        pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<()> {
        let label = &action.function;
        let catalog::TriggerProgram::Statement(commands) = &action.program else {
            return Err(sql_error::unsupported());
        };
        for (line, sql) in commands {
            let result = (|| -> error::Result<()> {
                let parsed = super::super::parse(sql.as_bytes(), self.compile_settings())?;
                let crate::Statement::Ddl(command) = parsed.classify()? else {
                    return Err(sql_error::unsupported());
                };
                if !matches!(
                    command,
                    DdlStatement::CreateTable(_)
                        | DdlStatement::CreatePartition { .. }
                        | DdlStatement::Comment(..)
                        | DdlStatement::CommentDomainConstraint(..)
                        | DdlStatement::CreateDomain(..)
                ) && !matches!(&command, DdlStatement::AlterTable { actions, .. } if actions.partition_membership()) {
                    return Err(sql_error::unsupported());
                }
                let ddl = self.ddl_context(tx)?.within_statement(table.oid());
                self.stage_utility(&ddl, command, &mut super::Notices::default(), &mut None,
                    pending)?;
                Ok(())
            })();
            if let Err(err) = result {
                if engine::transaction_failure(&err).is_some() {
                    return Err(err);
                }
                let mut diagnostic = crate::diagnostic::into_diagnostic(err)?;
                diagnostic.context = Some(format!("SQL statement \"{sql}\"\nPL/pgSQL function {label}() line {line} at EXECUTE"));
                return Err(diagnostic.into());
            }
        }
        Ok(())
    }
}
