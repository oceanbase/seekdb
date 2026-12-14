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
use crate::compiler::{CreateTable, DdlStatement, Statement};

fn definition(table: &native_catalog::relation::Table) -> Result<crate::compiler::ParsedStatement<'_>, QueryError> {
    crate::compiler::parse_statement(
        &table.definition,
        crate::compiler::StackBounds {
            low: 0,
            high: usize::MAX,
        },
        crate::compiler::CompileSettings::postgres(),
    )
    .map_err(|_| QueryError::InvalidRow)
}

fn create<'a>(parsed: &'a crate::compiler::ParsedStatement<'_>) -> Result<CreateTable<'a>, QueryError> {
    match parsed.classify::<QueryError>().map_err(QueryError::plan)? {
        Statement::Ddl {
            command: DdlStatement::CreateTable(create),
            ..
        } => Ok(create),
        _ => Err(QueryError::InvalidRow),
    }
}

pub(crate) fn dependencies(
    table: &native_catalog::relation::Table,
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
    pub(super) slot: usize,
    pub(super) fields: Vec<catalog_metadata::Column>,
    nested: Vec<Record>,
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
        self.resolve_record(slot, target, 0)
    }

    fn resolve_record(&self, slot: usize, target: &[u8], depth: usize) -> Result<Record, QueryError> {
        use native_catalog::relation::DefinitionKind;
        if depth >= 16 {
            return Err(QueryError::Unsupported);
        }
        let name = table_name(
            self.database,
            TableReference {
                database: None,
                name: target,
            },
        )?;
        let source = if let Some(table) = self
            .instance
            .find_table(&self.snapshot, name)
            .map_err(QueryError::catalog)?
        {
            table.definition
        } else if let Some(source) = self
            .instance
            .find_definition(DefinitionKind::Composite, &self.snapshot, name)
            .map_err(QueryError::catalog)?
        {
            source
        } else if let Some(source) = self
            .instance
            .find_definition(DefinitionKind::View, &self.snapshot, name)
            .map_err(QueryError::catalog)?
        {
            let fields = crate::session::view::scalar_fields(self, &source)?;
            return Ok(Record {
                slot,
                fields,
                nested: Vec::new(),
            });
        } else {
            return Err(QueryError::semantic(
                "42704",
                format!("type {:?} does not exist", name.table),
            ));
        };
        let parsed = crate::compiler::parse_statement(
            &source,
            crate::compiler::StackBounds {
                low: 0,
                high: usize::MAX,
            },
            crate::compiler::CompileSettings::postgres(),
        )
        .map_err(|_| QueryError::InvalidRow)?;
        let referenced = match parsed.classify::<QueryError>().map_err(QueryError::plan)? {
            Statement::Ddl {
                command: DdlStatement::CreateComposite(def) | DdlStatement::CreateTable(def),
                ..
            } => def,
            _ => return Err(QueryError::InvalidRow),
        };
        let nested = referenced
            .row_types()
            .map(|(slot, _, target)| self.resolve_record(slot, target, depth + 1))
            .collect::<Result<Vec<_>, _>>()?;
        let columns = referenced
            .bind_elements_for_storage::<QueryError>(true)
            .map_err(QueryError::plan)?
            .columns;
        let fields = Table::layout_for(columns)?.columns;
        Ok(Record { slot, fields, nested })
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

fn unquote(raw: &[u8]) -> Result<Vec<u8>, QueryError> {
    let mut text = Vec::new();
    let mut chars = raw.iter().copied().peekable();
    while let Some(c) = chars.next() {
        match c {
            b'\\' => text.push(chars.next().ok_or(QueryError::InvalidRow)?),
            b'"' if chars.next_if_eq(&b'"').is_some() => text.push(b'"'),
            b'"' => {}
            byte => text.push(byte),
        }
    }
    Ok(text)
}

impl Record {
    // Only stored records can predate an appended attribute. Keep input validation strict.
    fn widen(&self, input: &[u8]) -> Result<Option<Vec<u8>>, QueryError> {
        let parts = split_fields(input, self.fields.len())?;
        let mut changed = parts.len() < self.fields.len();
        if !changed && self.nested.is_empty() {
            return Ok(None);
        }
        let mut output = vec![b'('];
        for i in 0..self.fields.len() {
            if i > 0 {
                output.push(b',');
            }
            let Some(raw) = parts.get(i) else { continue };
            if !raw.is_empty() {
                if let Some(child) = self.nested.iter().find(|child| child.slot == i) {
                    if let Some(bytes) = child.widen(&unquote(raw)?)? {
                        sql_types::append_record_field(&mut output, &bytes);
                        changed = true;
                        continue;
                    }
                }
            }
            output.extend_from_slice(raw);
        }
        output.push(b')');
        Ok(changed.then_some(output))
    }

    pub(super) fn deform(&self, values: &mut [Value]) -> Result<(), QueryError> {
        if let Some(Value::Text(bytes, _)) = values.get_mut(self.slot) {
            if let Some(updated) = self.widen(bytes)? {
                *bytes = updated.into();
            }
        }
        Ok(())
    }

    pub(crate) fn literal(&self, input: &[u8], stored: bool) -> Result<Value, QueryError> {
        let mut value = Value::Text(input.into(), sql_types::DomainType::Record.text_type());
        // Catalog expressions were checked against the descriptor at CREATE VIEW.
        if stored {
            self.deform(std::slice::from_mut(&mut value))?;
        }
        self.validate(std::slice::from_ref(&value))?;
        Ok(value)
    }

    pub(super) fn validate(&self, row: &[Value]) -> Result<(), QueryError> {
        if let Some(Value::Text(bytes, _)) = row.get(self.slot) {
            self.visit_fields(bytes, &mut |_| {})?;
        }
        Ok(())
    }

    pub(super) fn expand(&self, values: &mut Vec<Value>) -> Result<(), QueryError> {
        match values.get(self.slot).cloned() {
            Some(Value::Null) => values.resize(values.len() + self.fields.len(), Value::Null),
            Some(Value::Text(bytes, _)) => self.visit_fields(&bytes, &mut |value| values.push(value))?,
            _ => return Err(QueryError::InvalidRow),
        }
        Ok(())
    }

    pub(super) fn visit_fields(&self, bytes: &[u8], emit: &mut dyn FnMut(Value)) -> Result<(), QueryError> {
        for (index, (raw, field)) in fields(bytes, self.fields.len())?
            .into_iter()
            .zip(&self.fields)
            .enumerate()
        {
            if raw.is_empty() {
                emit(Value::Null);
                continue;
            }
            let ty = field
                .ty
                .sql_type(sql_types::CollationCoercibility::Implicit)
                .ok_or(QueryError::Unsupported)?;
            let text = unquote(raw)?;
            if let Some(child) = self.nested.iter().find(|child| child.slot == index) {
                child.visit_fields(&text, &mut |_| {})?;
            }
            let s = std::str::from_utf8(&text)
                .map_err(|_| QueryError::InvalidRow)?
                .trim();
            let invalid =
                || QueryError::semantic("22P02", format!("invalid input syntax for record field: {s:?}"));
            emit(match ty {
                SqlType::Integer(IntegerType::Signed(width)) => {
                    let n = s.parse::<i64>().map_err(|_| invalid())?;
                    let shift = 64 - width as u32;
                    if n << shift >> shift != n {
                        return Err(QueryError::semantic("22003", "integer out of range"));
                    }
                    Value::Signed(n)
                }
                SqlType::Floating(t) if t.width == sql_types::FloatingWidth::Single => {
                    Value::Float32(s.parse().map_err(|_| invalid())?)
                }
                SqlType::Floating(_) => Value::Float64(s.parse().map_err(|_| invalid())?),
                SqlType::Domain(kind @ sql_types::DomainType::Record) => {
                    Value::Text(text.into(), kind.text_type())
                }
                SqlType::Text(ty) => Value::Text(text.into(), ty.text),
                SqlType::Varchar(ty) | SqlType::Char(ty) => Value::Text(text.into(), ty.text),
                _ => return Err(QueryError::Unsupported),
            });
        }
        Ok(())
    }
}

impl Table {
    // The planner sees extra typed slots. The physical row stores only the
    // parent value, so combine all its field assignments before checking it.
    pub(super) fn merge_record_updates(
        &self,
        before: &[Value],
        after: &[Value],
    ) -> Result<Vec<Value>, QueryError> {
        let mut offset = self.defaults.len();
        let mut row = after[..offset].to_vec();
        for record in &self.records {
            let end = offset + record.fields.len();
            if before[offset..end] != after[offset..end] {
                if before[record.slot] != after[record.slot] {
                    return Err(QueryError::semantic(
                        "42601",
                        "multiple assignments to the same column",
                    ));
                }
                let mut bytes = vec![b'('];
                for (i, value) in after[offset..end].iter().enumerate() {
                    if i != 0 {
                        bytes.push(b',');
                    }
                    match value {
                        Value::Null => {}
                        Value::Signed(n) => bytes.extend(n.to_string().bytes()),
                        Value::Float32(n) => bytes.extend(n.to_string().bytes()),
                        Value::Float64(n) => bytes.extend(n.to_string().bytes()),
                        Value::Text(text, _) => sql_types::append_record_field(&mut bytes, text),
                        _ => return Err(QueryError::Unsupported),
                    }
                }
                bytes.push(b')');
                row[record.slot] = Value::Text(bytes.into(), sql_types::DomainType::Record.text_type());
            }
            offset = end;
        }
        Ok(row)
    }

    // Expand fields for scans while preserving the physical column order.
    pub(super) fn expose_record_fields(&mut self) -> Result<(), QueryError> {
        if self.records.is_empty() {
            return Ok(());
        }
        let mut id = self.columns.iter().map(|c| c.id).max().unwrap_or(0);
        let mut descriptors = (0..self.layout.len())
            .map(|i| self.layout.column(i).copied().ok_or(QueryError::InvalidRow))
            .collect::<Result<Vec<_>, _>>()?;
        for record in &self.records {
            let parent = self.columns[record.slot].id;
            for mut field in record.fields.iter().cloned() {
                id = id.checked_add(1).ok_or(QueryError::InvalidRow)?;
                field.id = id;
                field.ty.nullable = true;
                field.not_null_for_read = false;
                field.visibility = catalog_metadata::ColumnVisibility::RecordField(parent);
                descriptors.push(row_data::ColumnDesc {
                    ty: field
                        .ty
                        .sql_type(sql_types::CollationCoercibility::Implicit)
                        .ok_or(QueryError::Unsupported)?,
                    nullable: true,
                });
                self.columns.push(field);
            }
        }
        self.layout = row_data::RowLayout::new(descriptors);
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
