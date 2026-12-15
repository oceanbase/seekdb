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

use row_data::Value;
use sql_decimal::Decimal;
use crate::SelectColumn;
use sql_types::{
    CollationCoercibility, IntegerType, IntegerWidth, SqlType, TextCollation,
    TextType,
};

use crate::session::QueryError;

enum Projection {
    Keep,
    Composite(usize),
    Field(usize, CompositeField),
    Expand(Vec<CompositeField>),
}

#[derive(Clone)]
pub(crate) struct CompositeField {
    pub name: String,
    pub data_type: String,
}

impl CompositeField {
    fn sql_type(&self) -> Option<SqlType> {
        let base = self.data_type.split(['(', '[']).next().unwrap_or_default();
        Some(match base {
            "smallint" | "int2" => SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits16)),
            "integer" | "int" | "int4" => SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits32)),
            "bigint" | "int8" => SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits64)),
            "real" | "float4" | "double" | "float" | "float8" | "numeric" | "decimal" => {
                SqlType::Decimal(sql_types::DecimalType::declare(65, 30).ok()?)
            }
            _ => return None,
        })
    }

    fn value(&self, text: String) -> Result<Value, QueryError> {
        Ok(match self.sql_type() {
            Some(SqlType::Integer(_)) => Value::Signed(text.parse().map_err(|_| QueryError::InvalidRow)?),
            Some(SqlType::Decimal(_)) => Value::Decimal(std::sync::Arc::new(
                Decimal::from_sql_text(text.as_bytes()).map_err(|_| QueryError::InvalidRow)?,
            )),
            _ => text_value(text),
        })
    }
}

pub(crate) struct Normalized {
    pub sql: Vec<u8>,
    projections: Vec<Projection>,
}

