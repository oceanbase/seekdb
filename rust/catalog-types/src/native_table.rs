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

use sql_types::{IntegerWidth, LobKind};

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
        ColumnKind::Signed(IntegerWidth::Bits64),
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

/// Positive codes describe storage layouts. A catalog scalar uses its
/// negated built-in OID so a dropped attribute remains decodable after
/// pg_attribute.atttypid is cleared.
pub fn encode_kind(kind: ColumnKind) -> Result<i64, InvalidDefinition> {
    let code = match kind {
        ColumnKind::Signed(width) => width as u8,
        ColumnKind::CatalogScalar(ty) => {
            ColumnKind::catalog_scalar(ty).ok_or(InvalidDefinition)?;
            return Ok(-i64::from(ty.oid()));
        }
        ColumnKind::Float32 => 5,
        ColumnKind::Float64 => 6,
        ColumnKind::Composite => 10,
        ColumnKind::Date => 7,
        ColumnKind::PgTimestamp => 9,
        ColumnKind::Boolean => 4,
        ColumnKind::Varbinary => 1,
        ColumnKind::Utf8mb4 => 2,
        ColumnKind::Utf8mb4Char => 3,
        ColumnKind::Text(tier) => 40 + lob_code(tier),
        ColumnKind::Blob(tier) => 44 + lob_code(tier),
        ColumnKind::Timestamp | ColumnKind::MysqlDateTime | ColumnKind::Other => return Err(InvalidDefinition),
    };
    Ok(code.into())
}

pub fn decode_kind(code: i64) -> Result<ColumnKind, InvalidDefinition> {
    if code < 0 {
        use sql_types::postgres::{Builtin, Oid};
        let oid = Oid::try_from(code.checked_neg().ok_or(InvalidDefinition)?)
            .map_err(|_| InvalidDefinition)?;
        let ty = Builtin::from_oid(oid).ok_or(InvalidDefinition)?;
        return ColumnKind::catalog_scalar(ty).map(|(kind, _)| kind).ok_or(InvalidDefinition);
    }
    let code = u8::try_from(code).map_err(|_| InvalidDefinition)?;
    Ok(match code {
        5 => ColumnKind::Float32,
        6 => ColumnKind::Float64,
        7 => ColumnKind::Date,
        10 => ColumnKind::Composite,
        9 => ColumnKind::PgTimestamp,
        4 => ColumnKind::Boolean,
        1 => ColumnKind::Varbinary,
        2 => ColumnKind::Utf8mb4,
        3 => ColumnKind::Utf8mb4Char,
        40..=43 => ColumnKind::Text(lob_kind(code - 40)?),
        44..=47 => ColumnKind::Blob(lob_kind(code - 44)?),
        _ => ColumnKind::Signed(IntegerWidth::from_bits(code).ok_or(InvalidDefinition)?),
    })
}

fn lob_code(kind: LobKind) -> u8 {
    match kind {
        LobKind::Tiny => 0,
        LobKind::Regular => 1,
        LobKind::Medium => 2,
        LobKind::Long => 3,
    }
}

fn lob_kind(code: u8) -> Result<LobKind, InvalidDefinition> {
    match code {
        0 => Ok(LobKind::Tiny),
        1 => Ok(LobKind::Regular),
        2 => Ok(LobKind::Medium),
        3 => Ok(LobKind::Long),
        _ => Err(InvalidDefinition),
    }
}
