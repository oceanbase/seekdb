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
// See the License for the specific language governing permissions and

use std::collections::BTreeMap;

use json::{Document, DuplicatePolicy, ParseOptions};
use sql_decimal::Decimal;

use crate::bridge::ffi::{BootstrapVariableRow, RuntimeVariableInputs};
use crate::catalog::timestamp_micros;
use crate::tables::live_table_version;
use crate::{CatalogTable, Error, FieldValue, Result, Statement};

const DECLARATIONS: &[u8] =
    include_bytes!("../../../../../src/share/system_variable/ob_system_variable_init.json");
const INVALID_STARTUP_VALUE: Error = Error::Engine(-4226);
const INVALID_NUMERIC_STARTUP_VALUE: Error = Error::Engine(-5114);

#[derive(Clone, Copy, Eq, PartialEq)]
enum Projection {
    Catalog,
    Provisional,
}

pub(super) fn initial_rows(inputs: &RuntimeVariableInputs) -> Result<Vec<BootstrapVariableRow>> {
    startup_rows(inputs, Projection::Catalog)
}

pub(super) fn provisional_rows(inputs: &RuntimeVariableInputs) -> Result<Vec<BootstrapVariableRow>> {
    startup_rows(inputs, Projection::Provisional)
}

/// Write cold-start variables and their first revision in the caller's transaction.
pub(crate) fn seed_in(
    statement: &mut Statement<'_>,
    revision: i64,
    rows: &[BootstrapVariableRow],
) -> Result<()> {
    if rows.is_empty() || revision <= 0 {
        return Err(Error::InvalidArgument);
    }
    let current = CatalogTable::SystemVariables;
    let history = CatalogTable::SystemVariableHistory;
    let reader = statement.reader();
    let current_layout = live_table_version(&reader, current)?;
    let history_layout = live_table_version(&reader, history)?;
    let now = timestamp_micros()?;
    for row in rows {
        statement.insert_tuple(current, current_layout, variable_fields(row, now))?;
    }

    let now = timestamp_micros()?;
    for row in rows {
        let fields = variable_fields(row, now);
        let mut history_row = [("is_deleted", FieldValue::Integer(0)); 11];
        history_row[..fields.len()].copy_from_slice(&fields);
        history_row[fields.len()] = ("schema_version", FieldValue::Integer(revision));
        statement.insert_tuple(history, history_layout, history_row)?;
    }
    Ok(())
}

fn variable_fields(row: &BootstrapVariableRow, now: i64) -> [(&'static str, FieldValue<'_>); 9] {
    use FieldValue::{Bytes, Integer, TimestampMicros};
    [
        ("name", Bytes(row.name.as_bytes())),
        ("data_type", Integer(row.data_type)),
        ("value", Bytes(&row.value)),
        ("min_val", Bytes(row.min_val.as_bytes())),
        ("max_val", Bytes(row.max_val.as_bytes())),
        ("info", Bytes(row.info.as_bytes())),
        ("flags", Integer(row.flags)),
        ("gmt_create", TimestampMicros(now)),
        ("gmt_modified", TimestampMicros(now)),
    ]
}

fn startup_rows(
    inputs: &RuntimeVariableInputs,
    projection: Projection,
) -> Result<Vec<BootstrapVariableRow>> {
    let declarations = json::parse(
        DECLARATIONS,
        ParseOptions {
            duplicate_policy: DuplicatePolicy::Reject,
            ..ParseOptions::default()
        },
    )
    .map_err(|_| Error::InvalidData)?;
    let Document::Object(declarations) = declarations else {
        return Err(Error::InvalidData);
    };
    let startup_values = inputs
        .overrides
        .iter()
        .chain(&inputs.defaults)
        .map(|value| (value.name.as_bytes(), value.value.as_slice()))
        .collect::<BTreeMap<_, _>>();
    let mut rows = Vec::new();
    rows.try_reserve(declarations.len())
        .map_err(|_| Error::OutOfMemory)?;
    let collation = inputs.collation.to_string();
    let parallel_target = inputs
        .min_cpu
        .checked_mul(inputs.workers_per_cpu)
        .ok_or(Error::InvalidData)?
        .max(3)
        .to_string();
    for (name, declaration) in declarations {
        let Document::Object(fields) = declaration else {
            return Err(Error::InvalidData);
        };
        if matches!(field(&fields, "placeholder"), Some(Document::Bool(true))) {
            continue;
        }
        if text(&fields, "name")? != name {
            return Err(Error::InvalidData);
        }
        let data_type = text(&fields, "data_type")?;
        let declared_default = text(&fields, "default_value")?.as_bytes();
        let prepared = match startup_values.get(name.as_bytes()) {
            Some(&value) => {
                validate_value(data_type, value)?;
                value
            }
            None => declared_default,
        };
        let value = match (projection, name.as_str()) {
            (Projection::Provisional, "lower_case_table_names") => &b"2"[..],
            (Projection::Catalog, "read_only") => &b"0"[..],
            (Projection::Catalog, "parallel_servers_target") => parallel_target.as_bytes(),
            (Projection::Catalog, "collation_database" | "collation_server"
                | "character_set_database" | "character_set_server") => collation.as_bytes(),
            (Projection::Catalog, "lower_case_table_names") => &b"1"[..],
            (Projection::Catalog, "ob_tcp_invited_nodes") => &b"%"[..],
            _ => prepared,
        };
        let min_val = text(&fields, "min_val")?;
        let max_val = text(&fields, "max_val")?;
        let info = text(&fields, "info")?;
        // The existing catalog fields reserve their final byte for the internal
        // text terminator. Reject oversize inputs rather than publishing a prefix.
        if name.len() >= 128
            || [value.len(), min_val.len(), max_val.len(), info.len()]
                .into_iter()
                .any(|len| len >= 1024)
        {
            return Err(Error::Engine(-4024));
        }
        rows.push(BootstrapVariableRow {
            name,
            data_type: type_code(data_type)?,
            value: value.to_vec(),
            min_val: min_val.to_owned(),
            max_val: max_val.to_owned(),
            info: info.to_owned(),
            flags: flags(text(&fields, "flags")?)?,
        });
    }
    if rows.is_empty() {
        return Err(Error::InvalidData);
    }
    Ok(rows)
}

