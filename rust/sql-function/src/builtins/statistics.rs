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

//! JSON text input for PostgreSQL extended statistics. Raw JSON preserves
//! duplicate keys, field order and the distinction between integers and
//! floating point literals until each field has been checked.

use crate::FunctionError;
use json::postgres::{self, ObjectOutput};
use sql_error::{Diagnostic, SqlState};
use sql_types::{
    postgres::{integer, FloatText},
    Oid,
};
use std::collections::HashSet;
use std::fmt::{self, Write};

const MAX_DIMENSIONS: i16 = 8;
const BAD_JSON: &str = "Input data must be valid JSON.";
const SCALAR: &str = "Unexpected scalar has been found.";
const ARRAY: &str = "Array has been found at an unexpected location.";

struct Item {
    attributes: Vec<i16>,
    value: Value,
}

enum Value {
    Distinct(i32),
    Dependency { dependent: i16, degree: f64 },
}

struct Attributes<'a>(&'a [i16]);

impl fmt::Display for Attributes<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_char('[')?;
        for (i, n) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{n}")?;
        }
        f.write_char(']')
    }
}

impl fmt::Display for Item {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, r#"{{"attributes": {}, "#, Attributes(&self.attributes))?;
        match self.value {
            Value::Distinct(n) => write!(f, r#""ndistinct": {n}"#)?,
            Value::Dependency { dependent, degree } => {
                write!(f, r#""dependency": {dependent}, "degree": "#)?;
                if degree.is_finite() {
                    write!(f, "{degree:.6}")?;
                } else {
                    write!(f, "{}", FloatText(degree))?;
                }
            }
        }
        f.write_char('}')
    }
}

fn scalar(raw: &str) -> Result<String, String> {
    if raw.starts_with('"') {
        postgres::extract_path(raw, &[], true)
            .map_err(|_| BAD_JSON)?
            .ok_or_else(|| BAD_JSON.into())
    } else {
        Ok(raw.to_owned())
    }
}

fn number(raw: &str, key: &str) -> Result<String, String> {
    match raw.as_bytes().first() {
        Some(b'[') => Err(ARRAY.into()),
        Some(b'{') => Err(format!(r#"Value of "{key}" must be an integer."#)),
        _ => scalar(raw),
    }
}

fn integer_field<T: TryFrom<i128>>(raw: &str, key: &str) -> Result<T, String> {
    integer::signed(&number(raw, key)?)
        .ok()
        .and_then(|v| T::try_from(v).ok())
        .ok_or_else(|| format!(r#"Key "{key}" has an incorrect value."#))
}

fn attributes(raw: &str) -> Result<Vec<i16>, String> {
    match raw.as_bytes().first() {
        Some(b'[') => (),
        Some(b'{') => {
            return Err(r#"Value of "attributes" must be an array of attribute numbers."#.into())
        }
        _ => return Err(SCALAR.into()),
    }
    let mut values = Vec::new();
    for token in postgres::array_elements(raw).map_err(|_| BAD_JSON)? {
        if token == "null" {
            return Err("Attribute number array cannot be null.".into());
        }
        if token.starts_with('{') {
            return Err("Attribute lists can only contain attribute numbers.".into());
        }
        let attr: i16 = integer_field(token, "attributes")?;
        if attr == 0 || attr < -MAX_DIMENSIONS {
            return Err(format!(
                r#"Invalid "attributes" element has been found: {attr}."#
            ));
        }
        // Column numbers increase; expression numbers follow columns in
        // the order -1, -2, ... . This also rules out duplicate numbers.
        if let Some(&prev) = values.last() {
            if !(if prev > 0 {
                attr > prev || attr < 0
            } else {
                attr < prev
            }) {
                return Err(format!(
                    r#"Invalid "attributes" element has been found: {attr} cannot follow {prev}."#
                ));
            }
        }
        values.push(attr);
    }
    if values.is_empty() {
        return Err(r#"The "attributes" key must be a non-empty array."#.into());
    }
    Ok(values)
}

fn item(raw: &str, ty: Oid) -> Result<Item, String> {
    match raw.as_bytes().first() {
        Some(b'{') => (),
        Some(b'[') => return Err(ARRAY.into()),
        _ if raw == "null" => return Err("Item list elements cannot be null.".into()),
        _ => return Err(SCALAR.into()),
    }
    let mut attrs = None;
    let mut distinct = None;
    let mut dependency = None;
    let mut degree = None;
    let fields = postgres::object_entries(raw, ObjectOutput::Jsonb).map_err(|_| BAD_JSON)?;
    for (name, value) in fields {
        let raw = value.as_deref().ok_or(BAD_JSON)?;
        let key = name.as_str();
        match (ty, key) {
            (_, "attributes") if attrs.is_none() => attrs = Some(attributes(raw)?),
            (Oid::PG_NDISTINCT, "ndistinct") if distinct.is_none() => {
                distinct = Some(integer_field(raw, key)?)
            }
            (Oid::PG_DEPENDENCIES, "dependency") if dependency.is_none() => {
                let id: i16 = integer_field(raw, key)?;
                if id == 0 || id < -MAX_DIMENSIONS {
                    return Err(format!(r#"Key "dependency" has an incorrect value: {id}."#));
                }
                dependency = Some(id);
            }
            (Oid::PG_DEPENDENCIES, "degree") if degree.is_none() => {
                let n = number(raw, key)?;
                degree = Some(
                    n.trim_ascii()
                        .parse::<f64>()
                        .map_err(|_| r#"Key "degree" has an incorrect value."#)?,
                );
            }
            (_, "attributes")
            | (Oid::PG_NDISTINCT, "ndistinct")
            | (Oid::PG_DEPENDENCIES, "dependency" | "degree") => {
                return Err(format!(r#"Multiple "{key}" keys are not allowed."#));
            }
            (Oid::PG_NDISTINCT, _) => {
                return Err(r#"Only allowed keys are "attributes" and "ndistinct"."#.into())
            }
            _ => {
                return Err(
                    r#"Only allowed keys are "attributes", "dependency", and "degree"."#.into(),
                )
            }
        }
    }
    let missing = |key| format!(r#"Item must contain "{key}" key."#);
    let attributes = attrs.ok_or_else(|| missing("attributes"))?;
    let value = if ty == Oid::PG_NDISTINCT {
        let n = distinct.ok_or_else(|| missing("ndistinct"))?;
        if !(2..=MAX_DIMENSIONS as usize).contains(&attributes.len()) {
            return Err(format!(
                r#"The "attributes" key must contain an array of at least 2 and no more than {MAX_DIMENSIONS} attributes."#
            ));
        }
        Value::Distinct(n)
    } else {
        let dependent = dependency.ok_or_else(|| missing("dependency"))?;
        let degree = degree.ok_or_else(|| missing("degree"))?;
        if attributes.len() >= MAX_DIMENSIONS as usize {
            return Err(format!(
                r#"The "attributes" key must contain an array of at least 1 and no more than {} elements."#,
                MAX_DIMENSIONS - 1
            ));
        }
        if attributes.contains(&dependent) {
            return Err(format!(
                r#"Item "dependency" with value {dependent} has been found in the "attributes" list."#
            ));
        }
        Value::Dependency { dependent, degree }
    };
    Ok(Item { attributes, value })
}

fn parse(raw: &str, ty: Oid) -> Result<String, String> {
    let input = raw.trim_ascii();
    if !input.starts_with('[') {
        postgres::validate(input).map_err(|_| BAD_JSON)?;
        return Err(if input.starts_with('{') {
            "Initial element must be an array."
        } else {
            SCALAR
        }
        .into());
    }
    let rows = postgres::array_elements(input).map_err(|_| BAD_JSON)?;
    if rows.is_empty() {
        return Err("Item array cannot be empty.".into());
    }
    let items = rows
        .into_iter()
        .map(|raw| item(raw, ty))
        .collect::<Result<Vec<_>, _>>()?;
    let mut seen = HashSet::new();
    let mut largest: &[i16] = &[];
    for item in &items {
        let attrs = item.attributes.as_slice();
        let key = match item.value {
            Value::Distinct(_) => None,
            Value::Dependency { dependent, .. } => Some(dependent),
        };
        if !seen.insert((attrs, key)) {
            let suffix = key
                .map(|n| format!(r#" for key "dependency" and value {n}"#))
                .unwrap_or_default();
            return Err(format!(
                r#"Duplicated "attributes" array has been found: {}{suffix}."#,
                Attributes(attrs)
            ));
        }
        if attrs.len() > largest.len() {
            largest = attrs;
        }
    }
    let mut output = String::from("[");
    for item in &items {
        let attrs = &item.attributes;
        if output.len() > 1 {
            output.push_str(", ");
        }
        if matches!(item.value, Value::Distinct(_)) && !attrs.iter().all(|v| largest.contains(v)) {
            return Err(format!(
                r#""attributes" array {} must be a subset of array {}."#,
                Attributes(attrs),
                Attributes(largest)
            ));
        }
        write!(output, "{item}").expect("writing to a String cannot fail");
    }
    output.push(']');
    Ok(output)
}

pub(super) fn input(raw: &str, ty: Oid) -> Result<String, FunctionError> {
    parse(raw, ty).map_err(|detail| {
        let mut report = Diagnostic::error(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!(r#"malformed {}: "{raw}""#, ty.name()),
        );
        report.detail = Some(detail);
        FunctionError::Function(Box::new(report))
    })
}
