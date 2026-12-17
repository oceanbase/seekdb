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

use crate::SqlType;
use std::cmp::Ordering;

pub mod builtins;
pub mod acl;
mod snapshot;
pub use snapshot::PgSnapshot;
mod hash;
pub use hash::hash_bytes_extended;

/// Encodings available for conversion from a UTF-8 database.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    SqlAscii = 0,
    Utf8 = 6,
    Latin1 = 8,
}

impl Encoding {
    pub fn parse(name: &str) -> Option<Self> {
        let normalized: String = name.bytes().filter(u8::is_ascii_alphanumeric)
            .map(|byte| char::from(byte.to_ascii_lowercase())).collect();
        match normalized.as_str() {
            "sqlascii" => Some(Self::SqlAscii),
            "utf8" | "unicode" => Some(Self::Utf8),
            "latin1" | "iso88591" => Some(Self::Latin1),
            _ => None,
        }
    }

    pub fn name_of(id: i64) -> &'static str {
        match id {
            0 => "SQL_ASCII",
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

pub mod identifier;
pub mod record;
mod money;
mod point;
mod float;
pub use float::FloatText;
pub use point::{Geometry, Point, PointError};
mod network;
pub use network::Network;
pub use money::Money;
pub mod routines;

/// A catalog object number, interpreted within a catalog and database.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
pub struct Oid(pub u32);

impl Oid {
    pub const INVALID: Self = Self(0);
    pub const FIRST_USER: Self = Self(16384);
    pub const DEFAULT_COLLATION: Self = Self(100);
    pub const C_COLLATION: Self = Self(950);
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
    PG_SNAPSHOT = 5038, "pg_snapshot", -1;
    XID8 = 5069, "xid8", 8;
    CID = 29, "cid", 4;
    OID_VECTOR = 30, "oidvector", -1;
    JSONB = 3802, "jsonb", -1;
    JSON = 114, "json", -1;
    PG_NODE_TREE = 194, "pg_node_tree", -1;
    TABLE_AM_HANDLER = 269, "table_am_handler", 4, catalog_only;
    INDEX_AM_HANDLER = 325, "index_am_handler", 4, catalog_only;
    POINT = 600, "point", 16;
    LSEG = 601, "lseg", 32;
    PATH = 602, "path", -1;
    BOX = 603, "box", 32;
    POLYGON = 604, "polygon", -1;
    CIDR = 650, "cidr", -1;
    CIDR_ARRAY = 651, "_cidr", -1;
    FLOAT4 = 700, "float4", 4;
    FLOAT8 = 701, "float8", 8;
    UNKNOWN = 705, "unknown", -2;
    CIRCLE = 718, "circle", 24, catalog_only;
    MONEY = 790, "money", 8;
    INET = 869, "inet", -1;
    CHAR_ARRAY = 1002, "_char", -1;
    NAME_ARRAY = 1003, "_name", -1;
    ACLITEM = 1033, "aclitem", 16;
    ACLITEM_ARRAY = 1034, "_aclitem", -1;
    RECORD = 2249, "record", -1;
    VOID = 2278, "void", 4;
    TRIGGER = 2279, "trigger", 4;
    ANYELEMENT = 2283, "anyelement", 4;
    ANYNONARRAY = 2776, "anynonarray", 4;
    ANYCOMPATIBLE = 5077, "anycompatible", 4;
    ANYCOMPATIBLEARRAY = 5078, "anycompatiblearray", -1;
    CSTRING = 2275, "cstring", -2;
    ANYARRAY = 2277, "anyarray", -1;
    INT4_ARRAY = 1007, "_int4", -1;
    INT8_ARRAY = 1016, "_int8", -1;
    UUID_ARRAY = 2951, "_uuid", -1;
    FLOAT4_ARRAY = 1021, "_float4", -1;
    FLOAT8_ARRAY = 1022, "_float8", -1;
    TEXT_ARRAY = 1009, "_text", -1;
    TID_ARRAY = 1010, "_tid", -1;
    BPCHAR = 1042, "bpchar", -1;
    VARCHAR = 1043, "varchar", -1;
    DATE = 1082, "date", 4;
    TIME = 1083, "time", 8, catalog_only;
    TIMESTAMP = 1114, "timestamp", 8;
    TIMESTAMPTZ = 1184, "timestamptz", 8;
    INTERVAL = 1186, "interval", 16;
    TIME_WITH_TIME_ZONE = 1266, "timetz", 12, catalog_only;
    NUMERIC = 1700, "numeric", -1;
    REGPROCEDURE = 2202, "regprocedure", 4;
    REGOPERATOR = 2204, "regoperator", 4;
    REGCLASS = 2205, "regclass", 4;
    REGTYPE = 2206, "regtype", 4;
    REGCLASS_ARRAY = 2210, "_regclass", -1;
    RECORD = 2249, "record", -1, catalog_only;
    CSTRING = 2275, "cstring", -2;
    ANY = 2276, "any", 4;
    ANYARRAY = 2277, "anyarray", -1;
    VOID = 2278, "void", 4;
    TRIGGER = 2279, "trigger", 4;
    LANGUAGE_HANDLER = 2280, "language_handler", 4, catalog_only;
    INTERNAL = 2281, "internal", size_of::<usize>() as i16, catalog_only;
    ANYELEMENT = 2283, "anyelement", 4;
    ANYNONARRAY = 2776, "anynonarray", 4;
    PG_LSN = 3220, "pg_lsn", 8;
    ANYENUM = 3500, "anyenum", 4;
    JSONB = 3802, "jsonb", -1, catalog_only;
    ANY_RANGE = 3831, "anyrange", -1, catalog_only;
    REGNAMESPACE = 4089, "regnamespace", 4;
    REGROLE = 4096, "regrole", 4;
    ANY_MULTIRANGE = 4537, "anymultirange", -1, catalog_only;
    XID8 = 5069, "xid8", 8;
    ANYCOMPATIBLE = 5077, "anycompatible", 4;
    ANYCOMPATIBLEARRAY = 5078, "anycompatiblearray", -1;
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
        self.0 as i64 ^ i64::MIN
    }

    pub fn unpack(value: i64) -> Self {
        Self((value ^ i64::MIN) as u64)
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
    (Oid(951), "POSIX", "c"),
];

/// Accept unambiguous PostgreSQL boolean input prefixes.
pub fn parse_boolean(input: &str) -> Option<bool> {
    let s = input.trim().to_ascii_lowercase();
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
    pub fn array_type(self) -> Option<Self> {
        Self::BUILTINS.iter().copied().find(|ty| {
            !matches!(*ty, Self::INT2_VECTOR | Self::OID_VECTOR) && ty.array_element() == Some(self)
        })
    }

    pub fn storage(self) -> &'static str {
        match self {
            Self::NUMERIC | Self::INET | Self::CIDR => "m",
            Self::INT2_VECTOR | Self::OID_VECTOR => "p",
            _ if self.len_bytes() == -1 => "x",
            _ => "p",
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
                | Self::VOID
                | Self::TRIGGER
                | Self::ANYELEMENT
                | Self::ANYNONARRAY
                | Self::ANYCOMPATIBLE
                | Self::ANYCOMPATIBLEARRAY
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
            Self::INT2_ARRAY => "smallint[]",
            Self::OID_ARRAY => "oid[]",
            Self::REGCLASS_ARRAY => "regclass[]",
            Self::CHAR_ARRAY => "\"char\"[]",
            Self::INT4_ARRAY => "integer[]",
            Self::INT8_ARRAY => "bigint[]",
            Self::TID_ARRAY => "tid[]",
            Self::UUID_ARRAY => "uuid[]",
            Self::INET_ARRAY => "inet[]",
            Self::CIDR_ARRAY => "cidr[]",
            Self::FLOAT4_ARRAY => "real[]",
            Self::FLOAT8_ARRAY => "double precision[]",
            Self::TEXT_ARRAY => "text[]",
            Self::NAME_ARRAY => "name[]",
            Self::ACLITEM_ARRAY => "aclitem[]",
            Self::TIMESTAMP => "timestamp without time zone",
            Self::TIMESTAMPTZ => "timestamp with time zone",
            Self::FLOAT4 => "real",
            Self::FLOAT8 => "double precision",
            Self::VARCHAR => "character varying",
            Self::BPCHAR => "character",
            _ => self.name(),
        }
    }

    pub const fn category(self) -> &'static str {
        match self {
            Self::CSTRING | Self::ANY | Self::ANYARRAY | Self::RECORD | Self::VOID | Self::TRIGGER | Self::ANYELEMENT | Self::ANYNONARRAY | Self::ANYCOMPATIBLE | Self::ANYCOMPATIBLEARRAY => "P",
            Self::POINT | Self::LSEG | Self::PATH | Self::BOX | Self::POLYGON => "G",
            Self::INTERVAL => "T",
            Self::INET | Self::CIDR => "I",
            Self::TIME | Self::TIME_WITH_TIME_ZONE | Self::DATE | Self::TIMESTAMP | Self::TIMESTAMPTZ => "D",
            Self::BOOL => "B",
            Self::PG_SNAPSHOT | Self::UUID | Self::JSONB | Self::JSON | Self::ACLITEM | Self::BYTEA | Self::TID | Self::XID | Self::XID8 | Self::CID => "U",
            Self::CHAR | Self::PG_NODE_TREE => "Z",
            Self::NAME | Self::TEXT | Self::BPCHAR | Self::VARCHAR => "S",
            Self::INT2_VECTOR
            | Self::OID_VECTOR
            | Self::INET_ARRAY | Self::CIDR_ARRAY | Self::INT4_ARRAY | Self::INT8_ARRAY | Self::UUID_ARRAY | Self::FLOAT4_ARRAY | Self::FLOAT8_ARRAY
            | Self::INT2_ARRAY
            | Self::OID_ARRAY
            | Self::CHAR_ARRAY
            | Self::TEXT_ARRAY | Self::NAME_ARRAY | Self::ACLITEM_ARRAY => "A",
            _ if self.is_builtin() => "N",
            _ => "U",
        }
    }

