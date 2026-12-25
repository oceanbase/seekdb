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
    Float8,
    Date,
    Composite,
    Range,
    NamedEnum,
    CatalogScalar(sql_types::postgres::Oid),
    PgTimestamp,
    PgTimestampTz,
    Signed(sql_types::IntegerWidth),
    Float4,
    Varbinary,
    Varchar(charset::TextCollation),
    Char(charset::TextCollation),
    Timestamp,
    MysqlDateTime,
    Text(sql_types::LobSize, charset::TextCollation),
    Blob(sql_types::LobSize),
    Other,
}

impl ColumnKind {
    /// Resolve the storage layout for a bound SQL type, including domains.
    pub fn from_type(ty: &sql_types::SqlType) -> Option<(Self, u32)> {
        use sql_types::{postgres::Oid, IntegerWidth, LobSize};
        let ty = ty.base_type();
        if ty.range_subtype().is_some() && (ty.builtin().is_none() || ty.oid() == Oid::INT4_RANGE) {
            return Some((Self::Range, 64));
        }
        if ty.is_composite() || ty.record_element().is_some() {
            return Some((Self::Composite, u16::MAX.into()));
        }
        if ty.is_named_enum() {
            return Some((Self::NamedEnum, 4));
        }
        // Unbounded PostgreSQL text and bytea must fit any payload the
        // row codec can store. The codec checks the combined encoded row.
        let lob = ty.lob_size().unwrap_or(LobSize::Medium);
        Some(match ty.builtin()? {
            Oid::BOOL => (ColumnKind::Boolean, 1),
            Oid::FLOAT4 => (ColumnKind::Float4, 4),
            Oid::FLOAT8 => (ColumnKind::Float8, 8),
            Oid::DATE => (ColumnKind::Date, 10),
            Oid::TIMESTAMPTZ => (ColumnKind::PgTimestampTz, ty.typmod().try_into().unwrap_or(7)),
            Oid::TIMESTAMP => (ColumnKind::PgTimestamp, ty.typmod().try_into().unwrap_or(7)),
            Oid::INT2 => (ColumnKind::Signed(IntegerWidth::I16), 6),
            Oid::INT4 => (ColumnKind::Signed(IntegerWidth::I32), 11),
            Oid::INT8 => (ColumnKind::Signed(IntegerWidth::I64), 20),
            Oid::VARCHAR if ty.typmod() > 4 => (ColumnKind::Varchar(charset::TextCollation::C), (ty.typmod() - 4) as u32),
            Oid::BPCHAR if ty.typmod() > 4 => (ColumnKind::Char(charset::TextCollation::C), (ty.typmod() - 4) as u32),
            Oid::TEXT => (ColumnKind::Text(lob, charset::TextCollation::C), lob.max_bytes()),
            Oid::BYTEA => (ColumnKind::Blob(lob), lob.max_bytes()),
            builtin => ColumnKind::catalog_scalar(builtin)?,
        })
    }

