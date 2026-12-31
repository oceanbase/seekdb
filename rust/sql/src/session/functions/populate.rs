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

//! Convert JSON object members using the target row's catalog declaration.
//! An absent key inherits a base field. An explicit null replaces it.
use super::{system_view::text, text_arg, Calls, Diagnostic, ScalarValue, SqlState};
use ::json::postgres::{array_elements, object_entries, ObjectOutput};
use sql_types::{
    postgres::{
        routines::{PopulateMode, SessionFunction},
        Array, ArrayDimension,
    },
    Oid, SqlType,
};
use std::collections::HashMap;

type Fields = Vec<(String, SqlType)>;

fn output(value: &ScalarValue, ty: &SqlType) -> error::Result<Option<String>> {
    if value.is_null() {
        return Ok(None);
    }
    let oid = ty.base_type().builtin().unwrap_or(Oid::TEXT);
    Ok(Some(physical_expr::type_output(value, oid)?))
}

fn record(row: &[ScalarValue], fields: &Fields) -> error::Result<ScalarValue> {
    let mut data = vec![b'('];
    for (i, (value, (_, ty))) in row.iter().zip(fields).enumerate() {
        if i != 0 {
            data.push(b',');
        }
        if let Some(raw) = output(value, ty)? {
            values::record::append(&mut data, raw.as_bytes());
        }
    }
    data.push(b')');
    Ok(ScalarValue::binary(data.into()))
}

fn invalid(message: impl Into<String>) -> error::Error {
    Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, message).into()
}

fn malformed() -> error::Error {
    let mut error = Diagnostic::error(
        SqlState::INVALID_TEXT_REPRESENTATION,
        "malformed JSON array",
    );
    error.detail =
        Some("Multidimensional arrays must have sub-arrays with matching dimensions.".into());
    error.into()
}

