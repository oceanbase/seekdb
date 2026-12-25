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

use super::{Compiler, Diagnostic, Local, Namespace, Oid, Scope, SqlState, SqlType};
use crate::syntax::{BlockDeclaration, BlockDeclarationKind, BlockVariable, BlockVariableType};
use sql_types::query::Span;
use std::{collections::BTreeSet, sync::Arc};

impl Namespace {
    pub(super) fn check_assignable(&self, slot: usize, offset: usize) -> error::Result<()> {
        if self.constants.contains(&slot) {
            let name = self
                .parameter_name(slot)
                .ok_or_else(sql_error::invalid_row)?;
            return Err(Diagnostic::error(
                SqlState::ERROR_IN_ASSIGNMENT,
                format!(r#"variable "{name}" is declared CONSTANT"#),
            )
            .at_offset(offset)
            .into());
        }
        Ok(())
    }
}

impl Compiler<'_, '_> {
    fn alias_target(&self, scope: Scope, path: &[String], offset: usize) -> error::Result<usize> {
        let record = |slot| -> error::Result<bool> {
            let oid: Oid = self.namespace.types[slot];
            Ok(oid == Oid::RECORD || (!oid.is_builtin() && self.resolver.is_composite(oid)?))
        };
        let slot = match path {
            [name] => self.namespace.lookup(scope, None, name),
            [first, second] | [first, second, _] => {
                if let Some(slot) = self.namespace.lookup(scope, None, first) {
                    if record(slot)? {
                        return Ok(slot);
                    }
                }
                match self.namespace.lookup(scope, Some(first), second) {
                    Some(slot) if path.len() == 2 || record(slot)? => Some(slot),
                    _ => None,
                }
            }
            _ => None,
        };
        slot.ok_or_else(|| {
            Diagnostic::error(
                SqlState::UNDEFINED_OBJECT,
                format!(r#"variable "{}" does not exist"#, path.join(".")),
            )
            .at_offset(offset)
            .into()
        })
    }

    fn reference_type(
        &self,
        scope: Scope,
        path: &[String],
        offset: usize,
    ) -> error::Result<(Oid, Option<SqlType>)> {
        let error = |state, message| {
            let mut report = Diagnostic::error(state, message);
            report.context = Some(format!(
                r#"compilation of PL/pgSQL function "{}" near line {}"#,
                self.name,
                self.line(offset)
            ));
            report
        };
        let local = |slot: usize| {
            (
                self.namespace.types[slot],
                self.namespace.declared.get(&slot).cloned(),
            )
        };
        let (schema, table, column) = match path {
            [name] => {
                let slot = self.namespace.lookup(scope, None, name).ok_or_else(|| {
                    error(
                        SqlState::UNDEFINED_OBJECT,
                        format!(r#"variable "{name}" does not exist"#),
                    )
                })?;
                return Ok(local(slot));
            }
            [table, column] => {
                if let Some(slot) = self.namespace.lookup(scope, Some(table), column) {
                    return Ok(local(slot));
                }
                ("", table.as_str(), column)
            }
            [schema, table, column] => {
                if self.resolver.namespace_oid(schema)?.is_none() {
                    return Err(error(
                        SqlState::INVALID_SCHEMA_NAME,
                        format!(r#"schema "{schema}" does not exist"#),
                    )
                    .into());
                }
                (schema.as_str(), table.as_str(), column)
            }
            _ => return Err(sql_error::invalid_row()),
        };
        use sql_spi::ColumnType;
        match self.resolver.column_type(schema, table, column)? {
            ColumnType::System(oid) => Ok((oid, None)),
            ColumnType::User(ty) => Ok((ty.oid(), Some(ty))),
            ColumnType::MissingTable => {
                let name = path[..path.len() - 1].join(".");
                Err(error(
                    SqlState::UNDEFINED_TABLE,
                    format!(r#"relation "{name}" does not exist"#),
                )
                .into())
            }
            ColumnType::MissingColumn => Err(error(
                SqlState::UNDEFINED_COLUMN,
                format!(r#"column "{column}" of relation "{table}" does not exist"#),
            )
            .into()),
        }
    }

    fn invalid_type(&self, span: Span, start: usize, end: usize) -> error::Error {
        let name = String::from_utf8_lossy(&self.source[span.start..span.end]);
        let token = String::from_utf8_lossy(&self.source[start..end]);
        let mut report = Diagnostic::error(
            SqlState::SYNTAX_ERROR,
            format!(r#"syntax error at or near "{token}""#),
        );
        report.context = Some(format!(r#"invalid type name "{name}""#));
        report.at_offset(start).into()
    }

    fn character_length(
        &self,
        var: &BlockVariable,
        varying: bool,
        keyword: bool,
    ) -> error::Result<Option<u32>> {
        let Some(modifier) = &var.modifier else {
            return Ok((keyword && !varying).then_some(1));
        };
        let invalid = |offset| self.invalid_type(var.type_span, offset, offset + 1);
        if keyword {
            if let Some(sign) = modifier.sign {
                return Err(invalid(sign));
            }
        }
        let Span { start, end } = modifier.size;
        if start == end {
            return Err(invalid(start));
        }
        let length = std::str::from_utf8(&self.source[start..end])?
            .parse::<i32>()
            .map_err(|_| self.invalid_type(var.type_span, start, end))?;
        if let Some(comma) = modifier.comma {
            if keyword {
                return Err(invalid(comma));
            }
            return Err(Diagnostic::error(
                SqlState::INVALID_PARAMETER_VALUE,
                "invalid type modifier",
            )
            .at_offset(var.type_span.start)
            .into());
        }
        Ok(Some(
            if modifier.sign.is_some_and(|pos| self.source[pos] == b'-') {
                0
            } else {
                length as u32
            },
        ))
    }

    fn declaration_type(
        &self,
        scope: Scope,
        var: &BlockVariable,
        offset: usize,
    ) -> error::Result<(Oid, Option<SqlType>)> {
        match &var.ty {
            BlockVariableType::Invalid { offset } => {
                Err(self.invalid_type(var.type_span, *offset, *offset + 1))
            }
            BlockVariableType::Reference(path) => {
                if let Some(modifier) = &var.modifier {
                    return Err(self.invalid_type(var.type_span, modifier.open, modifier.open + 1));
                }
                self.reference_type(scope, path, offset)
            }
            BlockVariableType::Named {
                schema,
                name,
                rowtype,
            } => {
                let start = var.type_span.start;
                if let Some(schema) = schema {
                    if self.resolver.namespace_oid(schema)?.is_none() {
                        return Err(Diagnostic::error(
                            SqlState::INVALID_SCHEMA_NAME,
                            format!(r#"schema "{schema}" does not exist"#),
                        )
                        .at_offset(start)
                        .into());
                    }
                }
                let qualified = || {
                    schema
                        .as_ref()
                        .map_or_else(|| name.clone(), |ns| format!("{ns}.{name}"))
                };
                let oid = self
                    .resolver
                    .type_oid(schema.as_deref(), name)?
                    .ok_or_else(|| {
                        Diagnostic::error(
                            SqlState::UNDEFINED_OBJECT,
                            format!(r#"type "{}" does not exist"#, qualified()),
                        )
                        .at_offset(start)
                    })?;
                if let Some(modifier) = &var.modifier {
                    if oid == Oid::NUMERIC && !rowtype {
                        let spelling = std::str::from_utf8(&self.source[start..var.type_span.end])?;
                        let declared = self.resolver.declared_type(spelling)?;
                        return Ok((declared.oid(), Some(declared)));
                    }
                    let spelling = std::str::from_utf8(&self.source[start..modifier.open])?;
                    if !crate::syntax::simple_type_name(spelling, name)
                        || matches!(
                            oid,
                            Oid::TIMESTAMP
                                | Oid::TIMESTAMPTZ
                                | Oid::TIME
                                | Oid::INTERVAL
                        )
                    {
                        return Err(self.invalid_type(
                            var.type_span,
                            modifier.open,
                            modifier.open + 1,
                        ));
                    }
                    return Err(Diagnostic::error(
                        SqlState::SYNTAX_ERROR,
                        format!(r#"type modifier is not allowed for type "{}""#, qualified()),
                    )
                    .at_offset(start)
                    .into());
                }
                if *rowtype {
                    self.resolver.composite_fields(oid)?;
                }
                Ok((oid, None))
            }
            BlockVariableType::Character { varying, keyword } => {
                let length = self.character_length(var, *varying, *keyword)?;
                let (oid, name) = if *varying {
                    (Oid::VARCHAR, "varchar")
                } else {
                    (Oid::BPCHAR, "char")
                };
                let declared = length
                    .map(|length| {
                        oid.declared(length).ok_or_else(|| {
                            let reason = if length == 0 {
                                "must be at least 1"
                            } else {
                                "cannot exceed 10485760"
                            };
                            Diagnostic::error(
                                SqlState::INVALID_PARAMETER_VALUE,
                                format!("length for type {name} {reason}"),
                            )
                            .at_offset(var.type_span.start)
                        })
                    })
                    .transpose()?;
                Ok((oid, declared))
            }
        }
    }

    pub(super) fn declarations(
        &mut self,
        declarations: Vec<BlockDeclaration>,
        scope: &mut Scope,
        label: &Option<Arc<str>>,
    ) -> error::Result<Vec<Local>> {
        let mut names = BTreeSet::new();
        let mut locals = Vec::new();
        for BlockDeclaration { offset, name, kind } in declarations {
            if !names.insert(name.clone()) {
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    format!(r#"duplicate declaration at or near "{name}""#),
                )
                .at_offset(offset)
                .into());
            }
            if self.namespace.lookup(*scope, None, &name).is_some() {
                self.namespace.shadows.push((name.clone(), offset));
            }
            let declaration = match kind {
                BlockDeclarationKind::Alias { offset, target } => {
                    let slot = self.alias_target(*scope, &target, offset)?;
                    self.namespace.bind_alias(scope, label, name, slot);
                    self.namespace.has_aliases = true;
                    continue;
                }
                BlockDeclarationKind::Cursor(cursor) => {
                    self.type_names = None;
                    self.declare_cursor(&name, cursor, *scope)?;
                    let slot = self.namespace.types.len();
                    locals.push(Local {
                        slot,
                        scope: *scope,
                        line: self.line(offset),
                        default: None,
                    });
                    self.namespace.types.push(Oid::REFCURSOR);
                    self.namespace.bind(scope, label, name, slot);
                    continue;
                }
                BlockDeclarationKind::Variable(declaration) => declaration,
            };
            let (mut ty, declared) = self.declaration_type(*scope, &declaration, offset)?;
            // An unqualified name can resolve differently on the next call.
            // Keep only lookups whose entire result is the built-in OID.
            match &declaration.ty {
                BlockVariableType::Named { schema: None, name, rowtype: false }
                    if ty.as_builtin().is_some() && declaration.modifier.is_none()
                        && declaration.array_dims == 0 =>
                {
                    if let Some(names) = &mut self.type_names {
                        if !names.iter().any(|(key, _)| key == name) {
                            names.push((name.clone(), ty));
                        }
                    }
                }
                BlockVariableType::Character { .. } if declaration.array_dims == 0 => {}
                _ => self.type_names = None,
            }
            let slot = self.namespace.types.len();
            if declaration.array_dims != 0 && self.resolver.array_type(ty)?.is_none() {
                let Some(array) = self.resolver.array_type_oid(ty)? else {
                    let name = self.resolver.format_type(ty, None)?;
                    return Err(Diagnostic::error(
                        SqlState::UNDEFINED_OBJECT,
                        format!(r#"type "{name}[]" does not exist"#),
                    )
                    .at_offset(offset)
                    .into());
                };
                ty = array;
            } else if let Some(declared) = declared {
                self.namespace.declared.insert(slot, declared);
            } else if !ty.is_builtin() {
                if let Some(domain) = self.resolver.domain_type(ty)? {
                    ty = domain.base_type().oid();
                    self.namespace.declared.insert(slot, domain);
                }
            }
            let default = declaration
                .default
                .map(|expr| self.expression(expr, *scope));
            if declaration.constant {
                self.namespace.constants.insert(slot);
            }
            if let Some(not_null) = declaration.not_null {
                if default.is_none() {
                    return Err(Diagnostic::error(SqlState::NULL_VALUE_NOT_ALLOWED,
                        format!(r#"variable "{name}" must have a default value, since it's declared NOT NULL"#))
                        .at_offset(not_null).into());
                }
                self.namespace.not_null.insert(slot, name.clone());
            }
            locals.push(Local {
                slot,
                scope: *scope,
                line: self.line(offset),
                default,
            });
            self.namespace.types.push(ty);
            self.namespace.bind(scope, label, name, slot);
        }
        Ok(locals)
    }
}
