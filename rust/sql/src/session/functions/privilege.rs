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

use super::{oid_arg, text_arg, Calls, Diagnostic, ScalarValue, SessionFunction, SqlState};
use sql_types::postgres::{acl::Privileges, Oid};

impl Calls<'_> {
    pub(super) fn input_error(
        &self, value: &ScalarValue, target: &ScalarValue,
    ) -> error::Result<Option<Diagnostic>> {
        let resolver = self.access.resolver()?;
        let snapshot = crate::catalog::Snapshot::new((), crate::catalog::Parameters::Simple, resolver);
        let ty = binding::type_input(&snapshot, text_arg(target)?)?;
        let raw = text_arg(value)?;
        if ty == Oid::ACLITEM {
            let item = match raw.parse::<sql_types::postgres::acl::AclItem>() {
                Ok(item) => item,
                Err(message) => return Ok(Some(Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION, message))),
            };
            for name in [item.grantee, item.grantor] {
                if !name.is_empty() && name.parse::<u32>().is_err() && resolver.role_oid(&name)?.is_none() {
                    return Ok(Some(Diagnostic::error(SqlState::UNDEFINED_OBJECT,
                        format!(r#"role "{name}" does not exist"#))));
                }
            }
            return Ok(None);
        }
        match scalar::postgres_input(raw.into(), ty, -1) {
            Ok(_) => Ok(None),
            Err(error) => Ok(Some(crate::diagnostic::into_diagnostic(error.into())?)),
        }
    }

    pub(super) fn privilege_function(
        &self,
        function: SessionFunction,
        arguments: &[ScalarValue],
    ) -> error::Result<ScalarValue> {
        use SessionFunction::*;
        let resolver = self.access.resolver()?;
        let (roles, relation, modes, column) = match (function, arguments) {
            (MakeAclItem, [grantee, grantor, modes, grantable]) => {
                let mut rights = Privileges::default();
                for mode in text_arg(modes)?.split(',').map(str::trim) {
                    rights = rights.union(Privileges::from_name(mode).ok_or_else(|| {
                        Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
                            format!(r#"unrecognized privilege type: "{mode}""#))
                    })?);
                }
                let grantee = oid_arg(grantee)?;
                let item = sql_types::postgres::acl::AclItem {
                    grantee: if grantee == Oid::INVALID { String::new() } else { resolver.user_name(grantee)? },
                    grantor: resolver.user_name(oid_arg(grantor)?)?,
                    rights,
                    options: if grantable.as_i64() == Ok(Some(1)) { rights } else { Privileges::default() },
                };
                return Ok(ScalarValue::binary(item.to_string().into_bytes().into()));
            }
            (ObjectAcl, [class, object, sub]) => {
                let number = sub
                    .as_i64()
                    .map_err(scalar::Error::from)?
                    .ok_or_else(sql_error::invalid_row)?;
                return Ok(resolver
                    .object_acl(oid_arg(class)?, oid_arg(object)?, number as i32)?
                    .map_or(ScalarValue::NULL, |s| {
                        ScalarValue::binary(s.into_bytes().into())
                    }));
            }
            (ColumnPrivilege, [roles @ .., object, column, modes]) => {
                let column = if let Ok(Some(n)) = column.as_i64() {
                    catalog::AttributeColumn::Number(n as i16)
                } else {
                    catalog::AttributeColumn::Name(text_arg(column)?)
                };
                (roles, object, modes, Some(column))
            }
            (_, [roles @ .., object, modes]) => (roles, object, modes, None),
            _ => return Err(sql_error::invalid_row()),
        };
        let kind = match function {
            FunctionPrivilege => catalog::AclKind::Function,
            TypePrivilege => catalog::AclKind::Type,
            DatabasePrivilege => catalog::AclKind::Database,
            SchemaPrivilege => catalog::AclKind::Schema,
            SequencePrivilege => catalog::AclKind::Sequence,
            LanguagePrivilege => catalog::AclKind::Language,
            LargeObjectPrivilege => catalog::AclKind::LargeObject,
            _ => catalog::AclKind::Table,
        };
        let privileges = text_arg(modes)?;
        let by_column = matches!(function, ColumnPrivilege | AnyColumnPrivilege);
        let role = match roles {
            [] => Oid(self.session.settings.current_role()),
            [arg] if arg.as_i64().is_ok() => oid_arg(arg)?,
            [arg] if text_arg(arg)? == "public" => Oid::INVALID,
            [arg] => resolver.role_id(text_arg(arg)?)?,
            _ => return Err(sql_error::invalid_row()),
        };
        let id = if relation.as_i64().is_ok() {
            oid_arg(relation)?
        } else if matches!(kind, catalog::AclKind::Function | catalog::AclKind::Type) {
            let snapshot = crate::catalog::Snapshot::new(
                (),
                crate::catalog::Parameters::Simple,
                resolver,
            );
            let raw = text_arg(relation)?;
            if kind == catalog::AclKind::Function {
                binding::procedure_input(&snapshot, raw)?
            } else {
                binding::type_input(&snapshot, raw)?
            }
        } else if matches!(kind, catalog::AclKind::Database | catalog::AclKind::Schema | catalog::AclKind::Language) {
            resolver.acl_object(kind, text_arg(relation)?)?
        } else {
            let raw = text_arg(relation)?;
            let (schema, name) = parser::postgres_object_name(raw).ok_or_else(sql_error::syntax)?;
            resolver
                .relation(catalog::TableName {
                    schema: schema.as_deref().unwrap_or_default(),
                    table: &name,
                })?
                .ok_or_else(|| crate::diagnostic::missing_relation(raw))?
                .oid()
        };
        let mut rights = Privileges::default();
        let mut options = Privileges::default();
        for mode in privileges.split(',') {
            let name = mode.trim().to_ascii_uppercase();
            let (name, target) = match name.strip_suffix(" WITH GRANT OPTION") {
                Some(name) => (name, &mut options),
                None => (name.as_str(), &mut rights),
            };
            let allowed = if by_column {
                Privileges::COLUMN
            } else {
                kind.modes()
            };
            let mode = Privileges::from_name(name)
                .filter(|right| allowed.contains(*right))
                .ok_or_else(|| {
                    Diagnostic::error(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!(r#"unrecognized privilege type: "{}""#, mode.trim()),
                    )
                })?;
            *target = target.union(mode);
        }
        let answer = if by_column {
            resolver.has_column_privilege(id, column, role, rights, options)?
        } else {
            resolver.has_object_privilege(id, role, rights, options, kind)?
        };
        let compat = kind == catalog::AclKind::LargeObject
            && self.session.settings.boolean(super::Key::LoCompatPrivileges);
        Ok(answer.map_or(ScalarValue::NULL, |v| ScalarValue::bigint((compat || v).into())))
    }
}