    pub const fn preferred(self) -> bool {
        matches!(
            self,
            Self::BOOL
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
            Self::TEXT | Self::VARCHAR | Self::BPCHAR | Self::PG_NODE_TREE | Self::TEXT_ARRAY => Oid::DEFAULT_COLLATION,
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

pub struct Operator {
    pub operands: [Oid; 2],
    pub operation: Comparison,
    pub oid: Oid,
    pub proc_oid: Oid,
    pub function: &'static str,
}

// OIDs from the reference server. Bind the comparison kind explicitly to
// avoid relying on the order of numeric OIDs (notably gt versus le).
macro_rules! operators {
    ($($left:ident, $right:ident: $($kind:ident($op:literal, $proc:literal, $name:ident)),+;)+) => {
        pub const OPERATORS: &[Operator] = &[$($(Operator {
            operands: [Oid::$left, Oid::$right], operation: Comparison::$kind, oid: Oid($op),
            proc_oid: Oid($proc), function: stringify!($name),
        },)+)+];

        /// Only the implementing procedure selects the comparison instruction.
        /// The operator OID identifies the syntax entry, not the executable.
        pub fn comparison_function(procedure: Oid) -> Option<([Oid; 2], Comparison)> {
            match procedure {
                $($(Oid($proc) => Some(([Oid::$left, Oid::$right], Comparison::$kind)),)+)+
                _ => None,
            }
        }
    };
}
operators! {
    DATE, DATE: Eq(1093,1086,date_eq), Ne(1094,1091,date_ne), Lt(1095,1087,date_lt), Le(1096,1088,date_le), Gt(1097,1089,date_gt), Ge(1098,1090,date_ge);
    TIMESTAMPTZ, TIMESTAMPTZ: Eq(1320,1152,timestamptz_eq), Ne(1321,1153,timestamptz_ne), Lt(1322,1154,timestamptz_lt), Le(1323,1155,timestamptz_le), Gt(1324,1157,timestamptz_gt), Ge(1325,1156,timestamptz_ge);
    TIMESTAMP, TIMESTAMP: Eq(2060,2052,timestamp_eq), Ne(2061,2053,timestamp_ne), Lt(2062,2054,timestamp_lt), Le(2063,2055,timestamp_le), Gt(2064,2057,timestamp_gt), Ge(2065,2056,timestamp_ge);
    ANYARRAY, ANYARRAY: Eq(1070,744,array_eq), Ne(1071,390,array_ne), Lt(1072,391,array_lt), Le(1074,393,array_le), Gt(1073,392,array_gt), Ge(1075,396,array_ge);
    FLOAT4, FLOAT4: Eq(620,287,float4eq), Ne(621,288,float4ne), Lt(622,289,float4lt), Gt(623,291,float4gt), Le(624,290,float4le), Ge(625,292,float4ge);
    FLOAT8, FLOAT8: Eq(670,293,float8eq), Ne(671,294,float8ne), Lt(672,295,float8lt), Le(673,296,float8le), Gt(674,297,float8gt), Ge(675,298,float8ge);
    FLOAT4, FLOAT8: Eq(1120,299,float48eq), Ne(1121,300,float48ne), Lt(1122,301,float48lt), Gt(1123,303,float48gt), Le(1124,302,float48le), Ge(1125,304,float48ge);
    FLOAT8, FLOAT4: Eq(1130,305,float84eq), Ne(1131,306,float84ne), Lt(1132,307,float84lt), Gt(1133,309,float84gt), Le(1134,308,float84le), Ge(1135,310,float84ge);
    NUMERIC, NUMERIC: Eq(1752,1718,numeric_eq), Ne(1753,1719,numeric_ne), Lt(1754,1722,numeric_lt), Le(1755,1723,numeric_le), Gt(1756,1720,numeric_gt), Ge(1757,1721,numeric_ge);
    BOOL, BOOL: Eq(91,60,booleq), Ne(85,84,boolne), Lt(58,56,boollt), Le(1694,1691,boolle), Gt(59,57,boolgt), Ge(1695,1692,boolge);
    JSONB, JSONB: Eq(3240,4043,jsonb_eq), Ne(3241,4038,jsonb_ne);
    TID, TID: Eq(387,1292,tideq), Ne(402,1265,tidne);
    UUID, UUID: Eq(2972,2956,uuid_eq), Ne(2973,2959,uuid_ne), Lt(2974,2954,uuid_lt), Le(2976,2955,uuid_le), Gt(2975,2958,uuid_gt), Ge(2977,2957,uuid_ge);
    BYTEA, BYTEA: Eq(1955,1948,byteaeq), Ne(1956,1953,byteane), Lt(1957,1949,bytealt), Le(1958,1950,byteale), Gt(1959,1951,byteagt), Ge(1960,1952,byteage);
    CHAR, CHAR: Eq(92,61,chareq), Ne(630,70,charne), Lt(631,1246,charlt), Le(632,72,charle), Gt(633,73,chargt), Ge(634,74,charge);
    NAME, NAME: Eq(93,62,nameeq), Ne(643,659,namene), Lt(660,655,namelt), Le(661,656,namele), Gt(662,657,namegt), Ge(663,658,namege);
    MONEY, MONEY: Eq(900,888,cash_eq), Ne(901,889,cash_ne), Lt(902,890,cash_lt), Le(904,891,cash_le), Gt(903,892,cash_gt), Ge(905,893,cash_ge);
    INT8, INT8: Eq(410,467,int8eq), Ne(411,468,int8ne), Lt(412,469,int8lt), Le(414,471,int8le), Gt(413,470,int8gt), Ge(415,472,int8ge);
    INT2, INT2: Eq(94,63,int2eq), Ne(519,145,int2ne), Lt(95,64,int2lt), Le(522,148,int2le), Gt(520,146,int2gt), Ge(524,151,int2ge);
    INT4, INT4: Eq(96,65,int4eq), Ne(518,144,int4ne), Lt(97,66,int4lt), Le(523,149,int4le), Gt(521,147,int4gt), Ge(525,150,int4ge);
    TEXT, TEXT: Eq(98,67,texteq), Ne(531,157,textne), Lt(664,740,text_lt), Le(665,741,text_le), Gt(666,742,text_gt), Ge(667,743,text_ge);
    XID, XID: Eq(352,68,xideq), Ne(3315,3308,xidneq);
    XID8, XID8: Eq(5068,5084,xid8eq), Ne(5072,5085,xid8ne), Lt(5073,5034,xid8lt), Le(5075,5036,xid8le), Gt(5074,5035,xid8gt), Ge(5076,5037,xid8ge);
    XID, INT4: Eq(353,1319,xideqint4), Ne(3316,3309,xidneqint4);
    OID, OID: Eq(607,184,oideq), Ne(608,185,oidne), Lt(609,716,oidlt), Le(611,717,oidle), Gt(610,1638,oidgt), Ge(612,1639,oidge);
    BPCHAR, BPCHAR: Eq(1054,1048,bpchareq), Ne(1057,1053,bpcharne), Lt(1058,1049,bpcharlt), Le(1059,1050,bpcharle), Gt(1060,1051,bpchargt), Ge(1061,1052,bpcharge);
    INT8, INT2: Eq(1868,1856,int82eq), Ne(1869,1857,int82ne), Lt(1870,1858,int82lt), Le(1872,1860,int82le), Gt(1871,1859,int82gt), Ge(1873,1861,int82ge);
    INT8, INT4: Eq(416,474,int84eq), Ne(417,475,int84ne), Lt(418,476,int84lt), Le(420,478,int84le), Gt(419,477,int84gt), Ge(430,479,int84ge);
    INT2, INT8: Eq(1862,1850,int28eq), Ne(1863,1851,int28ne), Lt(1864,1852,int28lt), Le(1866,1854,int28le), Gt(1865,1853,int28gt), Ge(1867,1855,int28ge);
    INT2, INT4: Eq(532,158,int24eq), Ne(538,164,int24ne), Lt(534,160,int24lt), Le(540,166,int24le), Gt(536,162,int24gt), Ge(542,168,int24ge);
    INT4, INT8: Eq(15,852,int48eq), Ne(36,853,int48ne), Lt(37,854,int48lt), Le(80,856,int48le), Gt(76,855,int48gt), Ge(82,857,int48ge);
    INT4, INT2: Eq(533,159,int42eq), Ne(539,165,int42ne), Lt(535,161,int42lt), Le(541,167,int42le), Gt(537,163,int42gt), Ge(543,169,int42ge);
}

mod array;
pub use array::{Array, decode_text_array, encode_text_array};
