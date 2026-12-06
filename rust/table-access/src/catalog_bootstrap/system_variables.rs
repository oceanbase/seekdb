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

use crate::bridge::ffi::{BootstrapVariableRow, RuntimeVariableInputs};
use crate::{Error, Result};

const DECLARATIONS: &[u8] =
    include_bytes!("../../../../src/share/system_variable/ob_system_variable_init.json");

pub(super) fn initial_rows(inputs: &RuntimeVariableInputs) -> Result<Vec<BootstrapVariableRow>> {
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
        let prepared_value = startup_values.get(name.as_bytes());
        let value = match name.as_str() {
            "read_only" => b"0".to_vec(),
            "parallel_servers_target" => parallel_target.as_bytes().to_vec(),
            "collation_database"
            | "collation_server"
            | "character_set_database"
            | "character_set_server" => collation.as_bytes().to_vec(),
            "lower_case_table_names" => b"1".to_vec(),
            "ob_tcp_invited_nodes" => b"%".to_vec(),
            _ => match prepared_value {
                Some(value) => value.to_vec(),
                None => text(&fields, "default_value")?.as_bytes().to_vec(),
            },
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
            data_type: type_code(text(&fields, "data_type")?)?,
            value,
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
