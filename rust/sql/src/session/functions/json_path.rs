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

//! SQL/JSON query expressions. Path evaluation, result cardinality and
//! RETURNING conversion can fail independently. ON EMPTY is not ON ERROR.
use super::{
    system_view::text, text_arg, Calls, Diagnostic, ScalarValue, SessionFunction, SqlState,
};
use sql_function::JsonPathOutput as Output;
use sql_types::{
    postgres::sql_json::{Behavior, PathFunction, PathSpec},
    Oid, SqlType,
};

pub(super) fn column_error(err: error::Error, name: &str) -> error::Error {
    let mut d = match crate::into_diagnostic(err) {
        Ok(d) => d,
        Err(e) => return e.into(),
    };
    if d.state == SqlState::NO_SQL_JSON_ITEM {
        d.message = format!("no SQL/JSON item found for specified path of column \"{name}\"");
    } else if d.state == SqlState::MORE_THAN_ONE_SQL_JSON_ITEM {
        d.message=format!("JSON path expression for column \"{name}\" must return single item when no wrapper is requested");
    }
    d.into()
}

pub(super) fn behavior_error(
    err: error::Error,
    empty: bool,
    label: &str,
    spec: PathSpec,
) -> error::Error {
    if empty && spec.error == Behavior::Error {
        return err;
    }
    let reason = match crate::into_diagnostic(err) {
        Ok(d) => d,
        Err(e) => return e.into(),
    };
    // Failures while checking a DEFAULT domain or evaluating its expression
    // are hard errors. Literal typmod errors retain the input routine detail.
    if !matches!(&reason.state.code()[..2], "22" | "23")
        || label == "DEFAULT"
            && matches!(reason.state.code(), "22001" | "22003" | "22012" | "22026")
    {
        return reason.into();
    }
    let clause = if empty { "EMPTY" } else { "ERROR" };
    let mut d = Diagnostic::error(
        SqlState::DATATYPE_MISMATCH,
        format!("could not coerce ON {clause} expression ({label}) to the RETURNING type"),
    );
    d.detail = Some(reason.message);
    d.into()
}

