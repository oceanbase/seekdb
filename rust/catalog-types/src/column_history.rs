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

/// The stored column type and collation numbers come from the catalog schema.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ColumnKind {
    Boolean,
    Float32,
    Float64,
    Date,
    Composite,
    CatalogScalar(sql_types::postgres::Builtin),
    PgTimestamp,
    Signed(sql_types::IntegerWidth),
    Varbinary,
    Utf8mb4,
    Utf8mb4Char,
    Timestamp,
    MysqlDateTime,
    Text(sql_types::LobKind),
    Blob(sql_types::LobKind),
    Other,
}

impl ColumnKind {
    /// Resolve the storage layout for a bound SQL type, including domains.
    pub fn from_type(ty: sql_types::postgres::TypeRef) -> Option<(Self, u32)> {
        use sql_types::{postgres::Builtin, IntegerWidth, LobKind};
        let ty = ty.base_type();
        let lob = LobKind::Regular;
        Some(match ty.builtin()? {
            Builtin::Bool => (ColumnKind::Boolean, 1),
            Builtin::Float4 => (ColumnKind::Float32, 4),
            Builtin::Float8 => (ColumnKind::Float64, 8),
            Builtin::Date => (ColumnKind::Date, 10),
            Builtin::Timestamp => (ColumnKind::PgTimestamp, ty.typmod.try_into().unwrap_or(7)),
            Builtin::Int2 => (ColumnKind::Signed(IntegerWidth::Bits16), 6),
            Builtin::Int4 => (ColumnKind::Signed(IntegerWidth::Bits32), 11),
            Builtin::Int8 => (ColumnKind::Signed(IntegerWidth::Bits64), 20),
            Builtin::Varchar if ty.typmod > 4 => (ColumnKind::Utf8mb4, (ty.typmod - 4) as u32),
            Builtin::Bpchar if ty.typmod > 4 => (ColumnKind::Utf8mb4Char, (ty.typmod - 4) as u32),
            Builtin::Text => (ColumnKind::Text(lob), lob.max_bytes()),
            Builtin::Bytea => (ColumnKind::Blob(lob), lob.max_bytes()),
            builtin => ColumnKind::catalog_scalar(builtin)?,
        })
    }

    /// Canonical SQL declarations accepted by native CREATE and ALTER.
    pub fn declared_type(self, size: u32) -> Option<sql_types::postgres::TypeRef> {
        use sql_types::postgres::Builtin;
        let builtin = match self {
            Self::CatalogScalar(ty) => return Some(ty.type_ref()),
            Self::Float32 => Builtin::Float4,
            Self::Float64 => Builtin::Float8,
            Self::Date => Builtin::Date,
            Self::PgTimestamp => Builtin::Timestamp,
            Self::Boolean => Builtin::Bool,
            Self::Signed(width) => Builtin::integer(sql_types::IntegerType::Signed(width)),
            Self::Varbinary | Self::Blob(_) => Builtin::Bytea,
            Self::Utf8mb4 => Builtin::Varchar,
            Self::Utf8mb4Char => Builtin::Bpchar,
            Self::Text(_) => Builtin::Text,
            _ => return None,
        };
        builtin.declared(size)
    }

    pub fn catalog_scalar(ty: sql_types::postgres::Builtin) -> Option<(Self, u32)> {
        use sql_types::postgres::Builtin::*;
        let width = match ty {
            Char => 1,
            Name => 63,
            Point | Inet | Cidr => 64,
            Numeric => 68,
            Lseg | Box2D | Interval => 160,
            Path | Polygon | Float4Array | Float8Array => u16::MAX.into(),
            Money => 20,
            Xid8 => 20,
            Oid | Regproc | Regprocedure | Regoperator | Regclass | Regtype | Xid | Cid => 10,
            Tid => 18,
            OidVector | Int2Vector | Json | PgNodeTree | Varchar | Int2Array | Int4Array | OidArray | TextArray | AclArray => u16::MAX.into(),
            _ => return None,
        };
        Some((Self::CatalogScalar(ty), width))
    }

    pub fn supports_native_index_key(self) -> bool {
        matches!(self,
            Self::Boolean | Self::Signed(_) | Self::Varbinary | Self::Utf8mb4 | Self::Utf8mb4Char
            | Self::Text(_) | Self::Blob(_) | Self::Float32 | Self::Float64 | Self::Date
            | Self::PgTimestamp | Self::CatalogScalar(_)
        )
    }
}

pub fn column_kind(column_type: i64, collation: i64) -> ColumnKind {
    if let Some(sql_types::IntegerType::Signed(width)) = catalog_integer_type(column_type) {
        return ColumnKind::Signed(width);
    }
    match (column_type, collation) {
        (22, 63) => ColumnKind::Varbinary,
        (22, 45) => ColumnKind::Utf8mb4,
        (23, 45) => ColumnKind::Utf8mb4Char,
        (18, 63) => ColumnKind::Timestamp,
        (42, 63) => ColumnKind::MysqlDateTime,
        _ => ColumnKind::Other,
    }
}