fn validate_value(data_type: &str, value: &[u8]) -> Result<()> {
    if data_type == "varchar" {
        return Ok(());
    }
    let invalid_value = if data_type == "numeric" {
        INVALID_NUMERIC_STARTUP_VALUE
    } else {
        INVALID_STARTUP_VALUE
    };
    let value = std::str::from_utf8(value)
        .map_err(|_| invalid_value)?
        .trim_ascii();
    let valid = match data_type {
        "tinyint" => value.parse::<i8>().is_ok(),
        "bool" | "enum" | "int" => value.parse::<i64>().is_ok(),
        "uint" => value.parse::<u64>().is_ok(),
        "numeric" => {
            Decimal::from_sql_text(value.as_bytes()).is_ok()
                || (value.contains(['e', 'E']) && value.parse::<f64>().is_ok_and(f64::is_finite))
        }
        _ => return Err(Error::InvalidData),
    };
    if valid { Ok(()) } else { Err(invalid_value) }
}

fn field<'a>(fields: &'a [(String, Document)], name: &str) -> Option<&'a Document> {
    fields
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

fn text<'a>(fields: &'a [(String, Document)], name: &str) -> Result<&'a str> {
    match field(fields, name) {
        None => Ok(""),
        Some(Document::String(value)) if value == " " => Ok(""),
        Some(Document::String(value)) => Ok(value),
        _ => Err(Error::InvalidData),
    }
}

// Persistent catalog codes shared with storage, independent of Rust enums.
fn type_code(name: &str) -> Result<i64> {
    Ok(match name {
        "tinyint" => 1,
        "bool" | "enum" | "int" => 5,
        "uint" => 10,
        "numeric" => 15,
        "varchar" => 22,
        _ => return Err(Error::InvalidData),
    })
}

// Stable bit positions in the physical variable catalog.
fn flags(names: &str) -> Result<i64> {
    names.split('|').try_fold(0, |bits, name| {
        let flag = match name.trim().to_ascii_uppercase().as_str() {
            "" | "NONE" => 0,
            "GLOBAL" => 1,
            "SESSION" => 1 << 1,
            "READ" | "READONLY" => 1 << 2,
            "SESSION_READONLY" => 1 << 3,
            "INVISIBLE" => 1 << 4,
            "NULL" | "NULLABLE" => 1 << 5,
            "INFLUENCE_PLAN" => 1 << 6,
            "NEED_SERIALIZE" => 1 << 7,
            "QUERY_SENSITIVE" => 1 << 8,
            "WITH_CREATE" => 1 << 10,
            "MYSQL_ONLY" => 1 << 12,
            "INFLUENCE_PL" => 1 << 13,
            _ => return Err(Error::InvalidData),
        };
        Ok(bits | flag)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::ffi::StartupVariableValue;

    fn variable(inputs: &mut RuntimeVariableInputs, name: &str, value: &[u8]) {
        inputs.overrides.push(StartupVariableValue {
            name: name.into(),
            value: value.into(),
        });
    }

    fn value(rows: &[BootstrapVariableRow], name: &str) -> Vec<u8> {
        rows.iter().find(|row| row.name == name).unwrap().value.clone()
    }

    #[test]
    fn startup_views_share_declarations_and_keep_their_case_and_read_only_rules() {
        let mut inputs = RuntimeVariableInputs {
            collation: 45,
            min_cpu: 2,
            workers_per_cpu: 3,
            defaults: Vec::new(),
            overrides: Vec::new(),
        };
        variable(&mut inputs, "default_password_lifetime", b"13");
        variable(&mut inputs, "long_query_time", b"1e-1");
        variable(&mut inputs, "read_only", b"1");
        variable(&mut inputs, "not_a_declared_variable", b"1");
        let provisional = provisional_rows(&inputs).unwrap();
        let catalog = initial_rows(&inputs).unwrap();

        assert_eq!(provisional.len(), 718);
        assert!(provisional.iter().map(|row| &row.name).eq(catalog.iter().map(|row| &row.name)));
        assert_eq!(value(&provisional, "lower_case_table_names"), b"2");
        assert_eq!(value(&catalog, "lower_case_table_names"), b"1");
        assert_eq!(value(&provisional, "read_only"), b"1");
        assert_eq!(value(&catalog, "read_only"), b"0");
        assert_eq!(value(&catalog, "parallel_servers_target"), b"6");
        assert_eq!(value(&catalog, "default_password_lifetime"), b"13");
        assert_eq!(value(&catalog, "long_query_time"), b"1e-1");

        variable(&mut inputs, "default_password_lifetime", b"invalid");
        assert!(matches!(provisional_rows(&inputs), Err(INVALID_STARTUP_VALUE)));
        assert!(matches!(initial_rows(&inputs), Err(INVALID_STARTUP_VALUE)));

        variable(&mut inputs, "default_password_lifetime", b"13");
        variable(&mut inputs, "long_query_time", b"invalid");
        assert!(matches!(provisional_rows(&inputs), Err(INVALID_NUMERIC_STARTUP_VALUE)));
        assert!(matches!(initial_rows(&inputs), Err(INVALID_NUMERIC_STARTUP_VALUE)));
    }
}
