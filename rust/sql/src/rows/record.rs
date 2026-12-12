// Copyright (c) 2025 OceanBase.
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

use super::{table_name, Access, IntegerType, QueryError, SqlType, Table, TableReference, Value};
use sql_engine::{CreateTable, DdlStatement, Statement};

fn definition(table: &engine_runtime::Table) -> Result<sql_engine::ParsedStatement<'_>, QueryError> {
    sql_engine::parse_statement(
        &table.definition,
        sql_engine::StackBounds {
            low: 0,
            high: usize::MAX,
        },
        sql_engine::CompileSettings::postgres(),
    )
    .map_err(|_| QueryError::InvalidRow)
}

fn create<'a>(parsed: &'a sql_engine::ParsedStatement<'_>) -> Result<CreateTable<'a>, QueryError> {
    match parsed.classify::<QueryError>().map_err(QueryError::plan)? {
        Statement::Ddl {
            command: DdlStatement::CreateTable(create),
            ..
        } => Ok(create),
        _ => Err(QueryError::InvalidRow),
    }
}

pub(crate) fn dependencies(
    table: &engine_runtime::Table,
    relation: &str,
) -> Result<Vec<(usize, String)>, QueryError> {
    // Skip unrelated definitions without parsing wide tables on every DROP.
    if !relation.is_empty()
        && !relation.contains('"')
        && !table
            .definition
            .windows(relation.len())
            .any(|s| s.eq_ignore_ascii_case(relation.as_bytes()))
    {
        return Ok(Vec::new());
    }
    let parsed = definition(table)?;
    let create = create(&parsed)?;
    Ok(create
        .row_types()
        .filter(|(_, _, target)| *target == relation.as_bytes())
        .map(|(slot, column, _)| (slot, String::from_utf8_lossy(column).into_owned()))
        .collect())
}

#[derive(Clone)]
pub(crate) struct Record {
    slot: usize,
    fields: Vec<SqlType>,
}

impl Access<'_> {
    pub(crate) fn records(&self, create_table: &CreateTable<'_>) -> Result<Vec<Record>, QueryError> {
        let mut records = Vec::new();
        for (slot, column, target) in create_table.row_types() {
            if target == b"unknown" {
                let name = String::from_utf8_lossy(column);
                return Err(QueryError::semantic(
                    "42804",
                    format!("column {name:?} has pseudo-type unknown"),
                ));
            }
            records.push(self.record(slot, target)?);
        }
        Ok(records)
    }

    pub(crate) fn record(&self, slot: usize, target: &[u8]) -> Result<Record, QueryError> {
        let name = table_name(
            self.database,
            TableReference {
                database: None,
                name: target,
            },
        )?;
        let table = self
            .instance
            .find_table(&self.snapshot, name)
            .map_err(QueryError::storage)?
            .ok_or_else(|| QueryError::semantic("42704", format!("type {:?} does not exist", name.table)))?;
        let parsed = definition(&table)?;
        let referenced = create(&parsed)?;
        if referenced.row_types().next().is_some() {
            return Err(QueryError::Unsupported);
        }
        let columns = referenced
            .bind_elements_for_storage::<QueryError>(true)
            .map_err(QueryError::plan)?
            .columns;
        let layout = Table::layout_for(columns)?.layout;
        let fields = (0..layout.len())
            .map(|i| layout.column(i).map(|c| c.ty).ok_or(QueryError::InvalidRow))
            .collect::<Result<_, _>>()?;
        Ok(Record { slot, fields })
    }
}

// Preserve quoting when a field is removed. Commas inside quoted or escaped text are data.
fn split_fields(input: &[u8], arity: usize) -> Result<Vec<&[u8]>, QueryError> {
    let malformed = || QueryError::semantic("22P02", "malformed record literal");
    let body = input
        .strip_prefix(b"(")
        .and_then(|s| s.strip_suffix(b")"))
        .ok_or_else(malformed)?;
    let mut result = Vec::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut start = 0;
    for (i, &ch) in body.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            b'\\' => escaped = true,
            b'"' => quoted = !quoted,
            b',' if !quoted => {
                result.push(&body[start..i]);
                start = i + 1;
            }
            b'(' | b')' if !quoted => return Err(malformed()),
            _ => {}
        }
    }
    if escaped || quoted {
        return Err(malformed());
    }
    if !body.is_empty() || arity > 0 {
        result.push(&body[start..]);
    }
    Ok(result)
}

fn fields(input: &[u8], arity: usize) -> Result<Vec<&[u8]>, QueryError> {
    let result = split_fields(input, arity)?;
    if result.len() != arity {
        return Err(QueryError::semantic("22P02", "malformed record literal"));
    }
    Ok(result)
}

impl Record {
    pub(crate) fn literal(&self, input: &[u8], stored: bool) -> Result<Value, QueryError> {
        let mut value = Value::Text(input.into(), sql_types::DomainType::Record.text_type());
        // Catalog expressions were checked against the descriptor at CREATE VIEW.
        if stored {
            let arity = split_fields(input, self.fields.len())?.len();
            for current in arity..self.fields.len() {
                change_field(&mut value, current, None)?;
            }
        }
        self.validate(std::slice::from_ref(&value))?;
        Ok(value)
    }

    pub(super) fn validate(&self, row: &[Value]) -> Result<(), QueryError> {
        let Some(Value::Text(bytes, _)) = row.get(self.slot) else {
            return Ok(());
        };
        for (raw, ty) in fields(bytes, self.fields.len())?.into_iter().zip(&self.fields) {
            if raw.is_empty() {
                continue;
            }
            let s = std::str::from_utf8(raw)
                .map_err(|_| QueryError::InvalidRow)?
                .trim_matches('"')
                .trim();
            let valid = match ty {
                SqlType::Integer(IntegerType::Signed(width)) => {
                    let n = s.parse::<i64>().map_err(|_| {
                        QueryError::semantic("22P02", format!("invalid input syntax for type integer: {s:?}"))
                    })?;
                    let shift = 64 - *width as u32;
                    if n << shift >> shift != n {
                        return Err(QueryError::semantic("22003", "integer out of range"));
                    }
                    true
                }
                SqlType::Floating(_) => s.parse::<f64>().is_ok(),
                SqlType::Text(_) | SqlType::Varchar(_) | SqlType::Char(_) => true,
                _ => return Err(QueryError::Unsupported),
            };
            if !valid {
                return Err(QueryError::semantic(
                    "22P02",
                    "invalid input syntax for record field",
                ));
            }
        }
        Ok(())
    }
}

pub(crate) fn change_field(value: &mut Value, arity: usize, drop: Option<usize>) -> Result<(), QueryError> {
    let Value::Text(bytes, _) = value else {
        return Ok(());
    };
    let mut parts = fields(bytes, arity)?;
    if let Some(slot) = drop {
        parts.remove(slot);
    } else {
        parts.push(b"");
    }
    let mut output = vec![b'('];
    output.extend(parts.join(&b','));
    output.push(b')');
    *bytes = output.into();
    Ok(())
}
