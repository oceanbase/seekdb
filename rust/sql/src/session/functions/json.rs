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

//! to_json uses type output for scalar values and the live row descriptor for records.
use super::{Calls, ScalarValue};
use sql_types::{postgres::Array, Oid, SqlType};

fn quote(value: &str) -> error::Result<String> {
    serde_json::to_string(value).map_err(|_| sql_error::invalid_row())
}

impl Calls<'_> {
    pub(super) fn to_json(&self, value: &ScalarValue, ty: Oid) -> error::Result<String> {
        if value.is_null() {
            return Ok("null".to_owned());
        }
        if !ty.is_builtin() && self.access.resolver()?.is_enum(ty)? {
            let declaration = self.access.resolver()?.resolve_type(ty, -1, Oid::INVALID)?;
            return quote(value.view(&declaration).and_then(|v| v.named_enum_label()).map_err(|_| sql_error::invalid_row())?);
        }
        let text = scalar::postgres_text(value, ty.as_builtin().unwrap_or(Oid::TEXT))
            .map_err(|_| sql_error::invalid_row())?;
        self.json_field(
            ty.as_builtin()
                .map(Oid::sql_type)
                .or_else(|| SqlType::opaque(ty, -1, Oid::INVALID))
                .ok_or_else(sql_error::invalid_row)?,
            &text,
        )
    }

    fn json_field(&self, ty: SqlType, text: &str) -> error::Result<String> {
        match ty.builtin() {
            Some(Oid::BOOL) => Ok(match text {
                "t" | "true" => "true",
                "f" | "false" => "false",
                _ => return Err(sql_error::invalid_row()),
            }
            .to_owned()),
            Some(Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::NUMERIC | Oid::FLOAT4 | Oid::FLOAT8)
                if !matches!(text, "NaN" | "Infinity" | "-Infinity") =>
            {
                Ok(text.to_owned())
            }
            Some(Oid::JSON | Oid::JSONB) => Ok(text.to_owned()),
            Some(array) if array.array_element().is_some() => {
                let element = array.array_element().ok_or_else(sql_error::invalid_row)?;
                let items = Array::parse(text, array).ok_or_else(sql_error::invalid_row)?;
                let fields = items
                    .elements
                    .iter()
                    .map(|v| match v {
                        None => Ok("null".to_owned()),
                        Some(value) => self.json_field(element.sql_type(), value),
                    })
                    .collect::<error::Result<Vec<_>>>()?;
                Ok(format!("[{}]", fields.join(",")))
            }
            Some(_) => quote(text),
            None => {
                let columns = self
                    .access
                    .resolver()?
                    .composite_fields(ty.base_type().oid())?;
                let mut values = values::record::parse(text.as_bytes())
                    .map_err(|_| sql_error::invalid_row())?;
                if columns.is_empty() && text == "()" {
                    values.clear();
                }
                if columns.len() != values.len() {
                    return Err(sql_error::invalid_row());
                }
                let fields = columns
                    .into_iter()
                    .zip(values)
                    .map(|((name, ty), value)| {
                        let output = match value {
                            None => "null".to_owned(),
                            Some(bytes) => self.json_field(
                                ty,
                                std::str::from_utf8(&bytes)
                                    .map_err(|_| sql_error::invalid_row())?,
                            )?,
                        };
                        Ok(format!("{}:{output}", quote(&name)?))
                    })
                    .collect::<error::Result<Vec<_>>>()?;
                Ok(format!("{{{}}}", fields.join(",")))
            }
        }
    }
}
