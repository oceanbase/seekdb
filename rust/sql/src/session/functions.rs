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

use super::{system_view, PreparedMetadata, QueryRows, Session, SessionCommand, Statement};
use crate::SelectColumn;
use parser::{BinaryOperator, LiteralKind, Node};
use values::{ScalarValue, ScalarValueView};
use ::sql_types::postgres::{Oid, Procedure, SessionFunction};
use ::sql_types::SqlType;

fn result_column(procedure: &Procedure, label: &[u8]) -> SelectColumn {
    system_view::column(label, procedure.result)
}

pub(super) fn describe(
    procedure: &Procedure,
    args: &[Node],
    label: &[u8],
    count: usize,
) -> error::Result<(Vec<Option<SqlType>>, Vec<SelectColumn>)> {
    let mut parameters = vec![None; count];
    for (arg, ty) in args.iter().zip(procedure.args) {
        if let Some(slot) = parameter(arg) {
            *parameters.get_mut(slot).ok_or_else(sql_error::invalid_parameters)? =
                Some(ty.sql_type());
        }
    }
    Ok((parameters, vec![result_column(procedure, label)]))
}

fn parameter(node: &Node) -> Option<usize> {
    let literal = node.literal()?;
    matches!(literal.kind, LiteralKind::Placeholder).then_some(literal.integer as usize)
}

#[derive(Clone, Copy, Default)]
struct Arguments<'a> {
    declarations: &'a [Option<SqlType>],
    values: &'a [ScalarValue],
}

impl<'a> Arguments<'a> {
    fn view(self, slot: usize) -> Option<ScalarValueView<'a>> {
        static TEXT: SqlType = Oid::TEXT.sql_type();
        let declaration = self.declarations.get(slot)?.as_ref().unwrap_or(&TEXT);
        self.values.get(slot)?.view(declaration).ok()
    }
}

fn text_value(node: &Node, values: Arguments<'_>) -> error::Result<String> {
    let bytes = if let Some(index) = parameter(node) {
        let Some(ScalarValueView::Text { bytes: text, .. }) = values.view(index) else {
            return Err(error::Error::from(sql_error::Diagnostic::error(sql_error::SqlState::DATA_EXCEPTION, "data type mismatch")));
        };
        text
    } else {
        let literal = node.literal().ok_or_else(sql_error::unsupported)?;
        if !matches!(literal.kind, LiteralKind::String) {
            return Err(error::Error::from(sql_error::Diagnostic::error(sql_error::SqlState::DATA_EXCEPTION, "data type mismatch")));
        }
        literal.text
    };
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| sql_error::invalid_row())
}

fn boolean(node: &Node, values: Arguments<'_>) -> error::Result<bool> {
    if let Some(index) = parameter(node) {
        if let Some(ScalarValueView::Signed { value, .. }) = values.view(index) {
            return Ok(value != 0);
        }
    }
    if node.literal().is_some_and(|l| matches!(l.kind, LiteralKind::String)) {
        return ::sql_types::postgres::parse_boolean(&text_value(node, values)?).ok_or_else(||
            sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TEXT_REPRESENTATION,
                "invalid input syntax for boolean").into());
    }
    node.literal()
        .filter(|l| matches!(l.kind, LiteralKind::Boolean))
        .map(|l| l.integer != 0)
        .ok_or_else(|| sql_error::Diagnostic::error(
            sql_error::SqlState::UNDEFINED_FUNCTION, "function signature does not exist").into())
}

