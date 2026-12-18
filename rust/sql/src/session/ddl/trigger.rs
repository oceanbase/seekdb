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

//! Trigger DDL and binding of stored rule actions.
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

fn validate_target<'a>(
    target: &catalog::ResolvedRelation<'_, '_>, event: i64, references: &[parser::TransitionName<'a>],
    columns: bool, condition: bool, constraint: bool,
) -> error::Result<(Option<&'a str>, Option<&'a str>)> {
    use sql_error::SqlState as State;
    let unsupported = |message: &str| Diagnostic::error(State::FEATURE_NOT_SUPPORTED, message.to_owned());
    let invalid = |message: &str| Diagnostic::error(State::INVALID_OBJECT_DEFINITION, message.to_owned());
    let relation_error = |state, kind, detail: &str| {
        let mut report = Diagnostic::error(state, format!(r#""{}" is a {kind}"#, target.name().table));
        report.detail = Some(detail.to_owned());
        report
    };
    let row = event & 1 != 0;
    let instead = event & 64 != 0;
    if target.is_view() {
        if row && !instead {
            return Err(relation_error(State::WRONG_OBJECT_TYPE, "view",
                "Views cannot have row-level BEFORE or AFTER triggers.").into());
        }
        if event & 32 != 0 {
            return Err(relation_error(State::WRONG_OBJECT_TYPE, "view", "Views cannot have TRUNCATE triggers.").into());
        }
    } else if instead {
        return Err(relation_error(State::WRONG_OBJECT_TYPE, "table", "Tables cannot have INSTEAD OF triggers.").into());
    }
    if row && event & 32 != 0 {
        return Err(unsupported("TRUNCATE FOR EACH ROW triggers are not supported").into());
    }
    if instead {
        if !row { return Err(unsupported("INSTEAD OF triggers must be FOR EACH ROW").into()); }
        if condition { return Err(unsupported("INSTEAD OF triggers cannot have WHEN conditions").into()); }
        if columns { return Err(unsupported("INSTEAD OF triggers cannot have column lists").into()); }
    }
    if references.is_empty() { return Ok((None, None)); }
    if constraint { return Err(sql_error::syntax()); }
    if row && target.is_partitioned_table() {
        return Err(relation_error(State::FEATURE_NOT_SUPPORTED, "partitioned table",
            "ROW triggers with transition tables are not supported on partitioned tables.").into());
    }
    if references.iter().any(|r| matches!(r, parser::TransitionName::Row)) {
        let mut report = unsupported("ROW variable naming in the REFERENCING clause is not supported");
        report.hint = Some("Use OLD TABLE or NEW TABLE for naming transition tables.".into());
        return Err(report.into());
    }
    if target.is_view() {
        return Err(relation_error(State::WRONG_OBJECT_TYPE, "view", "Triggers on views cannot have transition tables.").into());
    }
    if row && !target.parent_oids()?.is_empty() {
        return Err(unsupported("ROW triggers with transition tables are not supported on partitions").into());
    }
    if row && target.is_ordinary_child()? {
        return Err(unsupported("ROW triggers with transition tables are not supported on inheritance children").into());
    }
    if event & 2 != 0 { return Err(invalid("transition table name can only be specified for an AFTER trigger").into()); }
    if event & 32 != 0 { return Err(unsupported("TRUNCATE triggers with transition tables are not supported").into()); }
    if (event & 28).count_ones() > 1 {
        return Err(unsupported("transition tables cannot be specified for triggers with more than one event").into());
    }
    if columns { return Err(unsupported("transition tables cannot be specified for triggers with column lists").into()); }
    let (mut old, mut new) = (None, None);
    for reference in references {
        match reference {
            parser::TransitionName::Old(name) => {
                if event & 4 != 0 { return Err(invalid("OLD TABLE can only be specified for a DELETE or UPDATE trigger").into()); }
                if old.replace(text(name)?).is_some() { return Err(invalid("OLD TABLE cannot be specified multiple times").into()); }
            }
            parser::TransitionName::New(name) => {
                if event & 8 != 0 { return Err(invalid("NEW TABLE can only be specified for an INSERT or UPDATE trigger").into()); }
                if new.replace(text(name)?).is_some() { return Err(invalid("NEW TABLE cannot be specified multiple times").into()); }
            }
            parser::TransitionName::Row => unreachable!(),
        }
    }
    if old == new { return Err(invalid("OLD TABLE name and NEW TABLE name cannot be the same").into()); }
    Ok((old, new))
}

pub(super) fn execute(
    session: &Session,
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
            definer,
        } => {
            let target = resolver.creation_target(object(name)?)?;
            let source = text(source)?;
            parser::anonymous_block(source.as_bytes(), parser::StackBounds {
                low: 0, high: usize::MAX,
            }).ok_or_else(|| Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED, "unsupported PL/pgSQL trigger body",
            ))?;
            ddl.create_trigger_function(target, source.into(), replace, definer)?;
            Ok("CREATE FUNCTION")
        }
        StatementTrigger::Create {
            constraint, replace,
            name,
            table,
            function,
            event,
            columns,
            references,
            condition,
            arguments,
        } => {
            let (timing, linked) = if let Some(constraint) = constraint {
                if replace {
                    return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                        "CREATE OR REPLACE CONSTRAINT TRIGGER is not supported").at_offset(0).into());
                }
                if let Some((offset, message)) = constraint.conflict {
                    return Err(Diagnostic::error(SqlState::SYNTAX_ERROR, message).at_offset(offset).into());
                }
                if let Some((offset, property)) = constraint.unsupported {
                    return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                        format!("constraint triggers cannot be marked {property}")).at_offset(offset).into());
                }
                let linked = constraint.from.map(|source| {
                    let name = object(source)?;
                    let relation = resolver.relation(name)?
                        .ok_or_else(|| crate::diagnostic::missing_relation(name.table))?;
                    Ok::<_, error::Error>(relation.name())
                }).transpose()?;
                (Some(constraint.timing), linked)
            } else { (None, None) };
            let target = resolver
                .relation(object(table)?)?
                .ok_or(catalog::Error::TableNotFound)?;
            let (old_table, new_table) = validate_target(
                &target, event, &references, !columns.is_empty(), condition.is_some(), timing.is_some(),
            )?;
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
            for (index, column) in columns.iter().enumerate() {
                if columns[..index].contains(column) {
                    return Err(Diagnostic::error(SqlState::DUPLICATE_COLUMN,
                        format!(r#"column "{column}" specified more than once"#)).into());
                }
            }
            let mut input = None;
            if let Some((_, expr)) = condition.filter(|_| event & 1 != 0) {
                for (mask, image, operation) in [(4, "old", "INSERT"), (8, "new", "DELETE")] {
                    if event & mask != 0 {
                        if let Some((row, _)) = expr.find_row_reference(image.as_bytes(), |_| true) {
                            return Err(Diagnostic::error(SqlState::INVALID_OBJECT_DEFINITION,
                                format!("{operation} trigger's WHEN condition cannot reference {} values", image.to_uppercase()))
                                .at_offset(row.span().start).into());
                        }
                    }
                }
                if event & 2 != 0 {
                    if let Some((row, Some(_))) = expr.find_row_reference(b"new", catalog::is_system_column) {
                        return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                            "BEFORE trigger's WHEN condition cannot reference NEW system columns")
                            .at_offset(row.span().start).into());
                    }
                }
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
                input = Some((table.metadata(), target.name().table.as_bytes()));
            }
            if let Some((_, expr)) = condition.filter(|_| event & 1 == 0) {
                for name in ["old", "new"] {
                    if let Some((row, _)) = expr.find_row_reference(name.as_bytes(), |_| true) {
                        return Err(Diagnostic::error(SqlState::INVALID_OBJECT_DEFINITION,
                            "statement trigger's WHEN condition cannot reference column values")
                            .at_offset(row.span().start).into());
                    }
                }
            }
            let condition = condition.map(|(_, expr)| {
                let lookup = binding::state::Binder::simple(resolver);
                let context = session.compile_settings().binding(target.name().schema.as_bytes(), false);
                binding::bind_trigger_condition(expr, input, context, &lookup)
            }).transpose()?;
            ddl.create_trigger(target.name(), text(name)?, &catalog::TriggerDefinition {
                function: oid, linked, event, arguments: &arguments, old_table, new_table, columns: &columns,
                condition: condition.as_ref(),
                replace, timing: timing.map(crate::ddl::definition::key_timing),
            })?;
            Ok("CREATE TRIGGER")
        }
        StatementTrigger::Rename { name, table, dest } => {
            let target = super::member_owner(resolver, object(table)?, false, notices)?
                .ok_or_else(sql_error::invalid_row)?;
            ddl.rename_trigger(target, text(name)?, text(dest)?)?;
            Ok("ALTER TRIGGER")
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
                    actions.push((target, input));
                } else {
                    writer.suppress.extend(fields);
                }
            }
        }
        if let Some(binding) = binding {
            for action in &access.binding(binding)?.update_actions {
                actions.push((action.target.clone(), RowInput::Projection(action.clone())));
            }
        }
        for (target, input) in actions {
            let mut nested = writer.nested();
            nested.prepare_references(self.instance.catalog()?, &target)?;
            writer.row_actions.push(RowAction { input, target, writer: nested });
        }
        Ok(())
    }
}
