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

use super::{Error, TableName, check_name, decode_tablet};
use engine::TabletId;
use std::num::{NonZeroU32, NonZeroU64};

mod read;

const TABLE_FORMAT: &[u8; 4] = b"STB3";
const PARTITIONED_TABLE_FORMAT: &[u8; 4] = b"STB4";
const POSTGRES_TABLE_FORMAT: &[u8; 4] = b"STB5";
// The bare [2] key is the OID counter. Roles always append a nonempty name
// and must sort before the storage layout keys at [3].
pub(super) const ROLE_PREFIX: u8 = 2;
// Views share the relation namespace but own no storage tablets.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DefinitionKind {
    View,
    Composite,
    Domain,
    Function,
}

impl DefinitionKind {
    pub(super) const FUNCTION_SUFFIX: &'static str = "\0fn";

    pub(super) fn prefix(self) -> &'static [u8] {
        match self {
            Self::View => b"SVW1",
            Self::Composite => b"SCT1",
            Self::Domain => b"SDM1",
            Self::Function => b"SFN1",
        }
    }

    pub(super) fn key(self, name: TableName<'_>) -> Result<Vec<u8>, Error> {
        let mut key = name.key()?;
        // Names cannot contain a zero byte. Keep routine signatures separate
        // from relation names while preserving the database scan prefix.
        if self == Self::Function { key.extend_from_slice(Self::FUNCTION_SUFFIX.as_bytes()); }
        Ok(key)
    }

    pub(super) fn matches(value: &[u8]) -> bool {
        [Self::View, Self::Composite, Self::Domain, Self::Function].iter().any(|kind| value.starts_with(kind.prefix()))
    }
}

pub(super) fn role_key(name: &str) -> Result<Vec<u8>, Error> {
    check_name(name)?;
    let mut key = vec![ROLE_PREFIX];
    key.extend_from_slice(name.as_bytes());
    Ok(key)
}

pub struct Table {
    pub oid: NonZeroU32,
    pub(super) schema: Vec<u8>,
    pub tablet: TabletId,
    pub additional_tablets: Vec<TabletId>,
    pub revision: NonZeroU64,
    pub definition: Vec<u8>,
    pub postgres_definition: Option<Vec<u8>>,
    pub comment: Option<String>,
    pub indexes: Vec<Index>,
}

pub struct CatalogTable {
    pub name: String,
    pub table: Table,
}

#[derive(Clone)]
pub struct Index {
    pub tablet: TabletId,
    pub additional_tablets: Vec<TabletId>,
    /// A single searchable integer column, or zero for a computed key.
    pub column: u64,
    pub definition: Vec<u8>,
    pub statistics: Vec<(u16, u16)>,
    pub name: Vec<u8>,
    pub unique: bool,
}

impl Index {
    pub fn tablets(&self) -> impl Iterator<Item = TabletId> + '_ {
        std::iter::once(self.tablet).chain(self.additional_tablets.iter().copied())
    }

    /// Physical index for one data partition, in the same ordinal order as the table.
    pub fn for_partition(&self, ordinal: usize) -> Self {
        let tablet = match ordinal {
            0 => self.tablet,
            n => self.additional_tablets[n - 1],
        };
        Self {
            tablet,
            additional_tablets: Vec::new(),
            name: self.name.clone(),
            column: self.column,
            definition: self.definition.clone(),
            statistics: self.statistics.clone(),
            unique: self.unique,
        }
    }
}

impl Table {
    pub fn has_layout(&self) -> bool {
        !self.schema.is_empty()
    }

    pub fn columns(&self) -> Result<catalog_metadata::native_table::VersionedColumns, Error> {
        catalog_metadata::native_table::VersionedColumns::decode(&self.schema)
            .map_err(|_| Error::InvalidCatalog)
    }