fn backend_id(node: &Node, values: Arguments<'_>) -> error::Result<u32> {
    if let Some(index) = parameter(node) {
        return match values.view(index) {
            Some(ScalarValueView::Signed { value: id, .. }) => i32::try_from(id)
                .map(|id| id as u32)
                .map_err(|_| error::Error::from(sql_error::Diagnostic::error(sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "numeric value out of range"))),
            Some(ScalarValueView::Text { .. }) => text_value(node, values)?
                .parse::<i32>()
                .map(|id| id as u32)
                .map_err(|_| error::Error::from(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for integer"))),
            _ => Err(error::Error::from(sql_error::Diagnostic::error(sql_error::SqlState::DATA_EXCEPTION, "data type mismatch"))),
        };
    }
    let literal = node.literal().ok_or_else(sql_error::unsupported)?;
    if !matches!(literal.kind, LiteralKind::Integer) {
        return Err(error::Error::from(sql_error::Diagnostic::error(sql_error::SqlState::DATA_EXCEPTION, "data type mismatch")));
    }
    i32::try_from(literal.integer)
        .map(|id| id as u32)
        .map_err(|_| error::Error::from(sql_error::Diagnostic::error(sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "numeric value out of range")))
}

fn backend_ids(array: &str) -> error::Result<Vec<u32>> {
    let items = array
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(|| error::Error::from(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for integer")))?;
    if items.trim().is_empty() {
        return Ok(Vec::new());
    }
    items
        .split(',')
        .map(|id| {
            id.trim()
                .parse::<i32>()
                .map(|id| id as u32)
                .map_err(|_| error::Error::from(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for integer")))
        })
        .collect()
}

impl Session {
    fn resolve_function(
        &self,
        schema: &[Node],
        name: &str,
        arity: usize,
    ) -> error::Result<Option<&'static Procedure>> {
        let schema = match schema {
            [] => None,
            [ns] => Some(std::str::from_utf8(ns.as_text()).map_err(|_| sql_error::syntax())?),
            _ => return Ok(None),
        };
        let engine = self.instance.engine();
        let snapshot = match self.active.as_ref() {
            Some(tx) => engine.catalog_snapshot(tx)?,
            None => engine.snapshot(None)?,
        };
        let resolver = self.instance.catalog()?.resolver(&snapshot);
        if !resolver.builtin_namespace(schema)? {
            return Ok(None);
        }
        Ok(resolver.session_procedure(name, arity)?)
    }

    pub(super) fn bind_session_function<'s>(
        &self,
        statement: Statement<'s>,
    ) -> error::Result<Statement<'s>> {
        let Statement::Select {
            query,
            explain: None,
        } = &statement
        else {
            return Ok(statement);
        };
        let Some(query) = query.node.as_query() else {
            return Ok(statement);
        };
        if !query.has_only_projection_source_filter_limit()
            || !query.sources().is_empty()
            || query.filter().is_some()
            || query.limit().is_some()
        {
            return Ok(statement);
        }
        let mut projections = query.projections();
        let (Some(projection), None) = (projections.next(), projections.next()) else {
            return Ok(statement);
        };
        let Some((schema, name, args)) = projection.expression().as_node().function_call() else {
            return Ok(statement);
        };
        let Some(procedure) = self.resolve_function(schema, name, args.len())? else {
            return Ok(statement);
        };
        for (arg, expected) in args.iter().zip(procedure.args) {
            let Some(literal) = arg.literal() else { continue };
            if !matches!((literal.kind, *expected),
                (LiteralKind::Null | LiteralKind::Placeholder | LiteralKind::String, _)
                | (LiteralKind::Boolean, Oid::BOOL)
                | (LiteralKind::Integer, Oid::INT4))
            {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_FUNCTION,
                    format!("function {name} does not exist for the given argument types")).into());
            }
        }
        let label = projection
            .alias()
            .map(Node::as_text)
            .unwrap_or(procedure.name.as_bytes());
        Ok(Statement::Session(SessionCommand::Function {
            procedure,
            args,
            label,
        }))
    }

    fn current_setting(&self, key: &Node, values: Arguments<'_>) -> error::Result<String> {
        let name = text_value(key, values)?;
        if name.eq_ignore_ascii_case("search_path") {
            return Ok(self.instance.environment.path_setting());
        }
        if name.eq_ignore_ascii_case("application_name") {
            return Ok(self.instance.environment.application().to_owned());
        }
        Err(crate::diagnostic::unknown_variable())
    }

    fn setting_expression(&self, node: &Node, values: Arguments<'_>) -> error::Result<String> {
        let mut pending = vec![node];
        let mut result = String::new();
        while let Some(node) = pending.pop() {
            if let Some(binary) = node
                .as_binary()
                .filter(|b| matches!(b.operator(), BinaryOperator::Concat))
            {
                pending.extend([binary.right(), binary.left()]);
            } else if let Some((schema, name, [key])) = node.function_call() {
                if self.resolve_function(schema, name, 1)?.map(|p| p.function)
                    != Some(SessionFunction::CurrentSetting)
                {
                    return Err(sql_error::unsupported());
                }
                result.push_str(&self.current_setting(key, values)?);
            } else {
                result.push_str(&text_value(node, values)?);
            }
        }
        Ok(result)
    }

    pub(super) fn session_function(
        &mut self,
        procedure: &Procedure,
        args: &[Node],
        label: &[u8],
        prepared: Option<(&PreparedMetadata, &[ScalarValue])>,
    ) -> error::Result<QueryRows> {
        let values = prepared.map_or_else(Arguments::default, |(metadata, values)| Arguments {
            declarations: &metadata.parameters,
            values,
        });
        let value = match (procedure.function, args) {
            (SessionFunction::CurrentSetting, _) if args.iter().any(|node| {
                node.literal().is_some_and(|l| matches!(l.kind, LiteralKind::Null))
                    || parameter(node).is_some_and(|i| values.values.get(i).is_some_and(ScalarValue::is_null))
            }) => ScalarValue::NULL,
            (SessionFunction::BackendPid, []) => ScalarValue::bigint(self.client_id as i32 as i64),
            (SessionFunction::CurrentUser, []) => {
                system_view::name(self.instance.environment.role())
            }
            (SessionFunction::SessionUser, []) => {
                system_view::name(self.instance.environment.user())
            }
            (SessionFunction::IsBlocked, [pid, candidates]) => {
                let client = backend_id(pid, values)?;
                let owners = backend_ids(&text_value(candidates, values)?)?;
                let blocked = self.instance.engine().client_is_blocked_by(client, &owners);
                ScalarValue::bigint(blocked.into())
            }
            (SessionFunction::CurrentSetting, [name]) => {
                system_view::text(self.current_setting(name, values)?)
            }
            (SessionFunction::CurrentSetting, [key, missing_ok]) => {
                let missing_ok = boolean(missing_ok, values)?;
                let name = text_value(key, values)?;
                if missing_ok && !name.eq_ignore_ascii_case("application_name") && !name.eq_ignore_ascii_case("search_path") {
                    ScalarValue::NULL
                } else {
                    system_view::text(self.current_setting(key, values)?)
                }
            }
            (SessionFunction::SetConfig, [key, value, local]) => {
                if !text_value(key, values)?.eq_ignore_ascii_case("application_name") {
                    return Err(crate::diagnostic::unknown_variable());
                }
                let local = boolean(local, values)?;
                let mut value = self.setting_expression(value, values)?;
                value = value
                    .bytes()
                    .take(63)
                    .map(|b| {
                        if (32..127).contains(&b) {
                            b as char
                        } else {
                            '?'
                        }
                    })
                    .collect();
                self.instance
                    .environment
                    .set_application(&value, local, self.active.is_some());
                system_view::text(value)
            }
            _ => return Err(sql_error::unsupported()),
        };
        Ok((vec![result_column(procedure, label)], vec![vec![value]]))
    }
}
