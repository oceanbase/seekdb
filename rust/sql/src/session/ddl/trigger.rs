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

//! CREATE, ALTER and DROP TRIGGER.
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
            body,
            replace,
            definer,
        } => {
            let target = resolver.creation_target(object(name)?)?;
            let program = match body {
                parser::TriggerBody::Block(source) => {
                    parser::anonymous_block(source, parser::StackBounds {
                        low: 0, high: usize::MAX,
                    }).ok_or_else(|| Diagnostic::error(
                        SqlState::FEATURE_NOT_SUPPORTED, "unsupported PL/pgSQL trigger body",
                    ))?;
                    catalog::TriggerProgram::Block(text(source)?.into())
                }
                parser::TriggerBody::Native { library, symbol } => {
                    if !session.execution_settings().superuser() {
                        return Err(Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
                            "permission denied for language c").into());
                    }
                    let library = text(library)?;
                    let symbol = match symbol {
                        None | Some(b"-") => target.table,
                        Some(value) => text(value)?,
                    };
                    session.validate_native_trigger(ddl.storage().transaction(), library, symbol)?;
                    catalog::TriggerProgram::Native { library: library.into(), symbol: symbol.into() }
                }
            };
            ddl.create_trigger_function(target, program, replace, definer)?;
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
