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

pub mod routines;

/// A catalog object number, interpreted within a catalog and database.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
pub struct Oid(pub u32);

impl Oid {
    pub const INVALID: Self = Self(0);
    pub const DEFAULT_COLLATION: Self = Self(100);
    pub const C_COLLATION: Self = Self(950);
    pub(crate) const RECORD: Self = Self(2249);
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
    OID_VECTOR = 30, "oidvector", -1;
    PG_NODE_TREE = 194, "pg_node_tree", -1;
    POINT = 600, "point", 16, catalog_only;
    PATH = 602, "path", -1, catalog_only;
    BOX = 603, "box", 32, catalog_only;
    FLOAT4 = 700, "float4", 4;
    FLOAT8 = 701, "float8", 8;
    UNKNOWN = 705, "unknown", -2;
    CIRCLE = 718, "circle", 24, catalog_only;
    MONEY = 790, "money", 8, catalog_only;
    INET = 869, "inet", -1, catalog_only;
    INT4_ARRAY = 1007, "_int4", -1;
    TEXT_ARRAY = 1009, "_text", -1, catalog_only;
    INT8_ARRAY = 1016, "_int8", -1, catalog_only;
    ACLITEM = 1033, "aclitem", 16, catalog_only;
    ACLITEM_ARRAY = 1034, "_aclitem", -1, catalog_only;
    BPCHAR = 1042, "bpchar", -1;
    VARCHAR = 1043, "varchar", -1;
    DATE = 1082, "date", 4, catalog_only;
    TIME = 1083, "time", 8, catalog_only;
    TIMESTAMP = 1114, "timestamp", 8, catalog_only;
    TIMESTAMP_WITH_TIME_ZONE = 1184, "timestamptz", 8, catalog_only;
    INTERVAL = 1186, "interval", 16, catalog_only;
    TIME_WITH_TIME_ZONE = 1266, "timetz", 12, catalog_only;
    NUMERIC = 1700, "numeric", -1;
    REGTYPE = 2206, "regtype", 4;
    ANY = 2276, "any", 4;
    INTERNAL = 2281, "internal", size_of::<usize>() as i16, catalog_only;
    PG_LSN = 3220, "pg_lsn", 8, catalog_only;
    JSONB = 3802, "jsonb", -1, catalog_only;
    ANY_RANGE = 3831, "anyrange", -1, catalog_only;
    ANY_MULTIRANGE = 4537, "anymultirange", -1, catalog_only;
}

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
    pub const fn pseudo(self) -> bool {
        matches!(self, Self::UNKNOWN | Self::ANY | Self::INTERNAL | Self::ANY_RANGE | Self::ANY_MULTIRANGE)
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::ANY => "\"any\"",
            Self::BOOL => "boolean",
            Self::CHAR => "\"char\"",
            Self::INT2 => "smallint",
            Self::INT4 => "integer",
            Self::INT8 => "bigint",
            Self::INT4_ARRAY => "integer[]",
            Self::INT8_ARRAY => "bigint[]",
            Self::TEXT_ARRAY => "text[]",
            Self::ACLITEM_ARRAY => "aclitem[]",
            Self::TIME => "time without time zone",
            Self::TIME_WITH_TIME_ZONE => "time with time zone",
            Self::TIMESTAMP => "timestamp without time zone",
            Self::TIMESTAMP_WITH_TIME_ZONE => "timestamp with time zone",
            Self::FLOAT4 => "real",
            Self::FLOAT8 => "double precision",
            Self::VARCHAR => "character varying",
            Self::BPCHAR => "character",
            _ => self.name(),
        }
    }

    pub const fn category(self) -> &'static str {
        match self {
            Self::ANY | Self::INTERNAL | Self::ANY_RANGE | Self::ANY_MULTIRANGE => "P",
            Self::UNKNOWN => "X",
            Self::BOOL => "B",
            Self::BYTEA | Self::PG_LSN | Self::JSONB | Self::ACLITEM => "U",
            Self::POINT | Self::PATH | Self::BOX | Self::CIRCLE => "G",
            Self::INET => "I",
            Self::DATE | Self::TIME | Self::TIMESTAMP
            | Self::TIME_WITH_TIME_ZONE | Self::TIMESTAMP_WITH_TIME_ZONE => "D",
            Self::INTERVAL => "T",
            Self::CHAR | Self::PG_NODE_TREE => "Z",
            Self::NAME | Self::TEXT | Self::BPCHAR | Self::VARCHAR => "S",
            Self::INT2_VECTOR | Self::OID_VECTOR | Self::INT4_ARRAY | Self::INT8_ARRAY
            | Self::TEXT_ARRAY | Self::ACLITEM_ARRAY => "A",
            _ if self.is_builtin() => "N",
            _ => "U",
        }
    }

    pub const fn preferred(self) -> bool {
        matches!(self, Self::BOOL | Self::TEXT | Self::OID | Self::FLOAT8
            | Self::INET | Self::TIMESTAMP_WITH_TIME_ZONE | Self::INTERVAL)
    }

    /// Catalog defaults are applied only when binding an unmodified name.
    pub const fn default_collation(self) -> Oid {
        match self {
            Self::NAME => Oid::C_COLLATION,
            Self::TEXT | Self::TEXT_ARRAY | Self::VARCHAR | Self::BPCHAR | Self::PG_NODE_TREE => Oid::DEFAULT_COLLATION,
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
    };
}
operators! {
    FLOAT4, FLOAT4: Eq(620,287,float4eq), Ne(621,288,float4ne), Lt(622,289,float4lt), Gt(623,291,float4gt), Le(624,290,float4le), Ge(625,292,float4ge);
    FLOAT8, FLOAT8: Eq(670,293,float8eq), Ne(671,294,float8ne), Lt(672,295,float8lt), Le(673,296,float8le), Gt(674,297,float8gt), Ge(675,298,float8ge);
    FLOAT4, FLOAT8: Eq(1120,299,float48eq), Ne(1121,300,float48ne), Lt(1122,301,float48lt), Gt(1123,303,float48gt), Le(1124,302,float48le), Ge(1125,304,float48ge);
    FLOAT8, FLOAT4: Eq(1130,305,float84eq), Ne(1131,306,float84ne), Lt(1132,307,float84lt), Gt(1133,309,float84gt), Le(1134,308,float84le), Ge(1135,310,float84ge);
    NUMERIC, NUMERIC: Eq(1752,1718,numeric_eq), Ne(1753,1719,numeric_ne), Lt(1754,1722,numeric_lt), Le(1755,1723,numeric_le), Gt(1756,1720,numeric_gt), Ge(1757,1721,numeric_ge);
    BOOL, BOOL: Eq(91,60,booleq), Ne(85,84,boolne), Lt(58,56,boollt), Le(1694,1691,boolle), Gt(59,57,boolgt), Ge(1695,1692,boolge);
    BYTEA, BYTEA: Eq(1955,1948,byteaeq), Ne(1956,1953,byteane), Lt(1957,1949,bytealt), Le(1958,1950,byteale), Gt(1959,1951,byteagt), Ge(1960,1952,byteage);
    CHAR, CHAR: Eq(92,61,chareq), Ne(630,70,charne), Lt(631,1246,charlt), Le(632,72,charle), Gt(633,73,chargt), Ge(634,74,charge);
    NAME, NAME: Eq(93,62,nameeq), Ne(643,659,namene), Lt(660,655,namelt), Le(661,656,namele), Gt(662,657,namegt), Ge(663,658,namege);
    INT8, INT8: Eq(410,467,int8eq), Ne(411,468,int8ne), Lt(412,469,int8lt), Le(414,471,int8le), Gt(413,470,int8gt), Ge(415,472,int8ge);
    INT2, INT2: Eq(94,63,int2eq), Ne(519,145,int2ne), Lt(95,64,int2lt), Le(522,148,int2le), Gt(520,146,int2gt), Ge(524,151,int2ge);
    INT4, INT4: Eq(96,65,int4eq), Ne(518,144,int4ne), Lt(97,66,int4lt), Le(523,149,int4le), Gt(521,147,int4gt), Ge(525,150,int4ge);
    TEXT, TEXT: Eq(98,67,texteq), Ne(531,157,textne), Lt(664,740,text_lt), Le(665,741,text_le), Gt(666,742,text_gt), Ge(667,743,text_ge);
    OID, OID: Eq(607,184,oideq), Ne(608,185,oidne), Lt(609,716,oidlt), Le(611,717,oidle), Gt(610,1638,oidgt), Ge(612,1639,oidge);
    BPCHAR, BPCHAR: Eq(1054,1048,bpchareq), Ne(1057,1053,bpcharne), Lt(1058,1049,bpcharlt), Le(1059,1050,bpcharle), Gt(1060,1051,bpchargt), Ge(1061,1052,bpcharge);
    INT8, INT2: Eq(1868,1856,int82eq), Ne(1869,1857,int82ne), Lt(1870,1858,int82lt), Le(1872,1860,int82le), Gt(1871,1859,int82gt), Ge(1873,1861,int82ge);
    INT8, INT4: Eq(416,474,int84eq), Ne(417,475,int84ne), Lt(418,476,int84lt), Le(420,478,int84le), Gt(419,477,int84gt), Ge(430,479,int84ge);
    INT2, INT8: Eq(1862,1850,int28eq), Ne(1863,1851,int28ne), Lt(1864,1852,int28lt), Le(1866,1854,int28le), Gt(1865,1853,int28gt), Ge(1867,1855,int28ge);
    INT2, INT4: Eq(532,158,int24eq), Ne(538,164,int24ne), Lt(534,160,int24lt), Le(540,166,int24le), Gt(536,162,int24gt), Ge(542,168,int24ge);
    INT4, INT8: Eq(15,852,int48eq), Ne(36,853,int48ne), Lt(37,854,int48lt), Le(80,856,int48le), Gt(76,855,int48gt), Ge(82,857,int48ge);
    INT4, INT2: Eq(533,159,int42eq), Ne(539,165,int42ne), Lt(535,161,int42lt), Le(541,167,int42le), Gt(537,163,int42gt), Ge(543,169,int42ge);
}

