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

//! Stable identities for the built-in scalar subset shared with the catalog.

mod bytea;
pub use bytea::bytea_output;
mod assignment;
pub use assignment::{ArrayAxis, ArraySubscripts, AssignmentStep, PartialAssignment};
pub mod time;
pub mod interval;
pub mod integer;
use crate::SqlType;
use std::cmp::Ordering;

/// Inputs for RAISE NOTICE in a scalar PL/pgSQL body. Resolve settings at
/// execution time, including when the body belongs to a cached expression.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum NoticeArgument<T> {
    Input(T),
    Setting(String),
    // The descriptor is resolved anew when the routine is loaded.
    RowJson { input: T, #[serde(skip)] fields: Vec<(String, Oid)> },
}

pub const MAINTENANCE_SEARCH_PATH: &str = "pg_catalog, pg_temp";

/// PostgreSQL pg_trigger.tgenabled. The presence of an INSTEAD OF
/// descriptor determines routing even when this session skips the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerMode {
    Origin,
    Replica,
    Always,
    Disabled,
}

impl TriggerMode {
    pub fn code(self) -> &'static str {
        match self {
            Self::Origin => "O",
            Self::Replica => "R",
            Self::Always => "A",
            Self::Disabled => "D",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        [Self::Origin, Self::Replica, Self::Always, Self::Disabled]
            .into_iter().find(|mode| mode.code() == code)
    }

    pub fn enabled(self, replica: bool) -> bool {
        match self {
            Self::Origin => !replica,
            Self::Replica => replica,
            Self::Always => true,
            Self::Disabled => false,
        }
    }
}

pub mod builtins;
pub mod acl;
mod snapshot;
pub use snapshot::PgSnapshot;
mod tsvector;
mod search_config;
pub use search_config::SearchConfig;
pub use tsvector::{TsVector, VectorError};
mod hash;
pub use hash::{hash_bytes_extended, hash_int4, hash_integer_extended};

/// Encodings available for conversion from a UTF-8 database.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    SqlAscii = 0,
    EucJp = 1,
    EucKr = 3,
    Utf8 = 6,
    Latin1 = 8,
    Gb18030 = 39,
}

impl Encoding {
    pub fn parse(name: &str) -> Option<Self> {
        let normalized: String = name.bytes().filter(u8::is_ascii_alphanumeric)
            .map(|byte| char::from(byte.to_ascii_lowercase())).collect();
        match normalized.as_str() {
            "sqlascii" => Some(Self::SqlAscii),
            "eucjp" => Some(Self::EucJp),
            "euckr" => Some(Self::EucKr),
            "gb18030" => Some(Self::Gb18030),
            "utf8" | "unicode" => Some(Self::Utf8),
            "latin1" | "iso88591" => Some(Self::Latin1),
            _ => None,
        }
    }

    pub fn name_of(id: i64) -> &'static str {
        match id {
            0 => "SQL_ASCII",
            1 => "EUC_JP",
            3 => "EUC_KR",
            39 => "GB18030",
            6 => "UTF8",
            8 => "LATIN1",
            _ => "",
        }
    }
}

/// PostgreSQL date output style shared by stored definitions and diagnostics.
#[derive(Clone, Copy)]
pub enum DateStyle {
    Iso,
    German,
    Numeric { separator: char, day_first: bool },
}

impl DateStyle {
    pub fn parse(style: &str) -> Self {
        match style.split_once(", ") {
            Some(("German", _)) => Self::German,
            Some((format @ ("Postgres" | "SQL"), order)) => Self::Numeric {
                separator: if format == "SQL" { '/' } else { '-' },
                day_first: order == "DMY",
            },
            _ => Self::Iso,
        }
    }

    pub fn format(self, iso: String) -> String {
        let Some((year, rest)) = iso.split_once('-') else { return iso };
        let Some((month, day)) = rest.split_once('-') else { return iso };
        match self {
            Self::Iso => iso,
            Self::German => format!("{day}.{month}.{year}"),
            Self::Numeric { separator: sep, day_first: true } => format!("{day}{sep}{month}{sep}{year}"),
            Self::Numeric { separator: sep, day_first: false } => format!("{month}{sep}{day}{sep}{year}"),
        }
    }
}

mod date;
pub mod timestamp;
pub use date::Date;
mod date_input;
pub use date_input::{DateError, DateOrder, DateValue};

