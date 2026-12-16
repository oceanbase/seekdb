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

use crate::{IntegerType, IntegerWidth, SqlType};
use std::cmp::Ordering;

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
    ($($id:ident = $oid:literal, $name:literal, $len:expr;)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(u32)]
        pub enum Builtin { $($id = $oid,)+ }
        impl Builtin {
            pub const ALL: &[Self] = &[$(Self::$id,)+];
            pub const fn name(self) -> &'static str { match self { $(Self::$id => $name,)+ } }
            pub const fn len_bytes(self) -> i16 { match self { $(Self::$id => $len,)+ } }
            pub const fn oid(self) -> Oid { Oid(self as u32) }
            pub const fn from_oid(oid: Oid) -> Option<Self> {
                match oid.0 { $($oid => Some(Self::$id),)+ _ => None }
            }
        }
    };
}

types! {
    Bool = 16, "bool", 1;
    Bytea = 17, "bytea", -1;
    Char = 18, "char", 1;
    Name = 19, "name", 64;
    Int8 = 20, "int8", 8;
    Int2 = 21, "int2", 2;
    Int2Vector = 22, "int2vector", -1;
    Int4 = 23, "int4", 4;
    Regproc = 24, "regproc", 4;
    Regprocedure = 2202, "regprocedure", 4;
    Regoperator = 2204, "regoperator", 4;
    Text = 25, "text", -1;
    Oid = 26, "oid", 4;
    Tid = 27, "tid", 6;
    Xid = 28, "xid", 4;
    Xid8 = 5069, "xid8", 8;
    Cid = 29, "cid", 4;
    OidVector = 30, "oidvector", -1;
    Json = 114, "json", -1;
    PgNodeTree = 194, "pg_node_tree", -1;
    Point = 600, "point", 16;
    Cidr = 650, "cidr", -1;
    Inet = 869, "inet", -1;
    CidrArray = 651, "_cidr", -1;
    InetArray = 1041, "_inet", -1;
    Lseg = 601, "lseg", 32;
    Path = 602, "path", -1;
    Box2D = 603, "box", 32;
    Polygon = 604, "polygon", -1;
    Float4 = 700, "float4", 4;
    Float8 = 701, "float8", 8;
    Money = 790, "money", 8;
    CharArray = 1002, "_char", -1;
    Int2Array = 1005, "_int2", -1;
    OidArray = 1028, "_oid", -1;
    NameArray = 1003, "_name", -1;
    AclItem = 1033, "aclitem", 16;
    AclArray = 1034, "_aclitem", -1;
    Record = 2249, "record", -1;
    Trigger = 2279, "trigger", 4;
    AnyElement = 2283, "anyelement", 4;
    AnyNonArray = 2776, "anynonarray", 4;
    AnyCompatibleArray = 5078, "anycompatiblearray", -1;
    CString = 2275, "cstring", -2;
    AnyArray = 2277, "anyarray", -1;
    Int4Array = 1007, "_int4", -1;
    Float4Array = 1021, "_float4", -1;
    Float8Array = 1022, "_float8", -1;
    TextArray = 1009, "_text", -1;
    Bpchar = 1042, "bpchar", -1;
    Varchar = 1043, "varchar", -1;
    Date = 1082, "date", 4;
    Timestamp = 1114, "timestamp", 8;
    TimestampTz = 1184, "timestamptz", 8;
    Interval = 1186, "interval", 16;
    Unknown = 705, "unknown", -2;
    Regclass = 2205, "regclass", 4;
    Regnamespace = 4089, "regnamespace", 4;
    Regtype = 2206, "regtype", 4;
    Any = 2276, "any", 4;
    Numeric = 1700, "numeric", -1;
}

/// Logical type of a column or expression within the current database.
/// Nullability and the physical row layout are independent of this identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct TypeRef {
    pub oid: Oid,
    pub typmod: i32,
    pub collation: Oid,
    /// Resolved from pg_type. Keep the declared OID for dependencies and
    /// introspection while scalar operations use the underlying type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_base: Option<(Oid, i32)>,
}

