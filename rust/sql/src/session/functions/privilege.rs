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

fn parse_item(text: &str) -> error::Result<sql_types::postgres::acl::AclItem> {
    Ok(text.parse().map_err(|message| Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION, message))?)
}

fn acl_items(value: &ScalarValue) -> error::Result<Vec<sql_types::postgres::acl::AclItem>> {
    let array = sql_types::postgres::Array::parse(text_arg(value)?, Oid::ACLITEM_ARRAY)
        .ok_or(physical_expr::Error::InvalidText)?;
    if array.dimensions.len() != 1 && !value.is_empty_vector() {
        return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, "ACL arrays must be one-dimensional").into());
    }
    array.elements.iter().map(|item| {
        let text = item.as_deref().ok_or_else(|| Diagnostic::error(
            SqlState::NULL_VALUE_NOT_ALLOWED, "ACL arrays must not contain null values"))?;
        parse_item(text)
    }).collect()
}

impl Calls<'_> {
    pub(super) fn explode_acl(&self, value: &ScalarValue) -> error::Result<Vec<Vec<ScalarValue>>> {
        let resolver = self.access.session_resolver()?;
        let mut rows = Vec::new();
        for item in acl_items(value)? {
            let grantor = resolver.role_id(&item.grantor)?;
            let grantee = if item.grantee.is_empty() { Oid::INVALID } else { resolver.role_id(&item.grantee)? };
            for (mode, name) in item.rights.entries() {
                rows.push(vec![ScalarValue::bigint(grantor.into()), ScalarValue::bigint(grantee.into()),
                    super::system_view::text(name), ScalarValue::boolean(item.options.contains(mode))]);
            }
        }
        Ok(rows)
    }

    pub(super) fn privilege_function(
        &self,
        function: SessionFunction,
        arguments: &[ScalarValue],
    ) -> error::Result<ScalarValue> {
        use SessionFunction::*;
        let resolver = self.access.session_resolver()?;
        let (roles, relation, modes, column) = match (function, arguments) {
            (AclContains, [acl, sought]) => {
                let sought = parse_item(text_arg(sought)?)?;
                return Ok(ScalarValue::boolean(acl_items(acl)?.iter().any(|item| {
                    item.grantor == sought.grantor && item.grantee == sought.grantee
                        && item.rights.contains(sought.rights) && item.options.contains(sought.options)
                })));
            }
            (AclDefault, [kind, owner]) => {
                let code = text_arg(kind)?;
                let owner = resolver.user_name(oid_arg(owner)?)?;
                let acl = catalog::AclKind::default_items(code, owner).ok_or_else(|| {
                    Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
                        format!("unrecognized object type abbreviation: {code}"))
                })?;
                return Ok(ScalarValue::binary(acl.into_bytes().into()));
            }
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
                    .map_err(physical_expr::Error::from)?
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
            [] => Oid(self.session.execution_settings().current_role()),
            [arg] if arg.as_i64().is_ok() => oid_arg(arg)?,
            [arg] if text_arg(arg)? == "public" => Oid::INVALID,
            [arg] => resolver.role_id(text_arg(arg)?)?,
            _ => return Err(sql_error::invalid_row()),
        };
        let id = if relation.as_i64().is_ok() {
            oid_arg(relation)?
        } else if matches!(kind, catalog::AclKind::Function | catalog::AclKind::Type) {
            let snapshot = binding::state::Binder::simple(resolver);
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
