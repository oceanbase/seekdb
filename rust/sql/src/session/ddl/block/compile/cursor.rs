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

use super::{Compiler, Expression, IntoTarget, Query, Scope};
use catalog::Oid;
use parser::{CursorAction, CursorArgument, CursorDirection, CursorOpen, CursorRef, CursorSource};
use sql_error::{Diagnostic, SqlState};
use std::{collections::BTreeSet, rc::Rc};

pub(in crate::session::ddl::block) struct Definition {
    pub parameters: IntoTarget,
    pub scope: Scope,
    pub query: Query,
    pub scroll: Option<bool>,
}

impl Compiler<'_, '_, '_> {
    pub(super) fn declare_cursor(
        &mut self,
        name: &str,
        cursor: parser::CursorDeclaration,
        mut scope: Scope,
    ) -> error::Result<()> {
        let label = Some(Rc::from(name));
        let mut names = BTreeSet::new();
        let mut parameters = Vec::with_capacity(cursor.parameters.len());
        for param in cursor.parameters {
            if !names.insert(param.name.clone()) {
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    format!(r#"duplicate declaration at or near "{}""#, param.name),
                )
                .at_offset(param.offset)
                .into());
            }
            if self.namespace.lookup(scope, None, &param.name).is_some() {
                self.namespace
                    .shadows
                    .push((param.name.clone(), param.offset));
            }
            let ty = self.variable_type(param.schema.as_deref(), &param.ty, param.offset)?;
            let slot = self.namespace.types.len();
            self.namespace.types.push(ty);
            self.namespace.bind(&mut scope, &label, param.name, slot);
            parameters.push(slot);
        }
        self.namespace.cursors.insert(
            self.namespace.types.len(),
            Definition {
                parameters: IntoTarget {
                    strict: false,
                    slots: parameters,
                },
                scope,
                query: Query::Static(cursor.query),
                scroll: cursor.scroll,
            },
        );
        Ok(())
    }
}

pub(in crate::session::ddl::block) struct Open {
    pub slot: usize,
    pub scroll: Option<bool>,
    pub source: Source,
}

pub(in crate::session::ddl::block) enum Source {
    Bound(Option<Vec<u8>>),
    Query(Query),
}

pub(in crate::session::ddl::block) enum Cursor {
    Open(Open),
    Fetch {
        slot: usize,
        direction: CursorDirection<Expression>,
        into: Option<IntoTarget>,
    },
    Close(usize),
}