    pub fn catalog_scalar(ty: sql_types::Oid) -> Option<(Self, u32)> {
        use sql_types::Oid;
        let width = match ty {
            Oid::CHAR => 1,
            Oid::NAME => 63,
            Oid::INT4_RANGE | Oid::POINT | Oid::INET | Oid::CIDR => 64,
            oid if oid.range_family().is_some() || oid.array_element().is_some_and(|t|t.range_family().is_some()) => u16::MAX.into(),
            Oid::NUMERIC => 68,
            Oid::LINE | Oid::LSEG | Oid::BOX | Oid::CIRCLE | Oid::INTERVAL => 160,
            Oid::REFCURSOR | Oid::POINT_ARRAY | Oid::BIT | Oid::VARBIT | Oid::INET_ARRAY | Oid::CIDR_ARRAY | Oid::PG_SNAPSHOT | Oid::TXID_SNAPSHOT | Oid::TIME | Oid::TIME_WITH_TIME_ZONE | Oid::XML | Oid::PATH | Oid::POLYGON | Oid::FLOAT4_ARRAY | Oid::FLOAT8_ARRAY => u16::MAX.into(),
            Oid::MONEY => 20,
            Oid::XID8 | Oid::OID8 => 20,
            Oid::PG_LSN => 17,
            Oid::OID | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR | Oid::REGOPER | Oid::REGCOLLATION | Oid::REGDATABASE | Oid::REGDICTIONARY | Oid::REGCLASS | Oid::REGTYPE | Oid::XID | Oid::CID => 10,
            Oid::UUID => 16,
            Oid::MACADDR => 6,
            Oid::MACADDR8 => 8,
            Oid::TID => 18,
            Oid::OID_VECTOR | Oid::INT2_VECTOR | Oid::JSONB | Oid::JSON | Oid::JSON_ARRAY | Oid::JSONB_ARRAY | Oid::PG_NODE_TREE | Oid::VARCHAR | Oid::BPCHAR | Oid::INT2_VECTOR_ARRAY | Oid::XID_ARRAY | Oid::OID_VECTOR_ARRAY | Oid::INTERVAL_ARRAY | Oid::TIMESTAMPTZ_ARRAY | Oid::TIMESTAMP_ARRAY | Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY | Oid::UUID_ARRAY | Oid::BYTEA_ARRAY | Oid::BOOL_ARRAY | Oid::NUMERIC_ARRAY | Oid::OID_ARRAY | Oid::REGCLASS_ARRAY | Oid::REGTYPE_ARRAY | Oid::TEXT_ARRAY | Oid::BPCHAR_ARRAY | Oid::VARCHAR_ARRAY | Oid::NAME_ARRAY | Oid::CHAR_ARRAY | Oid::ACLITEM_ARRAY => u16::MAX.into(),
            _ => return None,
        };
        Some((Self::CatalogScalar(ty), width))
    }

    /// Combine the column storage constraints with its SQL type identity.
    pub fn declared_type(self, size: u32) -> Option<::sql_types::SqlType> {
        use ::sql_types::{SqlType, Oid};
        match self {
            Self::CatalogScalar(ty) => Some(ty.sql_type()),
            Self::Date => Some(Oid::DATE.sql_type()),
            Self::PgTimestamp => Oid::TIMESTAMP.declared(size),
            Self::PgTimestampTz => Oid::TIMESTAMPTZ.declared(size),
            Self::Float8 => Some(Oid::FLOAT8.sql_type()),
            Self::Boolean => Some(Oid::BOOL.sql_type()),
            Self::Signed(width) => SqlType::integer(width),
            Self::Float4 => Some(Oid::FLOAT4.sql_type()),
            Self::Varbinary => Some(SqlType::varbinary(size)),
            Self::Blob(tier) => Some(SqlType::blob(tier)),
            Self::Varchar(_) => Oid::VARCHAR.declared(size),
            Self::Char(_) => Oid::BPCHAR.declared(size),
            Self::Text(tier, rule) => {
                SqlType::text(tier, rule).with_collation_oid(Oid::DEFAULT_COLLATION)
            }
            _ => None,
        }
    }

    pub fn supports_index_key(self) -> bool {
        self.supports_native_index_key()
            || matches!(
                self,
                Self::Varbinary
                    | Self::Varchar(_)
                    | Self::Char(_)
                    | Self::Text(..)
                    | Self::Blob(_)
                    | Self::Float4
                    | Self::Float8
                    | Self::Date
                    | Self::PgTimestamp
                    | Self::PgTimestampTz
                    | Self::CatalogScalar(_)
                    | Self::NamedEnum
                    | Self::Composite
            )
    }

    pub fn supports_native_index_key(self) -> bool {
        match self {
            Self::Boolean => true,
            Self::Signed(width) => sql_types::SqlType::integer(width).is_some(),
            _ => false,
        }
    }
}

pub fn column_kind(column_type: i64, collation: i64) -> ColumnKind {
    if let Some(width) = catalog_integer_type(column_type).filter(|id| id.is_signed_integer()) {
        return ColumnKind::Signed(width);
    }
    match (column_type, collation) {
        (22, 63) => ColumnKind::Varbinary,
        // Historical numeric text rules do not identify the C ordering.
        (22 | 23, _) => ColumnKind::Other,
        (18, 63) => ColumnKind::Timestamp,
        (42, 63) => ColumnKind::MysqlDateTime,
        _ => ColumnKind::Other,
    }
}