pub mod identifier;
pub mod record;
mod money;
pub mod mac;
mod point;
mod float;
pub use float::FloatText;
pub use point::{Circle, Geometry, Line, Point, PointError};
mod network;
pub use network::Network;
pub use money::Money;
pub mod routines;
pub mod polymorphic;

/// A catalog object number, interpreted within a catalog and database.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
pub struct Oid(pub u32);

impl Oid {
    pub const INVALID: Self = Self(0);
    pub const FIRST_USER: Self = Self(16384);
    pub const DEFAULT_COLLATION: Self = Self(100);
    pub const C_COLLATION: Self = Self(950);
    pub const POSIX_COLLATION: Self = Self(951);
    pub const UNICODE_FAST_COLLATION: Self = Self(6411);
}

impl From<Oid> for i64 {
    fn from(oid: Oid) -> Self { oid.0.into() }
}

impl TryFrom<i64> for Oid {
    type Error = std::num::TryFromIntError;
    fn try_from(raw: i64) -> Result<Self, Self::Error> { u32::try_from(raw).map(Self) }
}

impl std::fmt::Display for Oid {
    fn fmt(&self,f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { self.0.fmt(f) }
}

macro_rules! types {
    (@value catalog_only) => { false };
    (@value) => { true };
    ($($id:ident = $oid:literal, $name:literal, $len:expr $(, $storage:ident)?;)+) => {
        impl Oid {
            $(pub const $id: Self = Self($oid);)+
            pub const BUILTINS: &[Self] = &[$(Self::$id,)+];

            pub const fn is_builtin(self) -> bool {
                matches!(self, $(Self::$id)|+)
            }

            /// A pg_type entry can participate in overload resolution before
            /// there is a local representation for values of that type.
            pub const fn supports_value(self) -> bool {
                match self { $(Self::$id => types!(@value $($storage)?),)+ _ => false }
            }

            pub const fn as_builtin(self) -> Option<Self> {
                if self.is_builtin() { Some(self) } else { None }
            }

            /// Static pg_type metadata is available only for seeded types.
            pub const fn name(self) -> &'static str {
                match self { $(Self::$id => $name,)+ _ => "<unregistered>" }
            }

            pub const fn len_bytes(self) -> i16 {
                match self { $(Self::$id => $len,)+ _ => 0 }
            }
        }
    };
}