impl Compiler<'_, '_, '_> {
    fn cursor_slot(
        &self,
        variable: &parser::BlockName,
        offset: usize,
        scope: Scope,
    ) -> error::Result<usize> {
        let name = &variable.name;
        let slot = self
            .namespace
            .lookup(scope, variable.label.as_deref(), name)
            .ok_or_else(|| {
                Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    format!(r#""{name}" is not a known variable"#),
                )
                .at_offset(offset)
            })?;
        let message = match self.namespace.types[slot] {
            Oid::REFCURSOR => return Ok(slot),
            ty if ty == Oid::RECORD || ty.as_builtin().is_none() => {
                "cursor variable must be a simple variable".into()
            }
            _ => format!(r#"variable "{name}" must be of type cursor or refcursor"#),
        };
        Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH, message)
            .at_offset(offset)
            .into())
    }

    fn cursor_arguments(
        &self,
        cursor: &CursorRef,
        parameters: &[usize],
        args: Option<Vec<CursorArgument>>,
    ) -> error::Result<Option<Vec<u8>>> {
        let name = &cursor.name.name;
        let at = cursor.span.end;
        let syntax = |message: String, offset| {
            Diagnostic::error(SqlState::SYNTAX_ERROR, message).at_offset(offset)
        };
        let Some(args) = args else {
            if parameters.is_empty() {
                return Ok(None);
            }
            return Err(syntax(format!(r#"cursor "{name}" has arguments"#), at).into());
        };
        if parameters.is_empty() {
            return Err(syntax(format!(r#"cursor "{name}" has no arguments"#), at).into());
        }
        if args.is_empty() {
            let end = self.source[at..]
                .iter()
                .position(|&c| c == b')')
                .unwrap_or(0);
            return Err(syntax(r#"missing expression at or near ")""#.into(), at + end).into());
        }
        let param_name = |slot| self.namespace.parameter_name(slot).unwrap();
        let mut ordered = vec![None; parameters.len()];
        let named = args.iter().any(|arg| arg.name.is_some());
        for (position, arg) in args.iter().enumerate() {
            let index = match &arg.name {
                Some(key) => parameters
                    .iter()
                    .position(|&slot| param_name(slot) == key)
                    .ok_or_else(|| {
                        syntax(
                            format!(r#"cursor "{name}" has no argument named "{key}""#),
                            arg.offset,
                        )
                    })?,
                None => position,
            };
            if ordered[index].replace(arg.value).is_some() {
                let key = param_name(parameters[index]);
                return Err(syntax(
                    format!(
                        r#"value for parameter "{key}" of cursor "{name}" specified more than once"#
                    ),
                    arg.offset,
                )
                .into());
            }
            if position + 1 == parameters.len() && args.len() > parameters.len() {
                return Err(syntax(
                    format!(r#"too many arguments for cursor "{name}""#),
                    arg.value.end,
                )
                .into());
            }
            if position + 1 == args.len() && args.len() < parameters.len() {
                return Err(syntax(
                    format!(r#"not enough arguments for cursor "{name}""#),
                    arg.value.end,
                )
                .into());
            }
        }
        let mut sql = b"SELECT ".to_vec();
        for (index, span) in ordered.into_iter().enumerate() {
            if index != 0 {
                sql.extend_from_slice(b", ");
            }
            let span = span.unwrap();
            let raw = &self.source[span.start..span.end];
            let body = raw.trim_ascii_end();
            sql.extend_from_slice(body);
            if raw[body.len()..].iter().any(|c| matches!(c, b'\r' | b'\n')) {
                sql.push(b'\n');
            }
            if named {
                sql.extend_from_slice(b" AS ");
                let key = param_name(parameters[index]);
                sql.extend_from_slice(
                    sql_types::postgres::identifier::quote(key.into()).as_bytes(),
                );
            }
        }
        Ok(Some(sql))
    }

    pub(super) fn cursor_open(
        &self,
        open: CursorOpen,
        scope: Scope,
        is_loop: bool,
    ) -> error::Result<Open> {
        let slot = self.cursor_slot(&open.cursor.name, open.cursor.span.start, scope)?;
        let at = open.cursor.span.end;
        let (source, scroll) = match (self.namespace.cursors.get(&slot), open.source) {
            (Some(def), CursorSource::Bound(args)) => {
                let args = self.cursor_arguments(&open.cursor, &def.parameters.slots, args)?;
                (Source::Bound(args), def.scroll)
            }
            (None, CursorSource::Bound(_)) if is_loop => {
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    "cursor FOR loop must use a bound cursor variable",
                )
                .at_offset(open.cursor.span.start)
                .into())
            }
            (None, CursorSource::Static(sql)) => (Source::Query(Query::Static(sql)), open.scroll),
            (None, CursorSource::Dynamic(expr, using)) => (
                Source::Query(Query::Dynamic {
                    query: self.expression(expr, scope),
                    using: using
                        .into_iter()
                        .map(|arg| self.expression(arg, scope))
                        .collect(),
                }),
                open.scroll,
            ),
            (definition, _) => {
                let tail = &self.source[at..];
                let len = tail
                    .iter()
                    .take_while(|b| b.is_ascii_alphabetic())
                    .count()
                    .max(1);
                let token = String::from_utf8_lossy(&tail[..len.min(tail.len())]);
                let detail = if definition.is_none() {
                    r#"syntax error, expected "FOR""#
                } else {
                    "syntax error"
                };
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    format!(r#"{detail} at or near "{token}""#),
                )
                .at_offset(at)
                .into());
            }
        };
        Ok(Open {
            slot,
            source,
            scroll,
        })
    }

    pub(super) fn cursor_action(
        &self,
        action: CursorAction,
        scope: Scope,
        offset: usize,
    ) -> error::Result<Cursor> {
        use CursorDirection::*;
        Ok(match action {
            CursorAction::Open(open) => Cursor::Open(self.cursor_open(open, scope, false)?),
            CursorAction::Close(cursor) => {
                Cursor::Close(self.cursor_slot(&cursor.name, cursor.span.start, scope)?)
            }
            CursorAction::Fetch {
                cursor,
                direction,
                into,
            } => {
                if let Count(value) = &direction {
                    if let Some(name) = &value.reference {
                        if self
                            .namespace
                            .lookup(scope, name.label.as_deref(), &name.name)
                            .is_some()
                            && self.source[value.span.start] != b'('
                        {
                            self.cursor_slot(name, value.span.start, scope)?;
                        }
                    }
                }
                let slot = self.cursor_slot(&cursor.name, cursor.span.start, scope)?;
                let into = into
                    .map(|targets| self.query_target(&targets, scope, super::loops::Target::Fetch))
                    .transpose()?;
                if into.is_some() && matches!(direction, Count(_) | Forward(_) | Backward(_)) {
                    return Err(Diagnostic::error(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        "FETCH statement cannot return multiple rows",
                    )
                    .at_offset(offset)
                    .into());
                }
                let expr = |value| self.expression(value, scope);
                let direction = match direction {
                    Next => Next,
                    Prior => Prior,
                    First => First,
                    Last => Last,
                    Absolute(value) => Absolute(expr(value)),
                    Relative(value) => Relative(expr(value)),
                    Count(value) => Count(expr(value)),
                    Forward(count) => Forward(count.map(expr)),
                    Backward(count) => Backward(count.map(expr)),
                };
                Cursor::Fetch {
                    slot,
                    direction,
                    into,
                }
            }
        })
    }
}
