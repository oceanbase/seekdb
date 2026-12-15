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

use types::ValueKind;

use crate::column_history::{ColumnDefinition, ColumnKind};

#[derive(Clone, Copy)]
pub struct ColumnLifetime {
    pub added: u32,
    pub dropped: Option<u32>,
}

impl ColumnLifetime {
    pub fn contains(self, generation: u32) -> bool {
        self.added <= generation && self.dropped.is_none_or(|dropped| generation < dropped)
    }
}

/// Retains the encoding and missing-value default from the column's addition.
/// Dropping a column closes its lifetime and leaves the definition intact.
#[derive(Clone)]
pub struct VersionedColumn {
    pub definition: ColumnDefinition,
    pub lifetime: ColumnLifetime,
}

#[derive(Clone)]
pub struct VersionedColumns {
    pub generation: u32,
    pub columns: Vec<VersionedColumn>,
}

/// Reserved physical locator for a table with no declared primary key.
/// It never receives a SQL attribute number.
pub fn row_id() -> ColumnDefinition {
    let mut id = ColumnDefinition::for_create(
        1,
        b"__rowid".to_vec(),
        ColumnKind::Signed(ValueKind::I64),
        8,
        1,
        false,
    );
    id.visible = false;
    id
}

impl VersionedColumns {
    /// SQL attribute number and column of the live declared primary key.
    /// A physical row locator never has an attribute number.
    pub fn primary_key(&self) -> Option<(usize, &VersionedColumn)> {
        self.columns.iter().filter(|c| c.definition.visible).enumerate()
            .find(|(_, c)| c.lifetime.contains(self.generation) && c.definition.key_position == 1)
            .map(|(slot, column)| (slot + 1, column))
    }

    /// Replace the declared key with a physical locator without changing
    /// the attribute numbers or nullability of surviving SQL columns.
    pub fn use_row_id(&mut self) -> Result<(), InvalidDefinition> {
        let key = self.columns.iter_mut()
            .find(|c| c.definition.visible && c.definition.key_position == 1)
            .ok_or(InvalidDefinition)?;
        key.definition.key_position = 0;
        self.columns.insert(0, VersionedColumn {
            definition: row_id(),
            lifetime: ColumnLifetime { added: 0, dropped: None },
        });
        Ok(())
    }

    pub fn initial(columns: Vec<ColumnDefinition>) -> Self {
        Self {
            generation: 0,
            columns: columns
                .into_iter()
                .map(|definition| VersionedColumn {
                    definition,
                    lifetime: ColumnLifetime {
                        added: 0,
                        dropped: None,
                    },
                })
                .collect(),
        }
    }
}

#[derive(Debug)]
pub struct InvalidDefinition;

pub fn encode_kind(kind: ColumnKind) -> Result<u8, InvalidDefinition> {
    Ok(match kind {
        ColumnKind::Signed(width) => width
            .integer_bits()
            .filter(|_| width.is_signed_integer())
            .ok_or(InvalidDefinition)?,
        ColumnKind::Boolean => 4,
        ColumnKind::Float4 => 5,
        ColumnKind::Varbinary => 1,
        ColumnKind::Varchar(_) => 2,
        ColumnKind::Char(_) => 3,
        ColumnKind::Text(tier, _) => lob_code(tier)
            .filter(|_| tier.is_text_lob())
            .ok_or(InvalidDefinition)?,
        ColumnKind::Blob(tier) => lob_code(tier)
            .filter(|_| tier.is_blob())
            .ok_or(InvalidDefinition)?,
        _ => return Err(InvalidDefinition),
    })
}

pub fn decode_kind(code: u8) -> Result<ColumnKind, InvalidDefinition> {
    Ok(match code {
        4 => ColumnKind::Boolean,
        5 => ColumnKind::Float4,
        1 => ColumnKind::Varbinary,
        2 => ColumnKind::Varchar(charset::TextCollation::C),
        3 => ColumnKind::Char(charset::TextCollation::C),
        40..=43 => ColumnKind::Text(lob_kind(code)?, charset::TextCollation::C),
        44..=47 => ColumnKind::Blob(lob_kind(code)?),
        _ => ColumnKind::Signed(
            types::ValueKind::from_integer_bits(code, false).ok_or(InvalidDefinition)?,
        ),
    })
}

fn lob_code(id: ValueKind) -> Option<u8> {
    Some(match id {
        ValueKind::TinyText => 40,
        ValueKind::Text => 41,
        ValueKind::MediumText => 42,
        ValueKind::LongText => 43,
        ValueKind::TinyBlob => 44,
        ValueKind::Blob => 45,
        ValueKind::MediumBlob => 46,
        ValueKind::LongBlob => 47,
        _ => return None,
    })
}

fn lob_kind(code: u8) -> Result<ValueKind, InvalidDefinition> {
    match code {
        40 => Ok(ValueKind::TinyText),
        41 => Ok(ValueKind::Text),
        42 => Ok(ValueKind::MediumText),
        43 => Ok(ValueKind::LongText),
        44 => Ok(ValueKind::TinyBlob),
        45 => Ok(ValueKind::Blob),
        46 => Ok(ValueKind::MediumBlob),
        47 => Ok(ValueKind::LongBlob),
        _ => Err(InvalidDefinition),
    }
}