types! {
    BOOL = 16, "bool", 1;
    UUID = 2950, "uuid", 16;
    BYTEA = 17, "bytea", -1;
    CHAR = 18, "char", 1;
    NAME = 19, "name", 64;
    INT8 = 20, "int8", 8;
    INT2 = 21, "int2", 2;
    INT2_VECTOR = 22, "int2vector", -1;
    INT4 = 23, "int4", 4;
    REGPROC = 24, "regproc", 4;
    TEXT = 25, "text", -1;
    OID = 26, "oid", 4;
    TID = 27, "tid", 6;
    XID = 28, "xid", 4;
    PG_NDISTINCT = 3361, "pg_ndistinct", -1;
    PG_DEPENDENCIES = 3402, "pg_dependencies", -1;
    TXID_SNAPSHOT = 2970, "txid_snapshot", -1;
    PG_SNAPSHOT = 5038, "pg_snapshot", -1;
    CID = 29, "cid", 4;
    OID_VECTOR = 30, "oidvector", -1;
    TSVECTOR = 3614, "tsvector", -1;
    TSQUERY = 3615, "tsquery", -1;
    REGCONFIG = 3734, "regconfig", 4;
    JSONPATH = 4072, "jsonpath", -1;
    JSONPATH_ARRAY = 4073, "_jsonpath", -1;
    JSONB = 3802, "jsonb", -1;
    XML = 142, "xml", -1;
    JSON = 114, "json", -1;
    JSON_ARRAY = 199, "_json", -1;
    JSONB_ARRAY = 3807, "_jsonb", -1;
    PG_NODE_TREE = 194, "pg_node_tree", -1;
    TABLE_AM_HANDLER = 269, "table_am_handler", 4, catalog_only;
    INDEX_AM_HANDLER = 325, "index_am_handler", 4, catalog_only;
    POINT = 600, "point", 16;
    LINE = 628, "line", 24;
    LSEG = 601, "lseg", 32;
    PATH = 602, "path", -1;
    BOX = 603, "box", 32;
    POLYGON = 604, "polygon", -1;
    CIDR = 650, "cidr", -1;
    CIDR_ARRAY = 651, "_cidr", -1;
    FLOAT4 = 700, "float4", 4;
    FLOAT8 = 701, "float8", 8;
    UNKNOWN = 705, "unknown", -2;
    CIRCLE = 718, "circle", 24;
    MONEY = 790, "money", 8;
    BIT = 1560, "bit", -1;
    BIT_ARRAY = 1561, "_bit", -1;
    VARBIT_ARRAY = 1563, "_varbit", -1;
    VARBIT = 1562, "varbit", -1;
    MACADDR = 829, "macaddr", 6;
    MACADDR8 = 774, "macaddr8", 8;
    INET = 869, "inet", -1;
    BOOL_ARRAY = 1000, "_bool", -1;
    BYTEA_ARRAY = 1001, "_bytea", -1;
    CHAR_ARRAY = 1002, "_char", -1;
    NAME_ARRAY = 1003, "_name", -1;
    INT2_VECTOR_ARRAY = 1006, "_int2vector", -1;
    XID_ARRAY = 1011, "_xid", -1;
    OID_VECTOR_ARRAY = 1013, "_oidvector", -1;
    TIMESTAMPTZ_ARRAY = 1185, "_timestamptz", -1;
    INTERVAL_ARRAY = 1187, "_interval", -1;
    TIMESTAMP_ARRAY = 1115, "_timestamp", -1;
    DATE_ARRAY = 1182, "_date", -1;
    TIME_ARRAY = 1183, "_time", -1;
    INT2_ARRAY = 1005, "_int2", -1;
    INT4_ARRAY = 1007, "_int4", -1;
    TEXT_ARRAY = 1009, "_text", -1;
    POINT_ARRAY = 1017, "_point", -1;
    BOX_ARRAY = 1020, "_box", -1;
    BPCHAR_ARRAY = 1014, "_bpchar", -1;
    VARCHAR_ARRAY = 1015, "_varchar", -1;
    TID_ARRAY = 1010, "_tid", -1;
    INT8_ARRAY = 1016, "_int8", -1;
    UUID_ARRAY = 2951, "_uuid", -1;
    FLOAT4_ARRAY = 1021, "_float4", -1;
    FLOAT8_ARRAY = 1022, "_float8", -1;
    OID_ARRAY = 1028, "_oid", -1;
    ACLITEM = 1033, "aclitem", 16;
    ACLITEM_ARRAY = 1034, "_aclitem", -1;
    INET_ARRAY = 1041, "_inet", -1;
    BPCHAR = 1042, "bpchar", -1;
    VARCHAR = 1043, "varchar", -1;
    DATE = 1082, "date", 4;
    TIME = 1083, "time", 8;
    TIMESTAMP = 1114, "timestamp", 8;
    TIMESTAMPTZ = 1184, "timestamptz", 8;
    INTERVAL = 1186, "interval", 16;
    TIME_WITH_TIME_ZONE = 1266, "timetz", 12;
    NUMERIC_ARRAY = 1231, "_numeric", -1;
    NUMERIC = 1700, "numeric", -1;
    REFCURSOR = 1790, "refcursor", -1;
    REGPROCEDURE = 2202, "regprocedure", 4;
    REGOPER = 2203, "regoper", 4;
    REGCOLLATION = 4191, "regcollation", 4;
    REGDATABASE = 6490, "regdatabase", 4;
    REGDICTIONARY = 3769, "regdictionary", 4;
    REGOPERATOR = 2204, "regoperator", 4;
    REGCLASS = 2205, "regclass", 4;
    REGTYPE = 2206, "regtype", 4;
    REGCLASS_ARRAY = 2210, "_regclass", -1;
    REGPROC_ARRAY = 1008, "_regproc", -1;
    REGPROCEDURE_ARRAY = 2207, "_regprocedure", -1;
    REGOPER_ARRAY = 2208, "_regoper", -1;
    REGOPERATOR_ARRAY = 2209, "_regoperator", -1;
    REGNAMESPACE_ARRAY = 4090, "_regnamespace", -1;
    REGROLE_ARRAY = 4097, "_regrole", -1;
    REGCONFIG_ARRAY = 3735, "_regconfig", -1;
    REGDICTIONARY_ARRAY = 3770, "_regdictionary", -1;
    REGCOLLATION_ARRAY = 4192, "_regcollation", -1;
    REGDATABASE_ARRAY = 6491, "_regdatabase", -1;
    TIMETZ_ARRAY = 1270, "_timetz", -1;
    REGTYPE_ARRAY = 2211, "_regtype", -1;
    RECORD = 2249, "record", -1, catalog_only;
    CSTRING = 2275, "cstring", -2;
    ANY = 2276, "any", 4;
    ANYARRAY = 2277, "anyarray", -1;
    VOID = 2278, "void", 4;
    TRIGGER = 2279, "trigger", 4;
    LANGUAGE_HANDLER = 2280, "language_handler", 4, catalog_only;
    INTERNAL = 2281, "internal", size_of::<usize>() as i16, catalog_only;
    ANYELEMENT = 2283, "anyelement", 4;
    RECORD_ARRAY = 2287, "_record", -1;
    ANYNONARRAY = 2776, "anynonarray", 4;
    PG_LSN = 3220, "pg_lsn", 8;
    ANYENUM = 3500, "anyenum", 4;
    INT4_RANGE = 3904, "int4range", -1;
    INT4_RANGE_ARRAY = 3905, "_int4range", -1;
    INT4_MULTIRANGE = 4451, "int4multirange", -1;
    INT4_MULTIRANGE_ARRAY = 6150, "_int4multirange", -1;
    NUM_RANGE = 3906, "numrange", -1;
    NUM_RANGE_ARRAY = 3907, "_numrange", -1;
    NUM_MULTIRANGE = 4532, "nummultirange", -1;
    NUM_MULTIRANGE_ARRAY = 6151, "_nummultirange", -1;
    TS_RANGE = 3908, "tsrange", -1;
    TS_RANGE_ARRAY = 3909, "_tsrange", -1;
    TS_MULTIRANGE = 4533, "tsmultirange", -1;
    TS_MULTIRANGE_ARRAY = 6152, "_tsmultirange", -1;
    TSTZ_RANGE = 3910, "tstzrange", -1;
    TSTZ_RANGE_ARRAY = 3911, "_tstzrange", -1;
    TSTZ_MULTIRANGE = 4534, "tstzmultirange", -1;
    TSTZ_MULTIRANGE_ARRAY = 6153, "_tstzmultirange", -1;
    DATE_RANGE = 3912, "daterange", -1;
    DATE_RANGE_ARRAY = 3913, "_daterange", -1;
    DATE_MULTIRANGE = 4535, "datemultirange", -1;
    DATE_MULTIRANGE_ARRAY = 6155, "_datemultirange", -1;
    INT8_RANGE = 3926, "int8range", -1;
    INT8_RANGE_ARRAY = 3927, "_int8range", -1;
    INT8_MULTIRANGE = 4536, "int8multirange", -1;
    INT8_MULTIRANGE_ARRAY = 6157, "_int8multirange", -1;
    ANY_RANGE = 3831, "anyrange", -1;
    REGNAMESPACE = 4089, "regnamespace", 4;
    REGROLE = 4096, "regrole", 4;
    ANY_MULTIRANGE = 4537, "anymultirange", -1;
    OID8 = 6437, "oid8", 8;
    XID8 = 5069, "xid8", 8;
    ANYCOMPATIBLE = 5077, "anycompatible", 4;
    ANYCOMPATIBLEARRAY = 5078, "anycompatiblearray", -1;
    ANYCOMPATIBLENONARRAY = 5079, "anycompatiblenonarray", 4;
    ANYCOMPATIBLEMULTIRANGE = 4538, "anycompatiblemultirange", -1;
    ANYCOMPATIBLERANGE = 5080, "anycompatiblerange", -1;
}