pub fn catalog_integer_type(physical_id: i64) -> Option<sql_types::IntegerWidth> {
    Some(match physical_id {
        1 => sql_types::IntegerWidth::I8,
        2 => sql_types::IntegerWidth::I16,
        3 => sql_types::IntegerWidth::I24,
        4 => sql_types::IntegerWidth::I32,
        5 => sql_types::IntegerWidth::I64,
        6 => sql_types::IntegerWidth::U8,
        7 => sql_types::IntegerWidth::U16,
        8 => sql_types::IntegerWidth::U24,
        9 => sql_types::IntegerWidth::U32,
        10 => sql_types::IntegerWidth::U64,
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
    pub cache: i64,
}

/// Missing fields preserve the current value on ALTER. A present field
/// without a number requests the SQL default (NO MINVALUE, RESTART).
#[derive(Default)]
pub struct SequenceChanges {
    pub width: Option<sql_types::IntegerWidth>,
    pub restart: Option<Option<i64>>,
    pub start: Option<i64>,
    pub increment: Option<i64>,
    pub min: Option<Option<i64>>,
    pub max: Option<Option<i64>>,
    pub cycle: Option<bool>,
    pub cache: Option<i64>,
}

#[derive(Clone, Copy, Debug)]
pub enum SequenceError {
    Type,
    ZeroIncrement,
    Cache(i64),
    Bounds(i64, i64),
    OutOfRange(&'static str, i64, &'static str),
    Below(&'static str, i64, i64),
    Above(&'static str, i64, i64),
}

impl std::fmt::Display for SequenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Type => write!(f, "sequence type must be smallint, integer, or bigint"),
            Self::ZeroIncrement => write!(f, "INCREMENT must not be zero"),
            Self::Cache(n) => write!(f, "CACHE ({n}) must be greater than zero"),
            Self::Bounds(min, max) => write!(f, "MINVALUE ({min}) must be less than MAXVALUE ({max})"),
            Self::OutOfRange(option, n, ty) => write!(f, "{option} ({n}) is out of range for sequence data type {ty}"),
            Self::Below(option, n, min) => write!(f, "{option} value ({n}) cannot be less than MINVALUE ({min})"),
            Self::Above(option, n, max) => write!(f, "{option} value ({n}) cannot be greater than MAXVALUE ({max})"),
        }
    }
}

impl SequenceChanges {
    pub fn apply(&self, kind: ColumnKind, previous: Option<(ColumnKind, SequenceOptions)>) -> Result<SequenceOptions, SequenceError> {
        let (low, high) = SequenceOptions::bounds(kind).ok_or(SequenceError::Type)?;
        let old = if let Some((old_kind, mut spec)) = previous {
            let (old_low, old_high) = SequenceOptions::bounds(old_kind).ok_or(SequenceError::Type)?;
            if spec.min == old_low { spec.min = low; }
            if spec.max == old_high { spec.max = high; }
            Some(spec)
        } else {
            None
        };
        let increment = self.increment.or(old.map(|s| s.increment)).unwrap_or(1);
        let min = self.min.unwrap_or(old.map(|s| s.min)).unwrap_or(if increment > 0 { 1 } else { low });
        let max = self.max.unwrap_or(old.map(|s| s.max)).unwrap_or(if increment > 0 { high } else { -1 });
        let start = self.start.or(old.map(|s| s.start)).unwrap_or(if increment > 0 { min } else { max });
        let first = self.restart.unwrap_or(old.map(|s| s.first)).unwrap_or(start);
        let cycle = self.cycle.or(old.map(|s| s.cycle)).unwrap_or(false);
        let cache = self.cache.or(old.map(|s| s.cache)).unwrap_or(1);
        let spec = SequenceOptions { start, first, increment, min, max, cycle, cache };
        spec.validate(kind)?;
        Ok(spec)
    }
}

impl SequenceOptions {
    pub fn bounds(kind: ColumnKind) -> Option<(i64, i64)> {
        use sql_types::IntegerWidth::*;
        match kind {
            ColumnKind::Signed(I16) => Some((i16::MIN.into(), i16::MAX.into())),
            ColumnKind::Signed(I32) => Some((i32::MIN.into(), i32::MAX.into())),
            ColumnKind::Signed(I64) => Some((i64::MIN, i64::MAX)),
            _ => None,
        }
    }

    pub fn valid(&self, kind: ColumnKind) -> bool {
        self.validate(kind).is_ok()
    }

    fn validate(&self, kind: ColumnKind) -> Result<(), SequenceError> {
        use sql_types::IntegerWidth;
        let (low, high) = Self::bounds(kind).ok_or(SequenceError::Type)?;
        let ty = match kind {
            ColumnKind::Signed(IntegerWidth::I16) => "smallint",
            ColumnKind::Signed(IntegerWidth::I32) => "integer",
            ColumnKind::Signed(IntegerWidth::I64) => "bigint",
            _ => return Err(SequenceError::Type),
        };
        if self.increment == 0 { return Err(SequenceError::ZeroIncrement); }
        for (option, n) in [("MAXVALUE", self.max), ("MINVALUE", self.min)] {
            if !(low..=high).contains(&n) { return Err(SequenceError::OutOfRange(option, n, ty)); }
        }
        if self.min >= self.max { return Err(SequenceError::Bounds(self.min, self.max)); }
        for (option, n) in [("START", self.start), ("RESTART", self.first)] {
            if n < self.min { return Err(SequenceError::Below(option, n, self.min)); }
            if n > self.max { return Err(SequenceError::Above(option, n, self.max)); }
        }
        if self.cache < 1 { return Err(SequenceError::Cache(self.cache)); }
        Ok(())
    }
}

#[derive(Clone)]
pub struct ColumnDefinition {
    pub id: i64,
    pub name: Vec<u8>,
    pub sql_type: Option<::sql_types::SqlType>,
    pub data_type: ColumnKind,
    pub size: u32,
    pub key_position: i64,
    pub nullable: bool,
    pub visible: bool,
    pub generated: bool,
    pub identity: Option<Box<Identity>>,
    /// SQL storage preference. None selects the declared type's default.
    pub storage_strategy: Option<StorageStrategy>,
    /// SQL compression preference persisted in pg_attribute.
    pub compression: Option<CompressionMethod>,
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

impl ColumnStorage {
    /// A new expression changes future writes only. The missing value for
    /// older tuples belongs to the generation that introduced the column.
    pub fn replace_default_expression(&mut self, expression: Option<Vec<u8>>) {
        self.has_current_default = expression.is_some();
        self.current_default_is_expression = expression.is_some();
        self.current_default = expression.unwrap_or_default();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompressionMethod {
    Pglz,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageStrategy {
    Plain,
    External,
    Extended,
    Main,
}

impl StorageStrategy {
    pub fn name(self) -> &'static str {
        match self {
            Self::Plain => "PLAIN",
            Self::External => "EXTERNAL",
            Self::Extended => "EXTENDED",
            Self::Main => "MAIN",
        }
    }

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
        self.sql_type = kind.declared_type(size);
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
            sql_type: data_type.declared_type(size),
            data_type,
            size,
            key_position,
            nullable,
            visible: true,
            generated: false,
            identity: None,
            storage_strategy: None,
            compression: None,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_legacy_rules_never_become_c_index_keys() {
        for rule in [45, 46, 224] {
            assert!(column_kind(22, rule) == ColumnKind::Other);
            assert!(column_kind(23, rule) == ColumnKind::Other);
        }
        assert!(column_kind(22, 63) == ColumnKind::Varbinary);
        assert!(!ColumnKind::Varchar(charset::TextCollation::C).supports_native_index_key());
        assert!(!ColumnKind::Varbinary.supports_native_index_key());
        assert!(ColumnKind::Signed(sql_types::IntegerWidth::I64).supports_native_index_key());
    }
}