pub fn catalog_integer_type(physical_id: i64) -> Option<sql_types::IntegerType> {
    use sql_types::{IntegerType::*, IntegerWidth::*};

    Some(match physical_id {
        1 => Signed(Bits8),
        2 => Signed(Bits16),
        3 => Signed(Bits24),
        4 => Signed(Bits32),
        5 => Signed(Bits64),
        6 => Unsigned(Bits8),
        7 => Unsigned(Bits16),
        8 => Unsigned(Bits24),
        9 => Unsigned(Bits32),
        10 => Unsigned(Bits64),
        _ => return None,
    })
}

/// SQL identity attributes. The sequence OID is assigned when the owning
/// column is published and resolved through its internal dependency on load.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    pub always: bool,
    pub sequence: crate::Oid,
    pub options: SequenceOptions,
}

/// Values shared by independent, serial and identity-owned sequences.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SequenceOptions {
    pub start: i64,
    /// Anchor of the current physical counter. RESTART WITH leaves start unchanged.
    pub first: i64,
    pub increment: i64,
    pub min: i64,
    pub max: i64,
    pub cycle: bool,
}

impl SequenceOptions {
    pub fn bounds(kind: ColumnKind) -> Option<(i64, i64)> {
        use sql_types::IntegerWidth::*;
        match kind {
            ColumnKind::Signed(Bits16) => Some((i16::MIN.into(), i16::MAX.into())),
            ColumnKind::Signed(Bits32) => Some((i32::MIN.into(), i32::MAX.into())),
            ColumnKind::Signed(Bits64) => Some((i64::MIN, i64::MAX)),
            _ => None,
        }
    }

    pub fn resize(&mut self, old: ColumnKind, new: ColumnKind) -> Option<()> {
        let (low, high) = Self::bounds(old)?;
        let (next_low, next_high) = Self::bounds(new)?;
        if self.min == low { self.min = next_low; }
        if self.max == high { self.max = next_high; }
        self.valid(new).then_some(())
    }

    pub fn valid(&self, kind: ColumnKind) -> bool {
        Self::bounds(kind).is_some_and(|(low, high)| {
            self.increment != 0 && self.min < self.max && self.min >= low && self.max <= high
                && (self.min..=self.max).contains(&self.start)
                && (self.min..=self.max).contains(&self.first)
        })
    }
}

#[derive(Clone)]
pub struct ColumnDefinition {
    pub id: i64,
    pub name: Vec<u8>,
    pub logical_type: Option<sql_types::postgres::TypeRef>,
    pub data_type: ColumnKind,
    pub size: u32,
    pub key_position: i64,
    pub nullable: bool,
    pub visible: bool,
    pub generated: bool,
    pub identity: Option<Box<Identity>>,
    /// SQL storage preference. None selects the declared type's default.
    pub storage_strategy: Option<StorageStrategy>,
    pub not_null_relied: bool,
    pub not_null_validated: bool,
    pub not_null_enabled: bool,
    pub storage: ColumnStorage,
}

#[derive(Clone)]
pub struct ColumnStorage {
    pub id: u64,
    pub precision: i16,
    pub scale: i16,
    pub descending: bool,
    pub autoincrement: bool,
    pub skip_index_attr: u64,
    /// No field in the physical row, including historical layouts after DROP.
    pub virtual_only: bool,
    pub has_original_default: bool,
    pub original_default: Vec<u8>,
    pub has_current_default: bool,
    pub current_default_is_expression: bool,
    pub current_default: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageStrategy {
    Plain,
    External,
    Extended,
    Main,
}

impl StorageStrategy {
    pub fn code(self) -> &'static str {
        match self {
            Self::Plain => "p",
            Self::External => "e",
            Self::Extended => "x",
            Self::Main => "m",
        }
    }
}

impl ColumnDefinition {
    /// A NOT VALID constraint governs new rows but allows old nulls until validation.
    pub fn has_unvalidated_not_null(&self) -> bool {
        self.not_null_enabled && !self.not_null_validated
    }

    pub fn change_type(&mut self, kind: ColumnKind, size: u32) {
        self.logical_type = kind.declared_type(size);
        self.data_type = kind;
        self.size = size;
    }

    pub fn for_create(
        id: i64,
        name: Vec<u8>,
        data_type: ColumnKind,
        size: u32,
        key_position: i64,
        nullable: bool,
    ) -> Self {
        Self {
            id,
            name,
            logical_type: data_type.declared_type(size),
            data_type,
            size,
            key_position,
            nullable,
            visible: true,
            generated: false,
            identity: None,
            storage_strategy: None,
            not_null_relied: false,
            not_null_validated: false,
            not_null_enabled: false,
            storage: ColumnStorage {
                id: id as u64,
                precision: -1,
                scale: -1,
                descending: false,
                autoincrement: false,
                skip_index_attr: 0,
                virtual_only: false,
                has_original_default: false,
                original_default: Vec::new(),
                has_current_default: false,
                current_default_is_expression: false,
                current_default: Vec::new(),
            },
        }
    }
}