/// The signed scalar carrier preserves unsigned WAL order by flipping the high bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lsn(pub u64);

impl Lsn {
    pub fn parse(text: &str) -> Option<Self> {
        fn half(raw: &str) -> Option<u64> {
            if !(1..=8).contains(&raw.len()) || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            u64::from_str_radix(raw, 16).ok()
        }
        let (high, low) = text.split_once('/')?;
        Some(Self(half(high)? << 32 | half(low)?))
    }

    pub fn packed(self) -> i64 {
        integer::pack_unsigned(self.0)
    }

    pub fn unpack(value: i64) -> Self {
        Self(integer::unpack_unsigned(value))
    }
}

impl std::fmt::Display for Lsn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:X}/{:08X}", self.0 >> 32, self.0 as u32)
    }
}

pub use uuid::Uuid;

/// PostgreSQL accepts paired braces and optional hyphens after any
/// group of four hexadecimal digits, excluding the last group.
pub fn parse_uuid(input: &[u8]) -> Option<Uuid> {
    let mut input = match input {
        [b'{', inner @ .., b'}'] => inner,
        _ => input,
    };
    let mut digits = [0; 32];
    for (i, group) in digits.chunks_exact_mut(4).enumerate() {
        if i > 0 {
            input = input.strip_prefix(b"-").unwrap_or(input);
        }
        let (four, rest) = input.split_at_checked(4)?;
        group.copy_from_slice(four);
        input = rest;
    }
    if !input.is_empty() {
        return None;
    }
    Uuid::try_parse_ascii(&digits).ok()
}

