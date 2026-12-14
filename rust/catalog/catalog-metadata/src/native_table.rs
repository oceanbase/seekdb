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

use sql_types::{IntegerWidth, LobKind, TextCollation};

use crate::column_history::{ColumnDefinition, ColumnKind};

const LEGACY_FORMAT: &[u8] = b"NTB3";
const FORMAT: &[u8] = b"NTB5";
const VERSIONED_FORMAT: &[u8] = b"NTB4";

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
pub struct VersionedColumn {
    pub definition: ColumnDefinition,
    pub lifetime: ColumnLifetime,
}

pub struct VersionedColumns {
    /// Inherited by new text columns even when all existing columns override it.
    pub default_collation: TextCollation,
    pub generation: u32,
    pub columns: Vec<VersionedColumn>,
}

impl VersionedColumns {
    pub fn initial(columns: Vec<ColumnDefinition>) -> Self {
        Self {
            default_collation: TextCollation::DEFAULT,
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

    pub fn encode(&self) -> Result<Vec<u8>, InvalidDefinition> {
        let mut output = Vec::new();
        if self.generation != 0 {
            let count = u32::try_from(self.columns.len()).map_err(|_| InvalidDefinition)?;
            output.extend_from_slice(VERSIONED_FORMAT);
            output.extend_from_slice(&self.generation.to_le_bytes());
            output.extend_from_slice(&count.to_le_bytes());
            for column in &self.columns {
                output.extend_from_slice(&column.lifetime.added.to_le_bytes());
                output.extend_from_slice(&column.lifetime.dropped.unwrap_or(0).to_le_bytes());
            }
        }
        encode_columns(
            &mut output,
            self.default_collation,
            self.columns.iter().map(|column| &column.definition),
        )?;
        Ok(output)
    }

    pub fn decode(bytes: &[u8]) -> Result<Option<Self>, InvalidDefinition> {
        let Some(mut input) = bytes.strip_prefix(VERSIONED_FORMAT) else {
            return Ok(
                decode_columns(bytes)?.map(|(default_collation, columns)| Self {
                    default_collation,
                    ..Self::initial(columns)
                }),
            );
        };
        let generation = u32::from_le_bytes(take(&mut input)?);
        let count = u32::from_le_bytes(take(&mut input)?) as usize;
        let length = count.checked_mul(8).ok_or(InvalidDefinition)?;
        let (mut lifetimes, definitions) =
            input.split_at_checked(length).ok_or(InvalidDefinition)?;
        let (default_collation, definitions) =
            decode_columns(definitions)?.ok_or(InvalidDefinition)?;
        if definitions.len() != count || generation == 0 {
            return Err(InvalidDefinition);
        }
        let mut columns = Vec::with_capacity(count);
        for definition in definitions {
            let added = u32::from_le_bytes(take(&mut lifetimes)?);
            let dropped = std::num::NonZeroU32::new(u32::from_le_bytes(take(&mut lifetimes)?))
                .map(std::num::NonZeroU32::get);
            if added > generation
                || dropped.is_some_and(|dropped| dropped <= added || dropped > generation)
            {
                return Err(InvalidDefinition);
            }
            columns.push(VersionedColumn {
                definition,
                lifetime: ColumnLifetime { added, dropped },
            });
        }
        Ok(Some(Self {
            default_collation,
            generation,
            columns,
        }))
    }
}

#[derive(Debug)]
pub struct InvalidDefinition;

/// Persist the columns accepted by the native row layout.
pub fn encode(
    columns: &[ColumnDefinition],
    default_collation: TextCollation,
) -> Result<Vec<u8>, InvalidDefinition> {
    let mut output = Vec::new();
    encode_columns(&mut output, default_collation, columns)?;
    Ok(output)
}

fn encode_columns<'a>(
    output: &mut Vec<u8>,
    default_collation: TextCollation,
    columns: impl IntoIterator<Item = &'a ColumnDefinition>,
) -> Result<(), InvalidDefinition> {
    output.extend_from_slice(FORMAT);
    output.extend_from_slice(&default_collation.catalog_id().to_le_bytes());
    for column in columns {
        output.extend_from_slice(&column.storage.id.to_le_bytes());
        output.extend_from_slice(&column.size.to_le_bytes());
        output.extend_from_slice(&column.storage.precision.to_le_bytes());
        output.extend_from_slice(&column.storage.scale.to_le_bytes());
        output.push(encode_kind(column.data_type)?);
        output.push(u8::try_from(column.key_position).map_err(|_| InvalidDefinition)?);
        output.push(u8::from(column.nullable));
        if let ColumnKind::Utf8mb4(rule)
        | ColumnKind::Utf8mb4Char(rule)
        | ColumnKind::Text(_, rule) = column.data_type
        {
            output.extend_from_slice(&rule.catalog_id().to_le_bytes());
        }
        put_bytes(output, &column.name)?;
        output.push(u8::from(column.storage.has_original_default));
        if column.storage.has_original_default {
            put_bytes(output, &column.storage.original_default)?;
        }
        if column.storage.has_current_default {
            output.push(1);
            put_bytes(output, &column.storage.current_default)?;
        } else {
            output.push(0);
        }
    }
    Ok(())
}

fn read_collation(input: &mut &[u8]) -> Result<TextCollation, InvalidDefinition> {
    TextCollation::from_catalog_id(u16::from_le_bytes(take(input)?)).ok_or(InvalidDefinition)
}

fn decode_columns(
    bytes: &[u8],
) -> Result<Option<(TextCollation, Vec<ColumnDefinition>)>, InvalidDefinition> {
    let (mut input, default_collation, legacy) = if let Some(mut input) = bytes.strip_prefix(FORMAT)
    {
        let default = read_collation(&mut input)?;
        (input, default, false)
    } else if let Some(input) = bytes.strip_prefix(LEGACY_FORMAT) {
        (input, TextCollation::DEFAULT, true)
    } else {
        return Ok(None);
    };
    let mut columns = Vec::new();
    while !input.is_empty() {
        let id = i64::from_le_bytes(take(&mut input)?);
        let size = u32::from_le_bytes(take(&mut input)?);
        let precision = i16::from_le_bytes(take(&mut input)?);
        let scale = i16::from_le_bytes(take(&mut input)?);
        let [kind, key_position, nullable] = take(&mut input)?;
        let kind = decode_kind(kind, || {
            if legacy {
                Ok(TextCollation::DEFAULT)
            } else {
                read_collation(&mut input)
            }
        })?;
        let name = bytes_field(&mut input)?.to_vec();
        let mut column = ColumnDefinition::for_create(
            id,
            name,
            kind,
            size,
            i64::from(key_position),
            flag(nullable)?,
        );
        column.storage.precision = precision;
        column.storage.scale = scale;
        let [original] = take(&mut input)?;
        if flag(original)? {
            column.storage.has_original_default = true;
            column.storage.original_default = bytes_field(&mut input)?.to_vec();
        }
        let [has_default] = take(&mut input)?;
        if flag(has_default)? {
            column.storage.has_current_default = true;
            column.storage.current_default = bytes_field(&mut input)?.to_vec();
        }
        columns.push(column);
    }
    Ok(Some((default_collation, columns)))
}

fn encode_kind(kind: ColumnKind) -> Result<u8, InvalidDefinition> {
    Ok(match kind {
        ColumnKind::Signed(width) => width as u8,
        ColumnKind::Varbinary => 1,
        ColumnKind::Utf8mb4(_) => 2,
        ColumnKind::Utf8mb4Char(_) => 3,
        ColumnKind::Text(tier, _) => 40 + lob_code(tier),
        ColumnKind::Blob(tier) => 44 + lob_code(tier),
        _ => return Err(InvalidDefinition),
    })
}

fn decode_kind(
    code: u8,
    collation: impl FnOnce() -> Result<TextCollation, InvalidDefinition>,
) -> Result<ColumnKind, InvalidDefinition> {
    Ok(match code {
        1 => ColumnKind::Varbinary,
        2 => ColumnKind::Utf8mb4(collation()?),
        3 => ColumnKind::Utf8mb4Char(collation()?),
        40..=43 => ColumnKind::Text(lob_kind(code - 40)?, collation()?),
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

fn flag(value: u8) -> Result<bool, InvalidDefinition> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(InvalidDefinition),
    }
}

fn put_bytes(output: &mut Vec<u8>, value: &[u8]) -> Result<(), InvalidDefinition> {
    let len = u32::try_from(value.len()).map_err(|_| InvalidDefinition)?;
    output.extend_from_slice(&len.to_le_bytes());
    output.extend_from_slice(value);
    Ok(())
}

fn bytes_field<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], InvalidDefinition> {
    let len = u32::from_le_bytes(take(input)?) as usize;
    let (value, rest) = input.split_at_checked(len).ok_or(InvalidDefinition)?;
    *input = rest;
    Ok(value)
}

fn take<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], InvalidDefinition> {
    let (value, rest) = input.split_first_chunk().ok_or(InvalidDefinition)?;
    *input = rest;
    Ok(*value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sql_types::TextCollation::{Utf8mb4Bin, Utf8mb4GeneralCi, Utf8mb4UnicodeCi};

    #[test]
    fn text_rules_survive_a_schema_change_without_tagging_byte_columns() {
        let kinds = [
            ColumnKind::Utf8mb4(Utf8mb4GeneralCi),
            ColumnKind::Varbinary,
            ColumnKind::Utf8mb4Char(Utf8mb4Bin),
            ColumnKind::Blob(LobKind::Tiny),
            ColumnKind::Text(LobKind::Regular, Utf8mb4UnicodeCi),
        ];
        let columns = kinds
            .iter()
            .enumerate()
            .map(|(i, &kind)| {
                ColumnDefinition::for_create(
                    16 + i as i64,
                    format!("c{i}").into_bytes(),
                    kind,
                    4,
                    0,
                    true,
                )
            })
            .collect::<Vec<_>>();
        let bytes = encode(&columns, Utf8mb4Bin).unwrap();
        let mut schema = VersionedColumns::decode(&bytes).unwrap().unwrap();
        schema.generation = 1;
        schema.columns[1].lifetime.dropped = Some(1);
        let bytes = schema.encode().unwrap();
        let read = VersionedColumns::decode(&bytes).unwrap().unwrap();
        assert_eq!(read.default_collation, Utf8mb4Bin);
        assert!(!read.columns[1].lifetime.contains(1));
        assert!(read
            .columns
            .iter()
            .map(|c| c.definition.data_type)
            .eq(kinds));
    }

    #[test]
    fn raw_byte_marker_is_not_a_table_text_default() {
        let mut bytes = FORMAT.to_vec();
        bytes.extend_from_slice(&sql_types::column::BINARY_COLLATION.to_le_bytes());
        assert!(VersionedColumns::decode(&bytes).is_err());
    }
}