impl Calls<'_> {
    fn checked_json_result(&self, value: ScalarValue, ty: &SqlType) -> error::Result<ScalarValue> {
        if ty.is_domain() {
            self.invoke(
                SessionFunction::DomainInput(ty.oid(), None),
                std::slice::from_ref(&value),
            )?;
        }
        Ok(value)
    }

    fn path_result(&self, spec: PathSpec, raw: &str, ty: &SqlType) -> error::Result<ScalarValue> {
        let base = ty.base_type();
        let oid = base.oid();
        if spec.function == PathFunction::Exists && oid == Oid::INT4 {
            return self.checked_json_result(ScalarValue::integer(i32::from(raw == "true")), ty);
        }
        let value = spec.function == PathFunction::Value;
        if raw == "null" && value {
            return self.checked_json_result(ScalarValue::NULL, ty);
        }
        if oid.is_true_array() || base.is_composite() || base.record_element().is_some() {
            if !value && !spec.omit_quotes && raw.starts_with('"') {
                let (state, message) = if base.is_composite() {
                    (SqlState::INVALID_PARAMETER_VALUE, "cannot call populate_composite on a scalar")
                } else {
                    (SqlState::INVALID_TEXT_REPRESENTATION, "expected JSON array")
                };
                return Err(Diagnostic::error(state, message).into());
            }
            return self.populate_field(ty, "", &ScalarValue::NULL, raw);
        }
        let unquote = spec.omit_quotes || (value && !matches!(oid, Oid::JSON | Oid::JSONB));
        let decoded;
        let input = if unquote && raw.starts_with('"') {
            decoded =
                serde_json::from_str::<String>(raw).map_err(|_| physical_expr::Error::InvalidText)?;
            decoded.as_str()
        } else if value
            && !ty.is_domain()
            && matches!(oid, Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR)
            && matches!(raw, "true" | "false")
        {
            &raw[..1]
        } else {
            raw
        };
        let output = self.read_input(&text(input), base)?;
        self.checked_json_result(output, ty)
    }

    pub(super) fn convert_json_default(
        &self,
        spec: PathSpec,
        value: &ScalarValue,
        source: &SqlType,
        ty: &SqlType,
    ) -> error::Result<ScalarValue> {
        if !value.is_null()
            && spec.omit_quotes
            && matches!(source.base_type().oid(), Oid::JSON | Oid::JSONB)
        {
            return self.path_result(spec, text_arg(value)?, ty);
        }
        let result = if value.is_null() || source.base_type() == ty.base_type() {
            value.clone()
        } else {
            let raw = physical_expr::postgres_text(value, source.base_type().oid())?;
            if ty.base_type().record_element().is_some() {
                let quoted = serde_json::to_string(&raw).map_err(|_| physical_expr::Error::InvalidText)?;
                self.populate_field(ty.base_type(), "", &ScalarValue::NULL, &quoted)?
            } else {
                self.read_input(&text(raw), ty.base_type())?
            }
        };
        self.checked_json_result(result, ty)
    }

    fn path_behavior(&self, spec: PathSpec, empty: bool, ty: &SqlType) -> error::Result<Output> {
        let behavior = if empty { spec.empty } else { spec.error };
        let value = match behavior {
            Behavior::Default => {
                return Ok(Output::Default(
                    spec.inputs() + usize::from(!empty && spec.empty == Behavior::Default),
                ))
            }
            Behavior::Error => {
                return Err(Diagnostic::error(
                    SqlState::NO_SQL_JSON_ITEM,
                    "no SQL/JSON item found for specified path",
                )
                .into())
            }
            Behavior::True | Behavior::False => self.path_result(
                spec,
                if behavior == Behavior::True {
                    "true"
                } else {
                    "false"
                },
                ty,
            ),
            Behavior::Array | Behavior::Object => self.path_result(
                spec,
                if behavior == Behavior::Object {
                    "{}"
                } else {
                    "[]"
                },
                ty,
            ),
            Behavior::Null | Behavior::Unknown => self.checked_json_result(ScalarValue::NULL, ty),
        };
        match value {
            Err(err) => {
                let label = match behavior {
                    Behavior::False => "FALSE",
                    Behavior::True => "TRUE",
                    Behavior::Array => "EMPTY ARRAY",
                    Behavior::Object => "EMPTY OBJECT",
                    _ => "NULL",
                };
                Err(behavior_error(err, empty, label, spec))
            }
            _ => value.map(Output::Value),
        }
    }

    pub(super) fn query_json_path(
        &self,
        spec: PathSpec,
        args: &[(ScalarValue, Oid)],
        ty: &SqlType,
        context: sql_function::FunctionContext<'_>,
    ) -> error::Result<Output> {
        let [(doc, _), (path, _), ..] = args else {
            return Err(sql_error::invalid_row());
        };
        if doc.is_null() || path.is_null() {
            return match self.checked_json_result(ScalarValue::NULL, ty) {
                Ok(value) => Ok(Output::Value(value)),
                Err(e) if spec.error == Behavior::Error => Err(e),
                Err(_) => self.path_behavior(spec, false, ty),
            };
        }
        let warn = |message| {
            self.session
                .notices
                .borrow_mut()
                .push(super::super::Notice::new(
                    "WARNING",
                    SqlState::INVALID_PARAMETER_VALUE,
                    message,
                ))
        };
        let evaluate = || -> error::Result<Option<ScalarValue>> {
            sql_function::sql_path_item(spec, args, ty, context, &warn)
                .map_err(physical_expr::Error::from)?
                .map(|raw| self.path_result(spec, &raw, ty))
                .transpose()
        };
        match evaluate() {
            Ok(Some(value)) => Ok(Output::Value(value)),
            Ok(None) => self.path_behavior(spec, true, ty),
            Err(e) if spec.error == Behavior::Error => Err(e),
            Err(e) => {
                let reason = crate::into_diagnostic(e)?;
                if reason.state == SqlState::DIVISION_BY_ZERO
                    || !matches!(&reason.state.code()[..2], "22" | "23")
                        && reason.state != SqlState::SYNTAX_ERROR
                {
                    return Err(reason.into());
                }
                self.path_behavior(spec, false, ty)
            }
        }
    }
}