impl TypeRef {
    /// Scalar slot used both by the binder and by stored whole-row references.
    pub fn column_type(self, nullable: bool) -> Option<crate::column::ColumnType> {
        use crate::column::{ColumnType, ScalarType, BINARY_COLLATION};
        // Named composite columns carry their row-type OID separately and
        // use the record text representation in a scalar slot.
        let builtin = self.builtin().unwrap_or(Builtin::Text);
        let mut ty = ColumnType {
            scalar: ScalarType::Varchar, nullable, precision: -1, scale: -1,
            length: i32::from(u16::MAX), length_in_characters: true,
            collation: crate::TextCollation::Utf8mb4Bin.catalog_id(),
        };
        match builtin.value_type() {
            SqlType::Integer(integer) => {
                ty.scalar = ScalarType::Integer(integer);
                ty.precision = crate::column::integer_display_precision(integer);
                ty.scale = 0;
                ty.length = i32::from(ty.precision);
                ty.collation = BINARY_COLLATION;
            }
            SqlType::Decimal(d) => {
                ty.scalar = ScalarType::Decimal;
                ty.precision = d.precision().into();
                ty.scale = d.scale().into();
                ty.collation = BINARY_COLLATION;
            }
            SqlType::Temporal(_) => {
                ty.scalar = if builtin == Builtin::Date {
                    ScalarType::Date
                } else {
                    ScalarType::DateTime
                };
                ty.scale = if self.typmod < 0 {
                    6
                } else {
                    self.typmod as i16
                };
                ty.collation = BINARY_COLLATION;
            }
            SqlType::Floating(_) => {
                ty.scalar = if builtin == Builtin::Float4 {
                    ScalarType::Float32
                } else {
                    ScalarType::Float64
                };
                ty.collation = BINARY_COLLATION;
            }
            SqlType::Varbinary(_) => ty.collation = BINARY_COLLATION,
            SqlType::Varchar(_) => {
                if self.typmod >= 4 {
                    ty.length = self.typmod - 4;
                }
            }
            _ => return None,
        }
        Some(ty)
    }

    /// The old byte representation already satisfies any wider varchar
    /// limit. A domain, collation change, or explicit USING needs rechecking.
    pub fn widens_varchar(self, prior: Self) -> bool {
        self.domain_base.is_none() && prior.domain_base.is_none()
            && self.builtin() == Some(Builtin::Varchar)
            && self.oid == prior.oid && self.collation == prior.collation
            && prior.typmod >= 4 && (self.typmod < 0 || self.typmod > prior.typmod)
    }

    pub fn base_type(self) -> Self {
        match self.domain_base {
            Some((oid, typmod)) => Self {
                oid,
                typmod,
                domain_base: None,
                ..self
            },
            None => self,
        }
    }

    pub fn builtin(self) -> Option<Builtin> {
        Builtin::from_oid(self.base_type().oid)
    }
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

impl Builtin {
    pub fn array_type(self) -> Option<Self> {
        Self::ALL.iter().copied().find(|ty| {
            !matches!(ty, Self::Int2Vector | Self::OidVector) && ty.array_element() == Some(self)
        })
    }

    pub fn storage(self) -> &'static str {
        match self {
            Self::Numeric | Self::Inet | Self::Cidr => "m",
            Self::Int2Vector | Self::OidVector => "p",
            _ if self.len_bytes() == -1 => "x",
            _ => "p",
        }
    }