/// Session functions shared by SQL dispatch and the pg_proc seed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionFunction {
    BackendPid,
    CurrentSetting,
    SetConfig,
    IsBlocked,
}

pub struct Procedure {
    pub function: SessionFunction,
    pub oid: Oid,
    pub name: &'static str,
    pub args: &'static [Oid],
    pub result: Oid,
}

pub const SESSION_PROCEDURES: &[Procedure] = &[
    Procedure {
        function: SessionFunction::BackendPid,
        oid: Oid(2026), name: "pg_backend_pid", args: &[], result: Oid::INT4,
    },
    Procedure {
        function: SessionFunction::CurrentSetting,
        oid: Oid(2077), name: "current_setting", args: &[Oid::TEXT], result: Oid::TEXT,
    },
    Procedure {
        function: SessionFunction::CurrentSetting,
        oid: Oid(3294), name: "current_setting", args: &[Oid::TEXT, Oid::BOOL], result: Oid::TEXT,
    },
    Procedure {
        function: SessionFunction::SetConfig,
        oid: Oid(2078), name: "set_config", args: &[Oid::TEXT, Oid::TEXT, Oid::BOOL], result: Oid::TEXT,
    },
    Procedure {
        function: SessionFunction::IsBlocked,
        oid: Oid(3378), name: "pg_isolation_test_session_is_blocked",
        args: &[Oid::INT4, Oid::INT4_ARRAY], result: Oid::BOOL,
    },
];

