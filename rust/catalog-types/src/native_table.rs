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

use types::{IntegerWidth, LobSize, LogicalType};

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
        ColumnKind::Signed(IntegerWidth::I64),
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
        ColumnKind::Signed(width) if LogicalType::integer(width).is_some() => width.bits(),
        ColumnKind::Boolean => 4,
        ColumnKind::Float4 => 5,
        ColumnKind::Varbinary => 1,
        ColumnKind::Varchar(_) => 2,
        ColumnKind::Char(_) => 3,
        ColumnKind::Text(size, _) => 40 + lob_code(size),
        ColumnKind::Blob(size) => 44 + lob_code(size),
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
        40..=43 => ColumnKind::Text(lob_size(code)?, charset::TextCollation::C),
        44..=47 => ColumnKind::Blob(lob_size(code)?),
        _ => ColumnKind::Signed(
            IntegerWidth::from_integer_bits(code, false)
                .filter(|&width| LogicalType::integer(width).is_some())
                .ok_or(InvalidDefinition)?,
        ),
    })
}

fn lob_code(size: LobSize) -> u8 {
    match size {
        LobSize::Tiny => 0,
        LobSize::Normal => 1,
        LobSize::Medium => 2,
        LobSize::Long => 3,
    }
}

fn lob_size(code: u8) -> Result<LobSize, InvalidDefinition> {
    match code {
        40 | 44 => Ok(LobSize::Tiny),
        41 | 45 => Ok(LobSize::Normal),
        42 | 46 => Ok(LobSize::Medium),
        43 | 47 => Ok(LobSize::Long),
        _ => Err(InvalidDefinition),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_columns_require_an_exact_catalog_type() {
        use types::Oid;
        for (width, oid) in [
            (IntegerWidth::I16, Oid::INT2),
            (IntegerWidth::I32, Oid::INT4),
            (IntegerWidth::I64, Oid::INT8),
        ] {
            let kind = ColumnKind::Signed(width);
            let restored = decode_kind(encode_kind(kind).unwrap()).unwrap();
            assert_eq!(restored.declared_type(0).unwrap().oid(), oid);
        }
        for width in [IntegerWidth::I8, IntegerWidth::I24] {
            let kind = ColumnKind::Signed(width);
            assert!(kind.declared_type(0).is_none());
            assert!(!kind.supports_native_index_key());
            assert!(encode_kind(kind).is_err());
            assert!(decode_kind(width.bits()).is_err());
        }
        let boolean = decode_kind(encode_kind(ColumnKind::Boolean).unwrap()).unwrap();
        assert_eq!(boolean.declared_type(0), Some(LogicalType::BOOL));
    }

    #[test]
    fn native_column_codes_preserve_size_and_binary_semantics() {
        for (size, text_code, blob_code) in [
            (LobSize::Tiny, 40, 44),
            (LobSize::Normal, 41, 45),
            (LobSize::Medium, 42, 46),
            (LobSize::Long, 43, 47),
        ] {
            for (code, expected) in [
                (text_code, ColumnKind::Text(size, charset::TextCollation::C)),
                (blob_code, ColumnKind::Blob(size)),
            ] {
                let column = decode_kind(code).unwrap();
                assert!(column == expected);
                assert_eq!(encode_kind(column).unwrap(), code);
                let declaration = column.declared_type(0).unwrap();
                assert_eq!(declaration.max_bytes(), Some(size.max_bytes()));
                assert_eq!(declaration.is_blob(), code == blob_code);
                assert_eq!(declaration.is_text_lob(), code == text_code);
            }
        }
        assert!(decode_kind(48).is_err());
        assert!(encode_kind(ColumnKind::Signed(IntegerWidth::U64)).is_err());
    }
}