    pub const fn pseudo(self) -> bool {
        matches!(self, Self::Unknown | Self::CString | Self::Any | Self::AnyArray | Self::Record | Self::Trigger | Self::AnyElement | Self::AnyNonArray | Self::AnyCompatibleArray)
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Any => "\"any\"",
            Self::Bool => "boolean",
            Self::Char => "\"char\"",
            Self::Int2 => "smallint",
            Self::Int4 => "integer",
            Self::Int8 => "bigint",
            Self::Int2Array => "smallint[]",
            Self::OidArray => "oid[]",
            Self::CharArray => "\"char\"[]",
            Self::Int4Array => "integer[]",
            Self::InetArray => "inet[]",
            Self::CidrArray => "cidr[]",
            Self::Float4Array => "real[]",
            Self::Float8Array => "double precision[]",
            Self::TextArray => "text[]",
            Self::NameArray => "name[]",
            Self::AclArray => "aclitem[]",
            Self::Timestamp => "timestamp without time zone",
            Self::TimestampTz => "timestamp with time zone",
            Self::Float4 => "real",
            Self::Float8 => "double precision",
            Self::Varchar => "character varying",
            Self::Bpchar => "character",
            _ => self.name(),
        }
    }

    pub const fn category(self) -> &'static str {
        match self {
            Self::CString | Self::Any | Self::AnyArray | Self::Record | Self::Trigger | Self::AnyElement | Self::AnyNonArray | Self::AnyCompatibleArray => "P",
            Self::Point | Self::Lseg | Self::Path | Self::Box2D | Self::Polygon => "G",
            Self::Interval => "T",
            Self::Inet | Self::Cidr => "I",
            Self::Unknown => "X",
            Self::Date | Self::Timestamp | Self::TimestampTz => "D",
            Self::Bool => "B",
            Self::Json | Self::AclItem | Self::Bytea | Self::Tid | Self::Xid | Self::Xid8 | Self::Cid => "U",
            Self::Char | Self::PgNodeTree => "Z",
            Self::Name | Self::Text | Self::Bpchar | Self::Varchar => "S",
            Self::Int2Vector
            | Self::OidVector
            | Self::InetArray | Self::CidrArray | Self::Int4Array | Self::Float4Array | Self::Float8Array
            | Self::Int2Array
            | Self::OidArray
            | Self::CharArray
            | Self::TextArray | Self::NameArray | Self::AclArray => "A",
            _ => "N",
        }
    }

    pub const fn preferred(self) -> bool {
        matches!(self, Self::Bool | Self::Text | Self::Oid | Self::Inet | Self::Float8 | Self::TimestampTz | Self::Interval)
    }

    pub const fn type_ref(self) -> TypeRef {
        TypeRef {
            oid: self.oid(),
            domain_base: None,
            typmod: -1,
            collation: match self {
                Self::Name | Self::NameArray => Oid(950), // C
                Self::Text | Self::Varchar | Self::Bpchar | Self::PgNodeTree | Self::TextArray => Oid(100), // default
                _ => Oid::INVALID,
            },
        }
    }

    pub fn declared(self, size: u32) -> Option<TypeRef> {
        let mut ty = self.type_ref();
        if matches!(self, Self::Varchar | Self::Bpchar) {
            ty.typmod = i32::try_from(size).ok()?.checked_add(4)?;
        }
        if self == Self::Timestamp && size <= 6 {
            ty.typmod = size as i32;
        }
        Some(ty)
    }

    /// Evaluator slot for an unmodified scalar parameter or session value.
    /// Stored columns get their encoding from the table's physical layout.
    pub fn value_type(self) -> SqlType {
        use crate::{
            BinaryStringType, CharacterType, CollationCoercibility, FloatingType, IntegerType::Signed,
            IntegerWidth::*, TextCollation, TextType,
        };
        let coercibility = CollationCoercibility::Coercible;
        match self {
            Self::Date => SqlType::Temporal(crate::TemporalType::Date),
            Self::Timestamp | Self::TimestampTz => SqlType::Temporal(crate::TemporalType::DateTime(
                crate::FractionalSecondsPrecision::new(6).unwrap())),
            Self::Bool => SqlType::Integer(Signed(Bits8)),
            Self::Int2 => SqlType::Integer(Signed(Bits16)),
            Self::Int4 => SqlType::Integer(Signed(Bits32)),
            Self::Tid | Self::Xid | Self::Xid8 | Self::Cid | Self::Int8 | Self::Money | Self::Oid | Self::Regproc | Self::Regprocedure | Self::Regoperator | Self::Regtype | Self::Regclass | Self::Regnamespace => SqlType::Integer(Signed(Bits64)),
            Self::Float4 => SqlType::Floating(FloatingType::SINGLE),
            Self::Float8 => SqlType::Floating(FloatingType::DOUBLE),
            Self::Numeric => SqlType::Decimal(sql_decimal::DecimalType::new(
                sql_decimal::MAX_PRECISION, sql_decimal::MAX_SCALE,
            ).expect("valid numeric slot limits")),
            Self::Bytea => SqlType::Varbinary(BinaryStringType {
                max_bytes: BinaryStringType::MAX_VARBINARY_BYTES,
                coercibility,
            }),
            Self::Inet | Self::Cidr | Self::InetArray | Self::CidrArray
            | Self::Lseg | Self::Path | Self::Box2D | Self::Polygon | Self::Interval
            | Self::Float4Array | Self::Float8Array | Self::Point | Self::Text | Self::Name | Self::Varchar | Self::Bpchar | Self::Char | Self::Any | Self::Unknown
            | Self::CString | Self::NameArray | Self::AclItem | Self::AclArray | Self::Record | Self::Trigger | Self::AnyElement | Self::AnyNonArray | Self::AnyCompatibleArray
            | Self::Json | Self::PgNodeTree | Self::Int2Vector | Self::OidVector | Self::Int4Array | Self::TextArray | Self::AnyArray | Self::Int2Array | Self::OidArray | Self::CharArray => SqlType::Varchar(CharacterType {
                max_chars: u16::MAX.into(),
                text: TextType::utf8mb4(TextCollation::Utf8mb4Bin, coercibility),
            }),
        }
    }

    /// Choose a PostgreSQL type that covers the entire integer domain.
    pub fn integer(ty: IntegerType) -> Self {
        use IntegerType::{Signed, Unsigned};
        use IntegerWidth::*;
        match ty {
            Signed(Bits8 | Bits16) | Unsigned(Bits8) => Self::Int2,
            Signed(Bits24 | Bits32) | Unsigned(Bits16 | Bits24) => Self::Int4,
            Signed(Bits64) | Unsigned(Bits32) => Self::Int8,
            Unsigned(Bits64) => Self::Numeric,
        }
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
    pub operands: [Builtin; 2],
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
            operands: [Builtin::$left, Builtin::$right], operation: Comparison::$kind, oid: Oid($op),
            proc_oid: Oid($proc), function: stringify!($name),
        },)+)+];

        /// Only the implementing procedure selects the comparison instruction.
        /// The operator OID identifies the syntax entry, not the executable.
        pub fn comparison_function(procedure: Oid) -> Option<([Builtin; 2], Comparison)> {
            match procedure {
                $($(Oid($proc) => Some(([Builtin::$left, Builtin::$right], Comparison::$kind)),)+)+
                _ => None,
            }
        }
    };
}
operators! {
    Date, Date: Eq(1093,1086,date_eq), Ne(1094,1091,date_ne), Lt(1095,1087,date_lt), Le(1096,1088,date_le), Gt(1097,1089,date_gt), Ge(1098,1090,date_ge);
    TimestampTz, TimestampTz: Eq(1320,1152,timestamptz_eq), Ne(1321,1153,timestamptz_ne), Lt(1322,1154,timestamptz_lt), Le(1323,1155,timestamptz_le), Gt(1324,1157,timestamptz_gt), Ge(1325,1156,timestamptz_ge);
    Timestamp, Timestamp: Eq(2060,2052,timestamp_eq), Ne(2061,2053,timestamp_ne), Lt(2062,2054,timestamp_lt), Le(2063,2055,timestamp_le), Gt(2064,2057,timestamp_gt), Ge(2065,2056,timestamp_ge);
    AnyArray, AnyArray: Eq(1070,744,array_eq), Ne(1071,390,array_ne);
    Float4, Float4: Eq(620,287,float4eq), Ne(621,288,float4ne), Lt(622,289,float4lt), Gt(623,291,float4gt), Le(624,290,float4le), Ge(625,292,float4ge);
    Float8, Float8: Eq(670,293,float8eq), Ne(671,294,float8ne), Lt(672,295,float8lt), Le(673,296,float8le), Gt(674,297,float8gt), Ge(675,298,float8ge);
    Float4, Float8: Eq(1120,299,float48eq), Ne(1121,300,float48ne), Lt(1122,301,float48lt), Gt(1123,303,float48gt), Le(1124,302,float48le), Ge(1125,304,float48ge);
    Float8, Float4: Eq(1130,305,float84eq), Ne(1131,306,float84ne), Lt(1132,307,float84lt), Gt(1133,309,float84gt), Le(1134,308,float84le), Ge(1135,310,float84ge);
    Numeric, Numeric: Eq(1752,1718,numeric_eq), Ne(1753,1719,numeric_ne), Lt(1754,1722,numeric_lt), Le(1755,1723,numeric_le), Gt(1756,1720,numeric_gt), Ge(1757,1721,numeric_ge);
    Bool, Bool: Eq(91,60,booleq), Ne(85,84,boolne), Lt(58,56,boollt), Le(1694,1691,boolle), Gt(59,57,boolgt), Ge(1695,1692,boolge);
    Bytea, Bytea: Eq(1955,1948,byteaeq), Ne(1956,1953,byteane), Lt(1957,1949,bytealt), Le(1958,1950,byteale), Gt(1959,1951,byteagt), Ge(1960,1952,byteage);
    Char, Char: Eq(92,61,chareq), Ne(630,70,charne), Lt(631,1246,charlt), Le(632,72,charle), Gt(633,73,chargt), Ge(634,74,charge);
    Name, Name: Eq(93,62,nameeq), Ne(643,659,namene), Lt(660,655,namelt), Le(661,656,namele), Gt(662,657,namegt), Ge(663,658,namege);
    Money, Money: Eq(900,888,cash_eq), Ne(901,889,cash_ne), Lt(902,890,cash_lt), Le(904,891,cash_le), Gt(903,892,cash_gt), Ge(905,893,cash_ge);
    Int8, Int8: Eq(410,467,int8eq), Ne(411,468,int8ne), Lt(412,469,int8lt), Le(414,471,int8le), Gt(413,470,int8gt), Ge(415,472,int8ge);
    Int2, Int2: Eq(94,63,int2eq), Ne(519,145,int2ne), Lt(95,64,int2lt), Le(522,148,int2le), Gt(520,146,int2gt), Ge(524,151,int2ge);
    Int4, Int4: Eq(96,65,int4eq), Ne(518,144,int4ne), Lt(97,66,int4lt), Le(523,149,int4le), Gt(521,147,int4gt), Ge(525,150,int4ge);
    Text, Text: Eq(98,67,texteq), Ne(531,157,textne), Lt(664,740,text_lt), Le(665,741,text_le), Gt(666,742,text_gt), Ge(667,743,text_ge);
    Xid, Xid: Eq(352,68,xideq), Ne(3315,3308,xidneq);
    Xid8, Xid8: Eq(5068,5084,xid8eq), Ne(5072,5085,xid8ne), Lt(5073,5034,xid8lt), Le(5075,5036,xid8le), Gt(5074,5035,xid8gt), Ge(5076,5037,xid8ge);
    Oid, Oid: Eq(607,184,oideq), Ne(608,185,oidne), Lt(609,716,oidlt), Le(611,717,oidle), Gt(610,1638,oidgt), Ge(612,1639,oidge);
    Bpchar, Bpchar: Eq(1054,1048,bpchareq), Ne(1057,1053,bpcharne), Lt(1058,1049,bpcharlt), Le(1059,1050,bpcharle), Gt(1060,1051,bpchargt), Ge(1061,1052,bpcharge);
    Int8, Int2: Eq(1868,1856,int82eq), Ne(1869,1857,int82ne), Lt(1870,1858,int82lt), Le(1872,1860,int82le), Gt(1871,1859,int82gt), Ge(1873,1861,int82ge);
    Int8, Int4: Eq(416,474,int84eq), Ne(417,475,int84ne), Lt(418,476,int84lt), Le(420,478,int84le), Gt(419,477,int84gt), Ge(430,479,int84ge);
    Int2, Int8: Eq(1862,1850,int28eq), Ne(1863,1851,int28ne), Lt(1864,1852,int28lt), Le(1866,1854,int28le), Gt(1865,1853,int28gt), Ge(1867,1855,int28ge);
    Int2, Int4: Eq(532,158,int24eq), Ne(538,164,int24ne), Lt(534,160,int24lt), Le(540,166,int24le), Gt(536,162,int24gt), Ge(542,168,int24ge);
    Int4, Int8: Eq(15,852,int48eq), Ne(36,853,int48ne), Lt(37,854,int48lt), Le(80,856,int48le), Gt(76,855,int48gt), Ge(82,857,int48ge);
    Int4, Int2: Eq(533,159,int42eq), Ne(539,165,int42ne), Lt(535,161,int42lt), Le(541,167,int42le), Gt(537,163,int42gt), Ge(543,169,int42ge);
}

mod array;
pub use array::{Array, decode_text_array, encode_text_array};
