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

use sql_types::{LogicalTypeId, TextCollation};

use crate::column_history::{ColumnDefinition, ColumnKind};

const LEGACY_FORMAT: &[u8] = b"NTB3";
const NUMERIC_FORMAT: &[u8] = b"NTB5";
const FORMAT: &[u8] = b"NTB6";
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

    pub fn decode(bytes: &[u8]) -> Result<Self, InvalidDefinition> {
        let Some(mut input) = bytes.strip_prefix(VERSIONED_FORMAT) else {
            let (default_collation, columns) = decode_columns(bytes)?;
            return Ok(Self {
                default_collation,
                ..Self::initial(columns)
            });
        };
        let generation = u32::from_le_bytes(take(&mut input)?);
        let count = u32::from_le_bytes(take(&mut input)?) as usize;
        let length = count.checked_mul(8).ok_or(InvalidDefinition)?;
        let (mut lifetimes, definitions) =
            input.split_at_checked(length).ok_or(InvalidDefinition)?;
        let (default_collation, definitions) = decode_columns(definitions)?;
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
        Ok(Self {
            default_collation,
            generation,
            columns,
        })
    }
}

#[derive(Debug)]
pub struct InvalidDefinition;

fn encode_columns<'a>(
    output: &mut Vec<u8>,
    default_collation: TextCollation,
    columns: impl IntoIterator<Item = &'a ColumnDefinition>,
) -> Result<(), InvalidDefinition> {
    output.extend_from_slice(FORMAT);
    put_collation(output, default_collation)?;
    let mut rules = TableCollations::new(default_collation);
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
            rules.write_column(output, rule)?;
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

// NTB6 stores each canonical name once, in order of first use. Slot zero
// is the table default. A new slot is immediately followed by its name.
// The supported set bounds the scratch space even for untrusted input.
struct TableCollations {
    rules: [TextCollation; TextCollation::ALL.len()],
    len: usize,
}

impl TableCollations {
    fn new(default: TextCollation) -> Self {
        Self {
            rules: [default; TextCollation::ALL.len()],
            len: 1,
        }
    }

    fn append(&mut self, rule: TextCollation) -> Result<(), InvalidDefinition> {
        *self.rules.get_mut(self.len).ok_or(InvalidDefinition)? = rule;
        self.len += 1;
        Ok(())
    }

    fn write_column(
        &mut self,
        output: &mut Vec<u8>,
        rule: TextCollation,
    ) -> Result<(), InvalidDefinition> {
        let slot = self.rules[..self.len]
            .iter()
            .position(|&r| r == rule)
            .unwrap_or(self.len);
        output.push(u8::try_from(slot).map_err(|_| InvalidDefinition)?);
        if slot == self.len {
            self.append(rule)?;
            put_collation(output, rule)?;
        }
        Ok(())
    }

    fn read_column(&mut self, input: &mut &[u8]) -> Result<TextCollation, InvalidDefinition> {
        let [slot] = take(input)?;
        let slot = usize::from(slot);
        if slot < self.len {
            return Ok(self.rules[slot]);
        }
        if slot != self.len {
            return Err(InvalidDefinition);
        }
        let rule = read_named_collation(input)?;
        if self.rules[..self.len].contains(&rule) {
            return Err(InvalidDefinition);
        }
        self.append(rule)?;
        Ok(rule)
    }
}

fn put_collation(output: &mut Vec<u8>, rule: TextCollation) -> Result<(), InvalidDefinition> {
    let name = rule.sql_name().as_bytes();
    output.push(u8::try_from(name.len()).map_err(|_| InvalidDefinition)?);
    output.extend_from_slice(name);
    Ok(())
}

fn read_named_collation(input: &mut &[u8]) -> Result<TextCollation, InvalidDefinition> {
    let [len] = take(input)?;
    let (name, rest) = input
        .split_at_checked(usize::from(len))
        .ok_or(InvalidDefinition)?;
    *input = rest;
    TextCollation::from_catalog_name(name).ok_or(InvalidDefinition)
}

fn read_numeric_collation(input: &mut &[u8]) -> Result<TextCollation, InvalidDefinition> {
    TextCollation::from_catalog_id(u16::from_le_bytes(take(input)?)).ok_or(InvalidDefinition)
}

fn decode_columns(
    bytes: &[u8],
) -> Result<(TextCollation, Vec<ColumnDefinition>), InvalidDefinition> {
    enum Rules {
        Named(TableCollations),
        Numeric,
        Implicit,
    }
    let (mut input, default_collation, mut rules) =
        if let Some(mut input) = bytes.strip_prefix(FORMAT) {
            let default = read_named_collation(&mut input)?;
            (input, default, Rules::Named(TableCollations::new(default)))
        } else if let Some(mut input) = bytes.strip_prefix(NUMERIC_FORMAT) {
            let default = read_numeric_collation(&mut input)?;
            (input, default, Rules::Numeric)
        } else if let Some(input) = bytes.strip_prefix(LEGACY_FORMAT) {
            (input, TextCollation::DEFAULT, Rules::Implicit)
        } else {
            return Err(InvalidDefinition);
        };
    let mut columns = Vec::new();
    while !input.is_empty() {
        let id = i64::from_le_bytes(take(&mut input)?);
        let size = u32::from_le_bytes(take(&mut input)?);
        let precision = i16::from_le_bytes(take(&mut input)?);
        let scale = i16::from_le_bytes(take(&mut input)?);
        let [kind, key_position, nullable] = take(&mut input)?;
        let kind = decode_kind(kind, || match &mut rules {
            Rules::Named(names) => names.read_column(&mut input),
            Rules::Numeric => read_numeric_collation(&mut input),
            Rules::Implicit => Ok(default_collation),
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
    Ok((default_collation, columns))
}

fn encode_kind(kind: ColumnKind) -> Result<u8, InvalidDefinition> {
    Ok(match kind {
        ColumnKind::Signed(width) => width
            .integer_bits()
            .filter(|_| width.is_signed_integer())
            .ok_or(InvalidDefinition)?,
        ColumnKind::Varbinary => 1,
        ColumnKind::Utf8mb4(_) => 2,
        ColumnKind::Utf8mb4Char(_) => 3,
        ColumnKind::Text(tier, _) => lob_code(tier)
            .filter(|_| tier.is_text_lob())
            .ok_or(InvalidDefinition)?,
        ColumnKind::Blob(tier) => lob_code(tier)
            .filter(|_| tier.is_blob())
            .ok_or(InvalidDefinition)?,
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
        40..=43 => ColumnKind::Text(lob_kind(code)?, collation()?),
        44..=47 => ColumnKind::Blob(lob_kind(code)?),
        _ => ColumnKind::Signed(
            sql_types::LogicalTypeId::from_integer_bits(code, false).ok_or(InvalidDefinition)?,
        ),
    })
}

fn lob_code(id: LogicalTypeId) -> Option<u8> {
    Some(match id {
        LogicalTypeId::TinyText => 40,
        LogicalTypeId::Text => 41,
        LogicalTypeId::MediumText => 42,
        LogicalTypeId::LongText => 43,
        LogicalTypeId::TinyBlob => 44,
        LogicalTypeId::Blob => 45,
        LogicalTypeId::MediumBlob => 46,
        LogicalTypeId::LongBlob => 47,
        _ => return None,
    })
}

fn lob_kind(code: u8) -> Result<LogicalTypeId, InvalidDefinition> {
    match code {
        40 => Ok(LogicalTypeId::TinyText),
        41 => Ok(LogicalTypeId::Text),
        42 => Ok(LogicalTypeId::MediumText),
        43 => Ok(LogicalTypeId::LongText),
        44 => Ok(LogicalTypeId::TinyBlob),
        45 => Ok(LogicalTypeId::Blob),
        46 => Ok(LogicalTypeId::MediumBlob),
        47 => Ok(LogicalTypeId::LongBlob),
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
            ColumnKind::Blob(sql_types::LogicalTypeId::TinyBlob),
            ColumnKind::Text(sql_types::LogicalTypeId::Text, Utf8mb4UnicodeCi),
            ColumnKind::Utf8mb4(Utf8mb4GeneralCi),
            ColumnKind::Utf8mb4(Utf8mb4UnicodeCi),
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
        let initial = VersionedColumns {
            default_collation: Utf8mb4Bin,
            ..VersionedColumns::initial(columns)
        };
        let bytes = initial.encode().unwrap();
        for rule in [Utf8mb4GeneralCi, Utf8mb4Bin, Utf8mb4UnicodeCi] {
            let name = rule.sql_name().as_bytes();
            assert_eq!(bytes.windows(name.len()).filter(|s| *s == name).count(), 1);
        }
        let mut schema = VersionedColumns::decode(&bytes).unwrap();
        schema.generation = 1;
        schema.columns[1].lifetime.dropped = Some(1);
        let bytes = schema.encode().unwrap();
        let read = VersionedColumns::decode(&bytes).unwrap();
        assert_eq!(read.default_collation, Utf8mb4Bin);
        assert!(!read.columns[1].lifetime.contains(1));
        assert!(read
            .columns
            .iter()
            .map(|c| c.definition.data_type)
            .eq(kinds));
    }

    #[test]
    fn numeric_table_and_column_defaults_survive_reencoding() {
        // NTB5, default utf8mb4_unicode_ci, one nullable VARCHAR(4) COLLATE utf8mb4_bin.
        let bytes =
            b"NTB5\xe0\0\x10\0\0\0\0\0\0\0\x04\0\0\0\0\0\0\0\x02\0\x01\x2e\0\x01\0\0\0c\0\0";
        let old = VersionedColumns::decode(bytes).unwrap();
        let encoded = old.encode().unwrap();
        let read = VersionedColumns::decode(&encoded).unwrap();
        assert_eq!(read.default_collation, Utf8mb4UnicodeCi);
        assert!(read.columns[0].definition.data_type == ColumnKind::Utf8mb4(Utf8mb4Bin));
    }

    #[test]
    fn invalid_table_rule_or_column_reference_is_rejected() {
        assert!(VersionedColumns::decode(b"NTB6\x0butf8mb4_bad").is_err());
        assert!(VersionedColumns::decode(b"NTB6\x0butf8mb4_bi").is_err());
        let column = ColumnDefinition::for_create(
            16,
            b"c".to_vec(),
            ColumnKind::Utf8mb4(Utf8mb4Bin),
            4,
            0,
            true,
        );
        let mut bytes = VersionedColumns::initial(vec![column]).encode().unwrap();
        let name = Utf8mb4Bin.sql_name().as_bytes();
        let offset = bytes.windows(name.len()).position(|n| n == name).unwrap();
        bytes[offset - 2] = 2; // Slot 1 was never defined.
        assert!(VersionedColumns::decode(&bytes).is_err());
    }

    #[test]
    fn raw_byte_marker_is_not_a_table_text_default() {
        let mut bytes = NUMERIC_FORMAT.to_vec();
        bytes.extend_from_slice(&sql_types::column::BINARY_COLLATION.to_le_bytes());
        assert!(VersionedColumns::decode(&bytes).is_err());
    }
}

#[cfg(test)]
#[test]
fn native_column_codes_are_independent_of_logical_id_order() {
    use LogicalTypeId::*;
    let text = TextCollation::DEFAULT;
    for (code, kind) in [
        (1, ColumnKind::Varbinary),
        (2, ColumnKind::Utf8mb4(text)),
        (3, ColumnKind::Utf8mb4Char(text)),
        (8, ColumnKind::Signed(I8)),
        (16, ColumnKind::Signed(I16)),
        (24, ColumnKind::Signed(I24)),
        (32, ColumnKind::Signed(I32)),
        (64, ColumnKind::Signed(I64)),
        (40, ColumnKind::Text(TinyText, text)),
        (41, ColumnKind::Text(Text, text)),
        (42, ColumnKind::Text(MediumText, text)),
        (43, ColumnKind::Text(LongText, text)),
        (44, ColumnKind::Blob(TinyBlob)),
        (45, ColumnKind::Blob(Blob)),
        (46, ColumnKind::Blob(MediumBlob)),
        (47, ColumnKind::Blob(LongBlob)),
    ] {
        assert_eq!(encode_kind(kind).unwrap(), code);
        assert!(decode_kind(code, || Ok(text)).unwrap() == kind);
    }
    for invalid in [
        ColumnKind::Signed(U24),
        ColumnKind::Signed(Timestamp),
        ColumnKind::Text(Blob, text),
        ColumnKind::Blob(Text),
    ] {
        assert!(encode_kind(invalid).is_err());
    }
    for code in [0, 4, 23, 39, 48, 255] {
        assert!(decode_kind(code, || Ok(text)).is_err());
    }
}
