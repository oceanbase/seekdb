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
    ANY_ELEMENT = 2283, "anyelement", 4, catalog_only;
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
        matches!(self, Self::UNKNOWN | Self::ANY | Self::ANY_ELEMENT | Self::INTERNAL | Self::ANY_RANGE | Self::ANY_MULTIRANGE)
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
            Self::ANY | Self::ANY_ELEMENT | Self::INTERNAL | Self::ANY_RANGE | Self::ANY_MULTIRANGE => "P",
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