/// PostgreSQL's tid has a 32-bit block number and a 16-bit offset.
/// Its scalar slot keeps the two fields in block-major order.
#[derive(Clone, Copy, Debug)]
pub struct TupleId {
    block: u32,
    offset: u16,
}

impl TupleId {
    pub fn parse(text: &str) -> Option<Self> {
        let (block, offset) = text.trim().strip_prefix('(')?.strip_suffix(')')?.split_once(',')?;
        let block = block.trim_start().parse::<i64>().ok()?;
        let offset = offset.trim_start().parse::<u16>().ok()?;
        if !(i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&block) {
            return None;
        }
        Some(Self { block: block as u32, offset })
    }

    pub fn block(self) -> u32 {
        self.block
    }

    pub fn offset(self) -> u16 {
        self.offset
    }

    pub fn packed(self) -> i64 {
        (i64::from(self.block) << 16) | i64::from(self.offset)
    }

    pub fn unpack(value: i64) -> Option<Self> {
        Some(Self { block: (value >> 16).try_into().ok()?, offset: value as u16 })
    }
}

impl std::fmt::Display for TupleId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "({},{})", self.block, self.offset)
    }
}
/// Seed and bind the same bytewise collations (OID, name and provider).
pub const COLLATIONS: &[(Oid, &str, &str)] = &[
    (Oid(100), "default", "d"),
    (Oid(950), "C", "c"),
    (Oid::POSIX_COLLATION, "POSIX", "c"),
    (Oid::UNICODE_FAST_COLLATION, "pg_unicode_fast", "b"),
];

/// PostgreSQL's internal "char" accepts a three-digit octal escape or
/// the first byte of the input, even when that splits a UTF-8 character.
pub fn parse_char(input: &[u8]) -> u8 {
    match input {
        [b'\\', high, middle, low] if input[1..].iter().all(|digit| matches!(digit, b'0'..=b'7')) => {
            ((high - b'0') << 6) | ((middle - b'0') << 3) | (low - b'0')
        }
        [first, ..] => *first,
        [] => 0,
    }
}

pub fn write_char(out: &mut impl std::fmt::Write, byte: u8) -> std::fmt::Result {
    match byte {
        0 => Ok(()),
        1..=127 => out.write_char(char::from(byte)),
        _ => write!(out, "\\{byte:03o}"),
    }
}

/// Standard boolean type output used by COPY, arrays and concatenation.
pub const fn boolean_output(value: bool) -> &'static str {
    if value { "t" } else { "f" }
}

/// Accept unambiguous PostgreSQL boolean input prefixes.
pub fn parse_boolean(input: &str) -> Option<bool> {
    let s = input.trim_ascii().to_ascii_lowercase();
    match s.as_str() {
        "" | "o" => None,
        "1" => Some(true),
        "0" => Some(false),
        _ if ["true", "yes", "on"].iter().any(|v| v.starts_with(&s)) => Some(true),
        _ if ["false", "no", "off"].iter().any(|v| v.starts_with(&s)) => Some(false),
        _ => None,
    }
}

impl Oid {
    /// Dates and timestamps use integer days or microseconds in bound literals.
    pub const fn is_calendar_scalar(self) -> bool {
        matches!(self, Self::DATE | Self::TIMESTAMP | Self::TIMESTAMPTZ)
    }

    pub const fn is_calendar_array(self) -> bool {
        matches!(self, Self::DATE_ARRAY | Self::TIMESTAMP_ARRAY | Self::TIMESTAMPTZ_ARRAY)
    }

