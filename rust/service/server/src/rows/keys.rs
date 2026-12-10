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

use catalog_metadata::column_history::{ColumnDefinition, ColumnKind};
use row_data::{RowLayout, Value};
use sql_types::{SqlCollation, SqlType, collation::equality_key};

use crate::session::QueryError;

#[derive(Clone)]
pub(super) enum PrimaryKey {
    Integer(usize),
    Heap(usize),
    Mapped { columns: Vec<usize>, document: usize },
}

impl PrimaryKey {
    pub(super) fn bind(columns: &[ColumnDefinition]) -> Result<Self, QueryError> {
        let mut parts = columns.iter().enumerate()
            .filter_map(|(slot, column)| (column.key_position != 0).then_some((column.key_position, slot)))
            .collect::<Vec<_>>();
        parts.sort_unstable();
        let key_slots = parts.into_iter().enumerate().map(|(index, (position, slot))| {
            if position != index as i64 + 1 {
                return Err(QueryError::InvalidRow);
            }
            Ok(slot)
        }).collect::<Result<Vec<_>, _>>()?;
        let document = columns.iter().position(|column| !column.visible && column.key_position == 0);
        if let [slot] = key_slots.as_slice() {
            match (columns[*slot].visible, columns[*slot].data_type) {
                (true, ColumnKind::Signed(_)) if document.is_none() => return Ok(Self::Integer(*slot)),
                (false, ColumnKind::Varbinary) => return Ok(Self::Heap(*slot)),
                _ => {}
            }
        }
        let document = document.ok_or(QueryError::InvalidRow)?;
        if key_slots.is_empty() {
            return Err(QueryError::InvalidRow);
        }
        Ok(Self::Mapped { columns: key_slots, document })
    }

    pub(super) fn columns(&self) -> &[usize] {
        match self {
            Self::Integer(slot) | Self::Heap(slot) => std::slice::from_ref(slot),
            Self::Mapped { columns, .. } => columns,
        }
    }

    pub(super) fn integer_slot(&self) -> Option<usize> {
        match self {
            Self::Integer(slot) => Some(*slot),
            _ => None,
        }
    }

    pub(super) fn document_slot(&self) -> Option<usize> {
        match self {
            Self::Mapped { document, .. } => Some(*document),
            _ => None,
        }
    }

    pub(super) fn generated_slot(&self) -> Option<usize> {
        match self {
            Self::Integer(_) => None,
            Self::Heap(slot) | Self::Mapped { document: slot, .. } => Some(*slot),
        }
    }

    pub(super) fn encode(&self, row: &[Value], layout: &RowLayout) -> Result<RowKey, QueryError> {
        match self {
            Self::Integer(slot) => match row.get(*slot) {
                Some(Value::Signed(value)) => Ok(RowKey::Signed(key(*value))),
                _ => Err(QueryError::InvalidRow),
            },
            Self::Heap(slot) => match row.get(*slot) {
                Some(Value::Binary(value)) => Ok(RowKey::Identifier(
                    value.as_ref().try_into().map_err(|_| QueryError::InvalidRow)?,
                )),
                _ => Err(QueryError::InvalidRow),
            },
            Self::Mapped { columns, .. } => {
                let mut encoded = Vec::new();
                for &slot in columns {
                    match row.get(slot) {
                        Some(Value::Signed(value)) => {
                            encoded.try_reserve(8).map_err(|_| QueryError::RowTooLarge)?;
                            encoded.extend_from_slice(&key(*value));
                        }
                        Some(Value::Binary(bytes)) => append_component(&mut encoded, bytes)?,
                        Some(Value::Text(bytes, _)) => {
                            let column = layout.column(slot).ok_or(QueryError::InvalidRow)?;
                            let (SqlType::Char(text) | SqlType::Varchar(text)) = column.ty else {
                                return Err(QueryError::InvalidRow);
                            };
                            let SqlCollation::Supported(collation) = text.text.collation else {
                                return Err(QueryError::Unsupported);
                            };
                            let canonical = equality_key(collation, bytes).map_err(|_| QueryError::RowTooLarge)?;
                            append_component(&mut encoded, &canonical)?;
                        }
                        _ => return Err(QueryError::InvalidRow),
                    }
                }
                Ok(RowKey::Bytes(encoded))
            }
        }
    }
}

/// Byte components are terminated independently so repeated key parts cannot alias.
fn append_component(output: &mut Vec<u8>, bytes: &[u8]) -> Result<(), QueryError> {
    let capacity = bytes.len().checked_mul(2).and_then(|n| n.checked_add(2))
        .ok_or(QueryError::RowTooLarge)?;
    output.try_reserve(capacity).map_err(|_| QueryError::RowTooLarge)?;
    for &byte in bytes {
        output.push(byte);
        if byte == 0 {
            output.push(u8::MAX);
        }
    }
    output.extend_from_slice(&[0, 0]);
    Ok(())
}

pub(super) fn key(value: i64) -> [u8; 8] {
    ((value as u64) ^ (1 << 63)).to_be_bytes()
}

pub(super) enum RowKey {
    Signed([u8; 8]),
    Identifier([u8; 16]),
    Bytes(Vec<u8>),
}

impl AsRef<[u8]> for RowKey {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Signed(bytes) => bytes,
            Self::Identifier(bytes) => bytes,
            Self::Bytes(bytes) => bytes,
        }
    }
}