fn expected_array(key: &str, path: &[usize]) -> error::Error {
    let mut error = Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION, "expected JSON array");
    let at = if path.is_empty() {
        "value".to_owned()
    } else {
        let indices = path.iter().map(|n| format!("[{n}]")).collect::<String>();
        format!("array element {indices}")
    };
    error.hint = Some(format!(r#"See the {at} of key "{key}"."#));
    error.into()
}

impl Calls<'_> {
    fn populate_type(
        &self,
        oid: Oid,
        mode: PopulateMode,
        binary: bool,
        result: Option<&SqlType>,
    ) -> error::Result<(SqlType, Fields)> {
        let name = if binary { "jsonb" } else { "json" };
        let suffix = if mode == PopulateMode::Set { "set" } else { "" };
        if oid == Oid::RECORD || matches!(mode, PopulateMode::ToRecord | PopulateMode::ToSet) {
            if let Some(fields) = result
                .and_then(SqlType::record_fields)
                .filter(|fields| !fields.is_empty())
            {
                return Ok((Oid::RECORD.sql_type(), fields.to_vec()));
            }
            if matches!(mode, PopulateMode::ToRecord | PopulateMode::ToSet) {
                let mut report = Diagnostic::error(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "could not determine row type for result of a record-returning function",
                );
                report.hint = Some("Provide a column definition list when calling the function in the FROM clause.".into());
                return Err(report.into());
            }
            let mut error = Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!(
                    "could not determine row type for result of {name}_populate_record{suffix}"
                ),
            );
            error.hint = Some("Provide a non-null record argument, or call the function in the FROM clause using a column definition list.".into());
            return Err(error.into());
        }
        let ty = self
            .access
            .resolver()?
            .resolve_type(oid, -1, Oid::INVALID)?;
        if !ty.base_type().is_composite() {
            return Err(Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                format!("first argument of {name}_populate_record{suffix} must be a row type"),
            )
            .into());
        }
        let fields = self
            .access
            .resolver()?
            .composite_fields(ty.base_type().oid())?;
        Ok((ty, fields))
    }

    pub(super) fn populate_scalar(
        &self,
        oid: Oid,
        mode: PopulateMode,
        args: &[ScalarValue],
        result: Option<&SqlType>,
    ) -> error::Result<ScalarValue> {
        let layout = args.first().and_then(ScalarValue::record_type);
        let (ty, fields) = self.populate_type(oid, mode, args.len() == 2, layout.or(result))?;
        if let [doc] = args {
            if doc.is_null() {
                return Ok(ScalarValue::NULL);
            }
            return record(
                &self.populate_object(&ty, &fields, &ScalarValue::NULL, text_arg(doc)?.trim())?,
                &fields,
            );
        }
        let [base, doc, ..] = args else {
            return Err(sql_error::invalid_row());
        };
        if doc.is_null() {
            return Ok(if mode == PopulateMode::Validate {
                ScalarValue::NULL
            } else {
                base.clone()
            });
        }
        let row = self.populate_object(&ty, &fields, base, text_arg(doc)?.trim());
        if mode == PopulateMode::Validate {
            return match row {
                Ok(_) => Ok(ScalarValue::boolean(true)),
                Err(err) => {
                    let report = crate::into_diagnostic(err)?;
                    if matches!(&report.state.code()[..2], "22" | "23") {
                        Ok(ScalarValue::boolean(false))
                    } else {
                        Err(report.into())
                    }
                }
            };
        }
        let value = record(&row?, &fields)?;
        if let Some(layout) = layout {
            return Ok(value
                .with_record_type(layout)
                .map_err(physical_expr::Error::from)?);
        }
        Ok(value)
    }

    pub(super) fn populate_rows(
        &self,
        oid: Oid,
        mode: PopulateMode,
        args: &[ScalarValue],
        result: Option<&SqlType>,
    ) -> error::Result<Vec<Vec<ScalarValue>>> {
        let binary = if args.len() == 1 {
            oid == Oid::JSONB
        } else {
            args.len() == 2
        };
        let layout = args.first().and_then(ScalarValue::record_type);
        let (ty, fields) = self.populate_type(oid, mode, binary, layout.or(result))?;
        let (base, doc) = match args {
            [doc] => (&ScalarValue::NULL, doc),
            [base, doc, ..] => (base, doc),
            _ => return Err(sql_error::invalid_row()),
        };
        if !matches!(mode, PopulateMode::Set | PopulateMode::ToSet) {
            let input = if doc.is_null() {
                "{}"
            } else {
                text_arg(doc)?.trim()
            };
            return Ok(vec![self.populate_object(&ty, &fields, base, input)?]);
        }
        if doc.is_null() {
            return Ok(Vec::new());
        }
        let input = text_arg(doc)?.trim();
        let name = match (mode, binary) {
            (PopulateMode::ToSet, true) => "jsonb_to_recordset",
            (PopulateMode::ToSet, false) => "json_to_recordset",
            (_, true) => "jsonb_populate_recordset",
            (_, false) => "json_populate_recordset",
        };
        if !input.starts_with('[') {
            let what = if binary {
                "a non-array"
            } else if input.starts_with('{') {
                "an object"
            } else {
                "a scalar"
            };
            return Err(invalid(format!("cannot call {name} on {what}")));
        }
        array_elements(input)
            .map_err(|_| physical_expr::Error::InvalidText)?
            .into_iter()
            .map(|item| {
                if !item.starts_with('{') {
                    return Err(invalid(format!(
                        "argument of {name} must be an array of objects"
                    )));
                }
                let row = self.populate_object(&ty, &fields, base, item)?;
                // Without a fixed descriptor ProjectSet receives a complete row
                // value, as the individual fields can vary with each input.
                if let Some(layout) = layout {
                    let value = record(&row, &fields)?
                        .with_record_type(layout)
                        .map_err(physical_expr::Error::from)?;
                    Ok(vec![value])
                } else {
                    Ok(row)
                }
            })
            .collect()
    }

    fn populate_object(
        &self,
        ty: &SqlType,
        fields: &Fields,
        base: &ScalarValue,
        raw: &str,
    ) -> error::Result<Vec<ScalarValue>> {
        if !raw.starts_with('{') {
            return Err(invalid(if raw.starts_with('[') {
                "cannot call populate_composite on an array"
            } else {
                "cannot call populate_composite on a scalar"
            }));
        }
        let members = object_entries(raw, ObjectOutput::Jsonb)
            .map_err(|_| physical_expr::Error::InvalidText)?
            .into_iter()
            .collect::<HashMap<_, _>>();
        let mut row = Vec::with_capacity(fields.len());
        for (slot, (key, target)) in fields.iter().enumerate() {
            let old = physical_expr::record::field(base.clone(), slot, target.clone())?;
            let value = match members.get(key) {
                None if !base.is_null() => old,
                raw => self.populate_field(
                    target,
                    key,
                    &old,
                    raw.and_then(|v| v.as_deref()).unwrap_or("null"),
                )?,
            };
            row.push(value);
        }
        if ty.is_domain() {
            self.invoke(
                SessionFunction::DomainInput(ty.oid(), None),
                &[record(&row, fields)?],
            )?;
        }
        Ok(row)
    }

    pub(super) fn json_conversion(
        &self,
        raw: sql_function::JsonInput<'_>,
        ty: &SqlType,
    ) -> error::Result<ScalarValue> {
        use sql_function::JsonInput;
        let base = ty.base_type();
        let value = match raw {
            JsonInput::Null => ScalarValue::NULL,
            JsonInput::Document(s) if base.is_composite() => {
                let fields = self.access.resolver()?.composite_fields(base.oid())?;
                let row = self.populate_object(base, &fields, &ScalarValue::NULL, s)?;
                record(&row, &fields)?
            }
            JsonInput::Document(s) if base.oid().is_true_array() || base.record_element().is_some() => {
                if !s.starts_with('[') {
                    return Err(Diagnostic::error(
                        SqlState::INVALID_TEXT_REPRESENTATION, "expected JSON array",
                    ).into());
                }
                self.populate_field(base, "", &ScalarValue::NULL, s)?
            }
            JsonInput::Text(s) if base.record_element().is_some() => self.array_literal(base, s)?,
            JsonInput::Text(s) | JsonInput::Document(s) => self.read_input(&text(s), base)?,
        };
        if ty.is_domain() {
            self.invoke(SessionFunction::DomainInput(ty.oid(), None), &[value])
        } else {
            Ok(value)
        }
    }

    fn array_literal(&self, ty: &SqlType, raw: &str) -> error::Result<ScalarValue> {
        let oid = ty.record_element().ok_or_else(sql_error::invalid_row)?;
        let element = self.access.resolver()?.function_type(oid)?;
        let mut array = Array::try_parse(raw, Oid::TEXT_ARRAY).map_err(|err| {
            physical_expr::Error::from(sql_function::conversion::array_input_error(raw, err))
        })?;
        for item in &mut array.elements {
            let value = match item.as_deref() {
                None => ScalarValue::NULL,
                Some(input) => self.read_input(&text(input), element.base_type())?,
            };
            if element.is_domain() {
                self.invoke(SessionFunction::DomainInput(oid, None), std::slice::from_ref(&value))?;
            }
            *item = output(&value, &element)?;
        }
        Ok(text(&array.to_string()))
    }

    fn populate_field(
        &self,
        ty: &SqlType,
        key: &str,
        old: &ScalarValue,
        raw: &str,
    ) -> error::Result<ScalarValue> {
        let base = ty.base_type();
        let value = if raw == "null" {
            ScalarValue::NULL
        } else if !raw.starts_with('"') && base.is_composite() {
            let fields = self.access.resolver()?.composite_fields(base.oid())?;
            let row = self.populate_object(base, &fields, old, raw)?;
            record(&row, &fields)?
        } else if !raw.starts_with('"')
            && (base.oid().is_true_array() || base.record_element().is_some())
        {
            let element = if let Some(record) = base.record_element() {
                self.access.resolver()?.function_type(record)?
            } else {
                let oid = base
                    .oid()
                    .array_element()
                    .ok_or_else(sql_error::invalid_row)?;
                SqlType::from_catalog(oid, base.typmod(), oid.default_collation())
                    .unwrap_or_else(|| oid.sql_type())
            };
            let mut elements = Vec::new();
            let mut dimensions = Vec::new();
            self.populate_array(
                key,
                &element,
                raw,
                &mut Vec::new(),
                &mut dimensions,
                &mut elements,
            )?;
            if elements.is_empty() {
                dimensions.clear();
            }
            text(
                &Array {
                    elements,
                    dimensions,
                }
                .to_string(),
            )
        } else {
            let decoded;
            let input = if raw.starts_with('"') && !matches!(base.oid(), Oid::JSON | Oid::JSONB) {
                decoded = ::json::postgres::unquote(raw)
                    .map_err(|_| physical_expr::Error::InvalidText)?;
                &decoded
            } else {
                raw
            };
            if base.record_element().is_some() {
                self.array_literal(base, input)?
            } else {
                self.read_input(&text(input), base)?
            }
        };
        if ty.is_domain() {
            self.invoke(
                SessionFunction::DomainInput(ty.oid(), None),
                std::slice::from_ref(&value),
            )?;
        }
        Ok(value)
    }

    fn populate_array(
        &self,
        key: &str,
        ty: &SqlType,
        raw: &str,
        path: &mut Vec<usize>,
        dimensions: &mut Vec<ArrayDimension>,
        elements: &mut Vec<Option<String>>,
    ) -> error::Result<()> {
        if !raw.starts_with('[') {
            return Err(expected_array(key, path));
        }
        let depth = path.len();
        if depth >= Array::MAX_DIMENSIONS {
            return Err(malformed());
        }
        let values = array_elements(raw).map_err(|_| physical_expr::Error::InvalidText)?;
        let len = i32::try_from(values.len()).map_err(|_| malformed())?;
        // The first branch fixes the SQL array rank. At the leaf level a
        // later JSON array is a single value (valid for e.g. jsonb[]), never
        // an extra dimension that would change the shape of earlier rows.
        let nested = if depth == dimensions.len() {
            dimensions.push(ArrayDimension { lower: 1, len });
            values.first().is_some_and(|v| v.starts_with('['))
        } else {
            if dimensions[depth].len != len {
                return Err(malformed());
            }
            depth + 1 < dimensions.len()
        };
        for (i, raw) in values.into_iter().enumerate() {
            if nested {
                path.push(i);
                self.populate_array(key, ty, raw, path, dimensions, elements)?;
                path.pop();
            } else {
                let value = self.populate_field(ty, key, &ScalarValue::NULL, raw)?;
                elements.push(output(&value, ty)?);
            }
        }
        Ok(())
    }
}