    pub fn array_type(self) -> Option<Self> {
        Self::BUILTINS.iter().copied().find(|ty| {
            !matches!(*ty, Self::INT2_VECTOR | Self::OID_VECTOR) && ty.array_element() == Some(self)
        })
    }

    pub fn alignment(self) -> &'static str {
        match self {
            Self::NAME | Self::UUID | Self::CSTRING | Self::UNKNOWN => "c",
            Self::TID => "s",
            Self::MACADDR8 => "i",
            Self::INTERVAL | Self::TIME_WITH_TIME_ZONE | Self::RECORD | Self::ACLITEM
            | Self::POINT | Self::LINE | Self::LSEG | Self::BOX | Self::PATH | Self::POLYGON
            | Self::CIRCLE | Self::PG_SNAPSHOT | Self::TXID_SNAPSHOT | Self::ANYARRAY
            | Self::ANYCOMPATIBLEARRAY | Self::ANY_RANGE | Self::ANY_MULTIRANGE
            | Self::ANYCOMPATIBLERANGE => "d",
            // PostgreSQL arrays have at least integer alignment.
            _ if self.array_element().is_some_and(|element| element.alignment() == "d") => "d",
            _ => match self.len_bytes() {
                1 => "c",
                2 => "s",
                8 => "d",
                _ => "i",
            },
        }
    }

    pub fn storage(self) -> &'static str {
        match self {
            Self::NUMERIC | Self::INET | Self::CIDR => "m",
            Self::INT2_VECTOR | Self::OID_VECTOR | Self::TSQUERY => "p",
            _ if self.len_bytes() == -1 => "x",
            _ => "p",
        }
    }

    pub const fn type_kind(self) -> &'static str {
        match self {
            Self::INT4_RANGE | Self::NUM_RANGE | Self::TS_RANGE | Self::TSTZ_RANGE | Self::DATE_RANGE | Self::INT8_RANGE => "r",
            Self::INT4_MULTIRANGE | Self::NUM_MULTIRANGE | Self::TS_MULTIRANGE | Self::TSTZ_MULTIRANGE | Self::DATE_MULTIRANGE | Self::INT8_MULTIRANGE => "m",
            _ if self.pseudo() => "p",
            _ => "b",
        }
    }

    pub const fn pseudo(self) -> bool {
        matches!(
            self,
            Self::UNKNOWN
                | Self::CSTRING
                | Self::ANY
                | Self::ANYARRAY
                | Self::RECORD
                | Self::RECORD_ARRAY
                | Self::VOID
                | Self::TRIGGER
                | Self::ANYELEMENT
                | Self::ANYNONARRAY
                | Self::ANYENUM
                | Self::ANYCOMPATIBLE
                | Self::ANYCOMPATIBLEARRAY
                | Self::ANYCOMPATIBLENONARRAY
                | Self::ANYCOMPATIBLEMULTIRANGE
                | Self::ANYCOMPATIBLERANGE
                | Self::TABLE_AM_HANDLER
                | Self::INDEX_AM_HANDLER
                | Self::LANGUAGE_HANDLER
                | Self::INTERNAL
                | Self::ANY_RANGE
                | Self::ANY_MULTIRANGE
        )
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::ANY => "\"any\"",
            Self::BOOL => "boolean",
            Self::CHAR => "\"char\"",
            Self::INT2 => "smallint",
            Self::INT4 => "integer",
            Self::INT8 => "bigint",
            Self::INT2_VECTOR_ARRAY => "int2vector[]",
            Self::RECORD_ARRAY => "record[]",
            Self::JSON_ARRAY => "json[]",
            Self::JSONB_ARRAY => "jsonb[]",
            Self::JSONPATH_ARRAY => "jsonpath[]",
            Self::XID_ARRAY => "xid[]",
            Self::OID_VECTOR_ARRAY => "oidvector[]",
            Self::TIMESTAMPTZ_ARRAY => "timestamp with time zone[]",
            Self::INTERVAL_ARRAY => "interval[]",
            Self::TIMESTAMP_ARRAY => "timestamp without time zone[]",
            Self::DATE_ARRAY => "date[]",
            Self::TIME_ARRAY => "time without time zone[]",
            Self::INT2_ARRAY => "smallint[]",
            Self::BOOL_ARRAY => "boolean[]",
            Self::BYTEA_ARRAY => "bytea[]",
            Self::NUMERIC_ARRAY => "numeric[]",
            Self::BIT_ARRAY => "bit[]",
            Self::VARBIT_ARRAY => "bit varying[]",
            Self::OID_ARRAY => "oid[]",
            Self::REGCLASS_ARRAY => "regclass[]",
            Self::REGPROC_ARRAY => "regproc[]",
            Self::REGPROCEDURE_ARRAY => "regprocedure[]",
            Self::REGOPER_ARRAY => "regoper[]",
            Self::REGOPERATOR_ARRAY => "regoperator[]",
            Self::REGNAMESPACE_ARRAY => "regnamespace[]",
            Self::REGROLE_ARRAY => "regrole[]",
            Self::REGCONFIG_ARRAY => "regconfig[]",
            Self::REGDICTIONARY_ARRAY => "regdictionary[]",
            Self::REGCOLLATION_ARRAY => "regcollation[]",
            Self::REGDATABASE_ARRAY => "regdatabase[]",
            Self::TIMETZ_ARRAY => "time with time zone[]",
            Self::INT4_RANGE_ARRAY => "int4range[]",
            Self::REGTYPE_ARRAY => "regtype[]",
            Self::CHAR_ARRAY => "\"char\"[]",
            Self::INT4_ARRAY => "integer[]",
            Self::INT8_ARRAY => "bigint[]",
            Self::TID_ARRAY => "tid[]",
            Self::UUID_ARRAY => "uuid[]",
            Self::TIME => "time without time zone",
            Self::TIME_WITH_TIME_ZONE => "time with time zone",
            Self::INET_ARRAY => "inet[]",
            Self::CIDR_ARRAY => "cidr[]",
            Self::FLOAT4_ARRAY => "real[]",
            Self::FLOAT8_ARRAY => "double precision[]",
            Self::POINT_ARRAY => "point[]",
            Self::BOX_ARRAY => "box[]",
            Self::TEXT_ARRAY => "text[]",
            Self::BPCHAR_ARRAY => "character[]",
            Self::VARCHAR_ARRAY => "character varying[]",
            Self::NAME_ARRAY => "name[]",
            Self::ACLITEM_ARRAY => "aclitem[]",
            Self::TIMESTAMP => "timestamp without time zone",
            Self::TIMESTAMPTZ => "timestamp with time zone",
            Self::FLOAT4 => "real",
            Self::FLOAT8 => "double precision",
            Self::VARCHAR => "character varying",
            Self::VARBIT => "bit varying",
            Self::BPCHAR => "character",
            _ => self.name(),
        }
    }

    pub const fn is_reg_type(self) -> bool {
        matches!(self, Self::REGCLASS | Self::REGTYPE | Self::REGPROC | Self::REGPROCEDURE
            | Self::REGOPER | Self::REGOPERATOR | Self::REGNAMESPACE | Self::REGROLE
            | Self::REGCONFIG | Self::REGDICTIONARY | Self::REGCOLLATION | Self::REGDATABASE)
    }

    pub const fn category(self) -> &'static str {
        match self {
            Self::UNKNOWN => "X",
            _ if self.pseudo() => "P",
            Self::CIRCLE | Self::POINT | Self::LINE | Self::LSEG | Self::PATH | Self::BOX | Self::POLYGON => "G",
            _ if self.range_family().is_some() => "R",
            _ if matches!(self.array_element(), Some(oid) if oid.range_family().is_some()) => "A",
            Self::INTERVAL => "T",
            Self::INET | Self::CIDR => "I",
            Self::TIME | Self::TIME_WITH_TIME_ZONE | Self::DATE | Self::TIMESTAMP | Self::TIMESTAMPTZ => "D",
            Self::BOOL => "B",
            Self::REFCURSOR => "U",
            Self::PG_NDISTINCT | Self::PG_DEPENDENCIES => "Z",
            Self::TXID_SNAPSHOT | Self::PG_SNAPSHOT | Self::MACADDR | Self::MACADDR8 | Self::UUID | Self::TSVECTOR | Self::TSQUERY | Self::JSONPATH | Self::JSONB | Self::JSON | Self::ACLITEM | Self::BYTEA | Self::TID | Self::XID | Self::XID8 | Self::PG_LSN | Self::CID => "U",
            Self::CHAR | Self::PG_NODE_TREE => "Z",
            Self::BIT | Self::VARBIT => "V",
            Self::NAME | Self::TEXT | Self::BPCHAR | Self::VARCHAR => "S",
            Self::INT2_VECTOR
            | Self::OID_VECTOR
            | Self::BIT_ARRAY | Self::VARBIT_ARRAY
            | Self::INET_ARRAY | Self::CIDR_ARRAY | Self::INT4_ARRAY | Self::INT8_ARRAY | Self::UUID_ARRAY | Self::FLOAT4_ARRAY | Self::FLOAT8_ARRAY
            | Self::INT2_VECTOR_ARRAY
            | Self::XID_ARRAY
            | Self::OID_VECTOR_ARRAY
            | Self::TIMESTAMPTZ_ARRAY | Self::INTERVAL_ARRAY | Self::TIMESTAMP_ARRAY
            | Self::DATE_ARRAY | Self::TIME_ARRAY | Self::TIMETZ_ARRAY
            | Self::REGPROC_ARRAY | Self::REGPROCEDURE_ARRAY | Self::REGOPER_ARRAY | Self::REGOPERATOR_ARRAY | Self::REGNAMESPACE_ARRAY | Self::REGROLE_ARRAY | Self::REGCONFIG_ARRAY | Self::REGDICTIONARY_ARRAY | Self::REGCOLLATION_ARRAY | Self::REGDATABASE_ARRAY
            | Self::INT2_ARRAY
            | Self::BOOL_ARRAY | Self::BYTEA_ARRAY | Self::NUMERIC_ARRAY | Self::OID_ARRAY | Self::REGCLASS_ARRAY | Self::REGTYPE_ARRAY
            | Self::POINT_ARRAY | Self::BOX_ARRAY | Self::CHAR_ARRAY
            | Self::BPCHAR_ARRAY | Self::VARCHAR_ARRAY | Self::TEXT_ARRAY | Self::TID_ARRAY | Self::NAME_ARRAY | Self::ACLITEM_ARRAY => "A",
            _ if self.is_builtin() => "N",
            _ => "U",
        }
    }

    pub const fn preferred(self) -> bool {
        matches!(
            self,
            Self::BOOL
                | Self::VARBIT
                | Self::TEXT
                | Self::OID
                | Self::INET
                | Self::FLOAT8
                | Self::TIMESTAMPTZ
                | Self::INTERVAL
        )
    }

    /// Catalog defaults are applied only when binding an unmodified name.
    pub const fn default_collation(self) -> Oid {
        match self {
            Self::NAME | Self::NAME_ARRAY => Oid::C_COLLATION,
            Self::TEXT | Self::VARCHAR | Self::BPCHAR | Self::PG_NODE_TREE | Self::BPCHAR_ARRAY | Self::VARCHAR_ARRAY | Self::TEXT_ARRAY => Oid::DEFAULT_COLLATION,
            _ => Oid::INVALID,
        }
    }

    /// For known built-in constants. Resolve external OIDs through the
    /// catalog or SqlType::from_catalog before constructing a type.
    pub const fn sql_type(self) -> SqlType {
        assert!(self.is_builtin(), "expected a built-in type OID");
        SqlType::unmodified(self)
    }
}

macro_rules! comparisons {
    ($($kind:ident, $symbol:literal, $test:ident;)+) => {
        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize)]
        pub enum Comparison { $($kind,)+ NullSafeEq }
        impl Comparison {
            pub const STANDARD: &[Self] = &[$(Self::$kind,)+];
            pub fn test(self, ordering: Ordering) -> bool {
                match self { $(Self::$kind => ordering.$test(),)+ Self::NullSafeEq => ordering.is_eq() }
            }
            pub const fn symbol(self) -> &'static str {
                match self { $(Self::$kind => $symbol,)+ Self::NullSafeEq => "<=>" }
            }
        }
    }
}
comparisons! {
    Eq, "=", is_eq;
    Ne, "<>", is_ne;
    Lt, "<", is_lt;
    Le, "<=", is_le;
    Gt, ">", is_gt;
    Ge, ">=", is_ge;
}

pub mod range;
mod exclusion;
pub use exclusion::{ExclusionOps, ExclusionOperator};
pub use range::{Int4Range, Int4RangeError, make_integer_range, range_bounds};
mod array;
pub use array::{Array, ArrayInputError, VisitError, ArrayDimension, decode_text_array, encode_text_array};