    pub fn data_tablets(&self) -> impl Iterator<Item = TabletId> + '_ {
        std::iter::once(self.tablet).chain(self.additional_tablets.iter().copied())
    }

    pub fn tablets(&self) -> impl Iterator<Item = TabletId> + '_ {
        self.data_tablets().chain(self.indexes.iter().flat_map(Index::tablets))
    }

    pub(super) fn next_revision(&self) -> Result<NonZeroU64, Error> {
        self.revision.checked_add(1).ok_or(Error::InvalidCatalog)
    }

    pub(super) fn encode(&self) -> Vec<u8> {
        let mut value = Vec::with_capacity(TABLE_FORMAT.len() + 16 + self.definition.len());
        value.extend_from_slice(b"SPR1");
        value.extend_from_slice(&self.oid.get().to_le_bytes());
        value.extend_from_slice(&(self.schema.len() as u32).to_le_bytes());
        value.extend_from_slice(&self.schema);
        if let Some(comment) = &self.comment {
            value.extend_from_slice(b"SCM1");
            value.extend_from_slice(&(comment.len() as u32).to_le_bytes());
            value.extend_from_slice(comment.as_bytes());
        }
        if let Some(postgres) = &self.postgres_definition {
            value.extend_from_slice(POSTGRES_TABLE_FORMAT);
            value.extend_from_slice(&(self.additional_tablets.len() as u32).to_le_bytes());
            for tablet in &self.additional_tablets {
                value.extend_from_slice(&tablet.0.to_le_bytes());
            }
            value.extend_from_slice(&(self.definition.len() as u32).to_le_bytes());
            value.extend_from_slice(&(postgres.len() as u32).to_le_bytes());
        } else if self.additional_tablets.is_empty() {
            value.extend_from_slice(TABLE_FORMAT);
        } else {
            value.extend_from_slice(PARTITIONED_TABLE_FORMAT);
            value.extend_from_slice(&(self.additional_tablets.len() as u32).to_le_bytes());
            for tablet in &self.additional_tablets {
                value.extend_from_slice(&tablet.0.to_le_bytes());
            }
        }
        value.extend_from_slice(&self.tablet.0.to_le_bytes());
        value.extend_from_slice(&self.revision.get().to_le_bytes());
        value.extend_from_slice(&(self.indexes.len() as u32).to_le_bytes());
        for index in &self.indexes {
            for tablet in index.tablets() {
                value.extend_from_slice(&tablet.0.to_le_bytes());
            }
            value.extend_from_slice(&index.column.to_le_bytes());
            let extended = !index.definition.is_empty();
            value.push(u8::from(index.unique) | (u8::from(extended) << 1));
            if extended {
                value.extend_from_slice(&(index.definition.len() as u32).to_le_bytes());
                value.extend_from_slice(&index.definition);
                value.extend_from_slice(&(index.statistics.len() as u16).to_le_bytes());
                for (position, target) in &index.statistics {
                    value.extend_from_slice(&position.to_le_bytes());
                    value.extend_from_slice(&target.to_le_bytes());
                }
            }
            value.extend_from_slice(&(index.name.len() as u32).to_le_bytes());
            value.extend_from_slice(&index.name);
        }
        value.extend_from_slice(&self.definition);
        if let Some(postgres) = &self.postgres_definition {
            value.extend_from_slice(postgres);
        }
        value
    }

    pub(super) fn decode(value: &[u8]) -> Result<Self, Error> {
        if !value.starts_with(b"SPR1") {
            let t = super::Table::decode(value)?;
            return Ok(Self {
                oid: t.oid.ok_or(Error::InvalidCatalog)?, tablet: t.tablet, revision: t.revision,
                schema: t.definition, definition: Vec::new(), comment: None, postgres_definition: None,
                additional_tablets: Vec::new(),
                indexes: t.indexes.into_iter().map(|i| Index {
                    tablet: i.tablet, column: i.column, name: i.name, unique: i.unique,
                    definition: Vec::new(), statistics: Vec::new(), additional_tablets: Vec::new(),
                }).collect(),
            });
        }
        let (oid, value) = value.strip_prefix(b"SPR1").and_then(|v| v.split_first_chunk()).ok_or(Error::InvalidCatalog)?;
        let oid = NonZeroU32::new(u32::from_le_bytes(*oid)).ok_or(Error::InvalidCatalog)?;
        let (length, value) = value.split_first_chunk().ok_or(Error::InvalidCatalog)?;
        let (schema, value) = value.split_at_checked(u32::from_le_bytes(*length) as usize).ok_or(Error::InvalidCatalog)?;
        let (comment, value) = if let Some(rest) = value.strip_prefix(b"SCM1") {
            let (size, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let (bytes, rest) = rest.split_at_checked(u32::from_le_bytes(*size) as usize)
                .ok_or(Error::InvalidCatalog)?;
            let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?;
            (Some(text.to_owned()), rest)
        } else {
            (None, value)
        };
        let (additional_tablets, value, postgres_lengths) = if let Some(rest) = value.strip_prefix(POSTGRES_TABLE_FORMAT) {
            let (count, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let count = u32::from_le_bytes(*count) as usize;
            let (tablets, rest) = decode_tablets(rest, count)?;
            let (definition, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let (postgres, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            (tablets, rest, Some((u32::from_le_bytes(*definition) as usize, u32::from_le_bytes(*postgres) as usize)))
        } else if let Some(rest) = value.strip_prefix(PARTITIONED_TABLE_FORMAT) {
            let (count, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let count = u32::from_le_bytes(*count) as usize;
            if count == 0 {
                return Err(Error::InvalidCatalog);
            }
            let (tablets, rest) = decode_tablets(rest, count)?;
            (tablets, rest, None)
        } else {
            (Vec::new(), value.strip_prefix(TABLE_FORMAT).ok_or(Error::InvalidCatalog)?, None)
        };
        let (id, rest) = value
            .split_first_chunk::<8>()
            .ok_or(Error::InvalidCatalog)?;
        let (revision, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
        let (count, mut rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
        let mut indexes = Vec::new();
        for _ in 0..u32::from_le_bytes(*count) {
            let (tablet, tail) = rest.split_first_chunk::<8>().ok_or(Error::InvalidCatalog)?;
            let (local_tablets, tail) = decode_tablets(tail, additional_tablets.len())?;
            let (column, tail) = tail.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let (&flags, mut tail) = tail.split_first().ok_or(Error::InvalidCatalog)?;
            if flags > 3 { return Err(Error::InvalidCatalog); }
            let unique = flags & 1 != 0;
            let mut definition = Vec::new();
            let mut statistics = Vec::new();
            if flags & 2 != 0 {
                let (size, rest) = tail.split_first_chunk().ok_or(Error::InvalidCatalog)?;
                let (sql, rest) = rest.split_at_checked(u32::from_le_bytes(*size) as usize)
                    .ok_or(Error::InvalidCatalog)?;
                if sql.is_empty() { return Err(Error::InvalidCatalog); }
                definition.extend_from_slice(sql);
                let (count, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
                tail = rest;
                for _ in 0..u16::from_le_bytes(*count) {
                    let (position, rest) = tail.split_first_chunk().ok_or(Error::InvalidCatalog)?;
                    let (target, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
                    statistics.push((u16::from_le_bytes(*position), u16::from_le_bytes(*target)));
                    tail = rest;
                }
            }
            let (len, tail) = tail.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let (name, tail) = tail
                .split_at_checked(u32::from_le_bytes(*len) as usize)
                .ok_or(Error::InvalidCatalog)?;
            indexes.push(Index {
                tablet: decode_tablet(tablet)?,
                additional_tablets: local_tablets,
                column: u64::from_le_bytes(*column),
                definition,
                statistics,
                name: name.to_vec(),
                unique,
            });
            rest = tail;
        }
        let (definition, postgres_definition) = if let Some((definition, postgres)) = postgres_lengths {
            let (native, rest) = rest.split_at_checked(definition).ok_or(Error::InvalidCatalog)?;
            let (postgres, rest) = rest.split_at_checked(postgres).ok_or(Error::InvalidCatalog)?;
            if !rest.is_empty() {
                return Err(Error::InvalidCatalog);
            }
            (native.to_vec(), Some(postgres.to_vec()))
        } else {
            (rest.to_vec(), None)
        };
        Ok(Self {
            oid,
            schema: schema.to_vec(),
            tablet: decode_tablet(id)?,
            additional_tablets,
            revision: NonZeroU64::new(u64::from_le_bytes(*revision))
                .ok_or(Error::InvalidCatalog)?,
            definition,
            comment,
            postgres_definition,
            indexes,
        })
    }

    pub fn write_target(&self) -> engine::WriteTarget {
        engine::WriteTarget {
            tablet: self.tablet,
            schema_version: Some(self.revision),
        }
    }
}

fn decode_tablets(input: &[u8], count: usize) -> Result<(Vec<TabletId>, &[u8]), Error> {
    let len = count.checked_mul(size_of::<u64>()).ok_or(Error::InvalidCatalog)?;
    let (values, tail) = input.split_at_checked(len).ok_or(Error::InvalidCatalog)?;
    Ok((values.chunks_exact(size_of::<u64>()).map(decode_tablet).collect::<Result<_, _>>()?, tail))
}