impl Normalized {
    pub fn emit(
        &self,
        columns: &[SelectColumn],
        rows: Vec<Vec<Value>>,
        emit: &mut dyn FnMut(&[SelectColumn], Vec<Vec<Value>>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let mut projected_columns = Vec::new();
        for (column, projection) in columns.iter().zip(&self.projections) {
            match projection {
                Projection::Keep | Projection::Composite(_) => projected_columns.push(column.clone()),
                Projection::Field(_, field) => {
                    let mut column = column.clone();
                    column.name = field.name.as_bytes().to_vec();
                    column.original_name = column.name.clone();
                    if let Some(ty) = field.sql_type() {
                        column.descriptor.ty = ty;
                    }
                    projected_columns.push(column);
                }
                Projection::Expand(fields) => {
                    for field in fields {
                        let mut column = column.clone();
                        column.name = field.name.as_bytes().to_vec();
                        column.original_name = column.name.clone();
                        if let Some(ty) = field.sql_type() {
                            column.descriptor.ty = ty;
                        }
                        projected_columns.push(column);
                    }
                }
            }
        }
        let rows = rows.into_iter().map(|row| {
            let mut projected = Vec::new();
            for (value, projection) in row.into_iter().zip(&self.projections) {
                match projection {
                    Projection::Keep => projected.push(value),
                    Projection::Composite(width) => {
                        projected.push(map_composite(value, |mut fields| {
                            fields.resize(*width, None);
                            fields.truncate(*width);
                            fields
                        })?);
                    }
                    Projection::Field(index, field) => {
                        let fields = composite_fields(&value)?;
                        projected.push(match fields.and_then(|fields| fields.into_iter().nth(*index).flatten()) {
                            Some(text) => field.value(text)?,
                            None => Value::Null,
                        });
                    }
                    Projection::Expand(projected_fields) => {
                        let fields = composite_fields(&value)?;
                        for (index, field) in projected_fields.iter().enumerate() {
                            projected.push(match fields.as_ref().and_then(|fields| fields.get(index).cloned().flatten()) {
                                Some(text) => field.value(text)?,
                                None => Value::Null,
                            });
                        }
                    }
                }
            }
            Ok(projected)
        }).collect::<Result<Vec<_>, QueryError>>()?;
        emit(&projected_columns, rows)
    }
}

pub(crate) fn normalize(
    source: &[u8],
    table: &[u8],
    mut resolve: impl FnMut(&str) -> Option<Vec<CompositeField>>,
) -> Option<Normalized> {
    let text = std::str::from_utf8(source).ok()?.trim().trim_end_matches(';');
    let lower = text.to_ascii_lowercase();
    let rest = lower.strip_prefix("select ")?;
    let from = super::partition::find_top_level(rest, " from ")?;
    let select_start = 7;
    let from_start = select_start + from;
    let table_columns = super::alter::table_columns(table)?;
    let mut projections = Vec::new();
    let mut rewritten = Vec::new();
    let mut changed = false;
    for expression in super::partition::split_top_level(&text[select_start..from_start]) {
        let expression = expression.trim();
        let composite = expression.strip_prefix('(').and_then(|expression| {
            let close = expression.find(')')?;
            let column = &expression[..close];
            let suffix = &expression[close + 1..];
            Some((column.trim().trim_matches('"'), suffix))
        });
        if let Some((column, suffix)) = composite {
            let data_type = table_columns.iter().find(|(name, _)| name == column)?.1.clone();
            let fields = resolve(&data_type)?;
            if let Some(field) = suffix.strip_prefix('.').filter(|field| *field != "*") {
                let field = field.split_whitespace().next()?.trim_matches('"');
                let index = fields.iter().position(|candidate| candidate.name == field)?;
                let field = fields[index].clone();
                rewritten.push(column.to_owned());
                projections.push(Projection::Field(index, field));
                changed = true;
                continue;
            }
            if suffix == ".*" {
                rewritten.push(column.to_owned());
                projections.push(Projection::Expand(fields));
                changed = true;
                continue;
            }
            return None;
        }
        rewritten.push(expression.to_owned());
        let column = expression.trim_matches('"');
        if let Some((_, data_type)) = table_columns.iter().find(|(name, _)| name == column) {
            if let Some(fields) = resolve(data_type) {
                projections.push(Projection::Composite(fields.len()));
                changed = true;
                continue;
            }
        }
        projections.push(Projection::Keep);
    }
    if !changed {
        return None;
    }
    let mut sql = String::with_capacity(text.len());
    sql.push_str("select ");
    sql.push_str(&rewritten.join(", "));
    sql.push_str(&text[from_start..]);
    let names = table_columns.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>();
    let sql = quote_identifiers(&sql, &names);
    Some(Normalized { sql: sql.into_bytes(), projections })
}

pub(crate) fn quote_identifiers(source: &str, names: &[&str]) -> String {
    let mut output = String::with_capacity(source.len());
    let mut index = 0;
    let mut quote = None;
    while index < source.len() {
        let byte = source.as_bytes()[index];
        if let Some(delimiter) = quote {
            let character = source[index..].chars().next().expect("valid character boundary");
            output.push(character);
            index += character.len_utf8();
            if byte == delimiter {
                quote = None;
            }
            continue;
        }
        if matches!(byte, b'\'' | b'"' | b'`') {
            quote = Some(byte);
            let character = source[index..].chars().next().expect("valid character boundary");
            output.push(character);
            index += character.len_utf8();
            continue;
        }
        if byte.is_ascii_alphabetic() || byte == b'_' {
            let end = source[index..].find(|character: char| !character.is_ascii_alphanumeric() && character != '_')
                .map_or(source.len(), |offset| index + offset);
            let identifier = &source[index..end];
            if names.iter().any(|name| identifier.eq_ignore_ascii_case(name)) {
                output.push('`');
                output.push_str(identifier);
                output.push('`');
            } else {
                output.push_str(identifier);
            }
            index = end;
            continue;
        }
        let character = source[index..].chars().next().expect("valid character boundary");
        output.push(character);
        index += character.len_utf8();
    }
    output
}

pub(crate) fn format(fields: &[Option<String>]) -> String {
    let fields = fields.iter().map(|field| field.as_ref().map(|field| {
        let quote = field.is_empty() || field.bytes().any(|byte| matches!(byte, b',' | b'(' | b')' | b'"' | b'\\' | b' ' | b'\t'));
        let escaped = field.replace('\\', "\\\\").replace('"', "\\\"");
        if quote { format!("\"{escaped}\"") } else { escaped }
    }).unwrap_or_default()).collect::<Vec<_>>();
    format!("({})", fields.join(","))
}

pub(crate) fn parse(input: &str) -> Option<Vec<Option<String>>> {
    let inner = input.strip_prefix('(')?.strip_suffix(')')?;
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut was_quoted = false;
    let mut escaped = false;
    let mut depth = 0usize;
    for character in inner.chars() {
        if escaped {
            field.push(character);
            escaped = false;
            continue;
        }
        if quoted && character == '\\' {
            escaped = true;
            continue;
        }
        if character == '"' && depth == 0 {
            quoted = !quoted;
            was_quoted = true;
            continue;
        }
        if !quoted {
            match character {
                '(' => depth += 1,
                ')' => depth = depth.checked_sub(1)?,
                ',' if depth == 0 => {
                    fields.push((was_quoted || !field.is_empty()).then_some(std::mem::take(&mut field)));
                    was_quoted = false;
                    continue;
                }
                _ => {}
            }
        }
        field.push(character);
    }
    if quoted || escaped || depth != 0 {
        return None;
    }
    fields.push((was_quoted || !field.is_empty()).then_some(field));
    Some(fields)
}

fn composite_fields(value: &Value) -> Result<Option<Vec<Option<String>>>, QueryError> {
    match value {
        Value::Null => Ok(None),
        Value::Text(bytes, _) => parse(std::str::from_utf8(bytes).map_err(|_| QueryError::InvalidRow)?)
            .map(Some).ok_or(QueryError::InvalidRow),
        _ => Err(QueryError::InvalidRow),
    }
}

fn map_composite(
    value: Value,
    change: impl FnOnce(Vec<Option<String>>) -> Vec<Option<String>>,
) -> Result<Value, QueryError> {
    let Some(fields) = composite_fields(&value)? else { return Ok(Value::Null) };
    Ok(text_value(format(&change(fields))))
}

fn text_value(text: String) -> Value {
    Value::Text(
        text.into_bytes().into(),
        TextType::utf8mb4(TextCollation::Utf8mb4Bin, CollationCoercibility::Coercible),
    )
}