/// Catalog signatures of aggregate support procedures without standalone
/// scalar implementations. int8pl, float4pl and float8pl are already seeded.
pub struct ProcedureSignature {
    pub oid: Oid,
    pub name: &'static str,
    pub args: &'static [Oid],
    pub result: Oid,
}

macro_rules! aggregate_support {
    ($($id:literal: $name:ident($($arg:ident),*) -> $result:ident;)+) => {
        pub const AGGREGATE_SUPPORT_PROCEDURES: &[ProcedureSignature] = &[$(ProcedureSignature {
            oid: Oid($id),
            name: stringify!($name),
            args: &[$(Oid::$arg),*],
            result: Oid::$result,
        },)+];
    }
}

aggregate_support! {
    1219: int8inc(INT8) -> INT8;
    2804: int8inc_any(INT8, ANY) -> INT8;
    3546: int8dec(INT8) -> INT8;
    3547: int8dec_any(INT8, ANY) -> INT8;
    1840: int2_sum(INT8, INT2) -> INT8;
    1841: int4_sum(INT8, INT4) -> INT8;
    1962: int2_avg_accum(INT8_ARRAY, INT2) -> INT8_ARRAY;
    1963: int4_avg_accum(INT8_ARRAY, INT4) -> INT8_ARRAY;
    3570: int2_avg_accum_inv(INT8_ARRAY, INT2) -> INT8_ARRAY;
    3571: int4_avg_accum_inv(INT8_ARRAY, INT4) -> INT8_ARRAY;
    3572: int2int4_sum(INT8_ARRAY) -> INT8;
    2746: int8_avg_accum(INTERNAL, INT8) -> INTERNAL;
    3387: int8_avg_accum_inv(INTERNAL, INT8) -> INTERNAL;
    2785: int8_avg_combine(INTERNAL, INTERNAL) -> INTERNAL;
    2786: int8_avg_serialize(INTERNAL) -> BYTEA;
    2787: int8_avg_deserialize(BYTEA, INTERNAL) -> INTERNAL;
    3388: numeric_poly_sum(INTERNAL) -> NUMERIC;
    2858: numeric_avg_accum(INTERNAL, NUMERIC) -> INTERNAL;
    3548: numeric_accum_inv(INTERNAL, NUMERIC) -> INTERNAL;
    3337: numeric_avg_combine(INTERNAL, INTERNAL) -> INTERNAL;
    2740: numeric_avg_serialize(INTERNAL) -> BYTEA;
    2741: numeric_avg_deserialize(BYTEA, INTERNAL) -> INTERNAL;
    3178: numeric_sum(INTERNAL) -> NUMERIC;
}
