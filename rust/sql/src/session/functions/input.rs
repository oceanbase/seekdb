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

//! Non-throwing PostgreSQL type input on the current statement snapshot.

use super::{
    system_view::text, text_arg, Calls, Diagnostic, ScalarValue, SessionFunction, SqlState,
};
use sql_types::{Oid, SqlType};

impl Calls<'_> {
    /// A named array stores text-escaped records. Remove the array
    /// escaping before the row escaping, then use each field's input type.
    pub(super) fn unnest_named(&self, raw:&ScalarValue, result:&SqlType) -> error::Result<Vec<Vec<ScalarValue>>> {
        if raw.is_null() {return Ok(Vec::new());}
        let array = sql_types::postgres::Array::parse(text_arg(raw)?,Oid::TEXT_ARRAY)
            .ok_or_else(sql_error::invalid_row)?;
        let fields = result.record_fields();
        let mut rows = Vec::with_capacity(array.elements.len());
        for item in array.elements {
            let Some(s) = item else {
                rows.push(vec![ScalarValue::NULL;fields.map_or(1, |cols| cols.len())]);
                continue;
            };
            let Some(fields) = fields else {
                rows.push(vec![self.read_input(&text(s),result)?]);
                continue;
            };
            let types = fields.iter().map(|(_, ty)| ty.clone()).collect();
            rows.push(physical_expr::record::expand(&text(s), types)?);
        }
        Ok(rows)
    }

    pub(super) fn input_error_fields(
        &self,
        value: &ScalarValue,
        name: &ScalarValue,
    ) -> error::Result<Vec<ScalarValue>> {
        let Some(report) = self.input_error(value, name)? else {
            return Ok(vec![
                ScalarValue::NULL;
                SessionFunction::InputErrorInfo.output_fields().len()
            ]);
        };
        Ok(vec![
            text(report.message),
            report.detail.map_or(ScalarValue::NULL, text),
            report.hint.map_or(ScalarValue::NULL, text),
            text(report.state.code()),
        ])
    }

    pub(super) fn input_error(
        &self,
        value: &ScalarValue,
        name: &ScalarValue,
    ) -> error::Result<Option<Diagnostic>> {
        let resolver = self.access.resolver()?;
        let catalog = binding::state::Binder::simple(resolver);
        let (oid, modifier) = binding::input_type(&catalog, text_arg(name)?)?;
        if oid == Oid::REGTYPE {
            let raw = text_arg(value)?.trim();
            if raw != "-" && raw.parse::<u32>().is_err() {
                // Parse type syntax before the soft lookup. Malformed names
                // and invalid modifiers are statement errors in PostgreSQL.
                if raw.split('.').all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')) {
                    let parts = raw.split('.').count();
                    if parts > 3 {
                        return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                            format!("improper qualified name (too many dotted names): {raw}")).into());
                    }
                    if parts == 3 {
                        return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                            format!("cross-database references are not implemented: {raw}")).into());
                    }
                }
                return match binding::input_type(&catalog, raw) {
                    Ok(_) => Ok(None),
                    Err(err) if err.downcast_ref::<Diagnostic>().is_some_and(|d| matches!(
                        d.state, SqlState::UNDEFINED_OBJECT | SqlState::INVALID_SCHEMA_NAME)) =>
                        Ok(Some(crate::into_diagnostic(err)?)),
                    Err(err) => Err(err),
                };
            }
        }
        if oid == Oid::ACLITEM {
            let item = match text_arg(value)?.parse::<sql_types::postgres::acl::AclItem>() {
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
        let target = if oid.is_builtin() {
            SqlType::from_catalog(oid, modifier, oid.default_collation())
                .ok_or_else(sql_error::unsupported)?
        } else {
            resolver.resolve_type(oid, modifier, Oid::INVALID)?
        };
        // Native callbacks use the throwing input ABI. Only array syntax
        // errors are soft here, even when the callback reports class 22.
        if let Some(io) = resolver.type_io(&target, true)? {
            self.session.type_io(self.access.owner, &io, Some(text_arg(value)?.as_bytes()))?;
            return Ok(None);
        }
        let element = if oid.is_builtin() {
            None
        } else {
            resolver.type_definition(oid)?.map(|row| row.typelem).filter(|id| *id != Oid::INVALID)
        };
        if let Some(io) = element
            .map(|id| resolver.type_io(&resolver.resolve_type(id, modifier, Oid::INVALID)?, true))
            .transpose()?.flatten()
        {
            let raw = text_arg(value)?;
            let Some(array) = sql_types::postgres::Array::parse(raw, Oid::TEXT_ARRAY) else {
                return Ok(Some(Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION,
                    format!(r#"malformed array literal: "{raw}""#))));
            };
            for item in array.elements.into_iter().flatten() {
                self.session.type_io(self.access.owner, &io, Some(item.as_bytes()))?;
            }
            return Ok(None);
        }
        if oid == Oid::RECORD {
            return Ok(Some(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                "input of anonymous composite types is not implemented")));
        }
        if oid == Oid::UNKNOWN {
            return Ok(None);
        }
        if oid.is_builtin() && !oid.supports_value() {
            return Err(sql_error::unsupported());
        }
        // Name and typmod errors above belong to the statement. Only errors
        // raised by decoding this particular value can become a soft result.
        match self.read_input(value, &target) {
            Ok(parsed) if target.is_domain() => {
                // Domain violations are soft, errors thrown while evaluating
                // the constraint expression itself abort the statement.
                match self.invoke(SessionFunction::DomainInput(target.oid(), None), &[parsed]) {
                    Ok(_) => Ok(None),
                    Err(error) => {
                        let report = crate::into_diagnostic(error)?;
                        match report.state {
                            SqlState::CHECK_VIOLATION | SqlState::NOT_NULL_VIOLATION => Ok(Some(report)),
                            _ => Err(report.into()),
                        }
                    }
                }
            }
            Ok(_) => Ok(None),
            Err(error) => {
                let report = crate::into_diagnostic(error)?;
                let code = report.state.code();
                // jsonpath reports grammar errors as 42601 even when it is
                // called as a type input function on a single field.
                if (oid == Oid::JSONPATH && report.state == SqlState::SYNTAX_ERROR)
                    || code.starts_with("22")
                    || code.starts_with("23")
                    || matches!(
                        report.state,
                        SqlState::UNDEFINED_TABLE
                            | SqlState::UNDEFINED_OBJECT
                            | SqlState::UNDEFINED_FUNCTION
                            | SqlState::AMBIGUOUS_FUNCTION
                            | SqlState::INVALID_SCHEMA_NAME
                    )
                {
                    Ok(Some(report))
                } else {
                    Err(report.into())
                }
            }
        }
    }

    pub(super) fn read_input(&self, value: &ScalarValue, target: &SqlType) -> error::Result<ScalarValue> {
        let raw = text_arg(value)?;
        let args = std::slice::from_ref(value);
        let base = target.base_type();
        let parsed = match base.oid() {
            oid if base.is_named_enum() => self.invoke(SessionFunction::EnumInput(oid), args)?,
            oid if base.is_composite() => self.invoke(SessionFunction::RecordInput(oid), args)?,
            Oid::REGCLASS => ScalarValue::bigint(
                binding::catalog::regclass_input(self.access.resolver()?, raw)?.into(),
            ),
            Oid::REGCONFIG => ScalarValue::bigint(sql_types::postgres::SearchConfig::parse_oid(raw)
                .ok_or_else(|| Diagnostic::error(SqlState::UNDEFINED_OBJECT,
                    format!(r#"text search configuration "{raw}" does not exist"#)))?.into()),
            oid @ (Oid::REGOPER | Oid::REGOPERATOR | Oid::REGDATABASE | Oid::REGCOLLATION | Oid::REGDICTIONARY) =>
                ScalarValue::bigint(binding::registered_object(self.access.resolver()?, oid, raw)?.into()),
            Oid::REGPROCEDURE => {
                let catalog = binding::state::Binder::simple(self.access.resolver()?);
                ScalarValue::bigint(binding::procedure_input(&catalog, raw)?.into())
            }
            oid @ (Oid::REGTYPE | Oid::REGROLE | Oid::REGNAMESPACE | Oid::REGPROC) => {
                self.invoke(SessionFunction::ObjectId(oid), args)?
            }
            _ => sql_function::conversion::input_value(
                Some(&self.context().functions),
                raw.to_owned(),
                base,
            )
            .map_err(physical_expr::Error::from)?,
        };
        Ok(parsed)
    }
}
