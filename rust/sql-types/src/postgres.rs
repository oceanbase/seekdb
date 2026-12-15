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
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    Text = 25, "text", -1;
    Oid = 26, "oid", 4;
    OidVector = 30, "oidvector", -1;
    PgNodeTree = 194, "pg_node_tree", -1;
    Float4 = 700, "float4", 4;
    Float8 = 701, "float8", 8;
    Int4Array = 1007, "_int4", -1;
    Bpchar = 1042, "bpchar", -1;
    Varchar = 1043, "varchar", -1;
    Unknown = 705, "unknown", -2;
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
}

impl TypeRef {
    pub fn builtin(self) -> Option<Builtin> {
        Builtin::from_oid(self.oid)
    }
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

impl Builtin {
    pub const fn pseudo(self) -> bool {
        matches!(self, Self::Unknown | Self::Any)
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Any => "\"any\"",
            Self::Bool => "boolean",
            Self::Char => "\"char\"",
            Self::Int2 => "smallint",
            Self::Int4 => "integer",
            Self::Int8 => "bigint",
            Self::Int4Array => "integer[]",
            Self::Float4 => "real",
            Self::Float8 => "double precision",
            Self::Varchar => "character varying",
            Self::Bpchar => "character",
            _ => self.name(),
        }
    }

    pub const fn category(self) -> &'static str {
        match self {
            Self::Any => "P",
            Self::Unknown => "X",
            Self::Bool => "B",
            Self::Bytea => "U",
            Self::Char | Self::PgNodeTree => "Z",
            Self::Name | Self::Text | Self::Bpchar | Self::Varchar => "S",
            Self::Int2Vector | Self::OidVector | Self::Int4Array => "A",
            _ => "N",
        }
    }

    pub const fn preferred(self) -> bool {
        matches!(self, Self::Bool | Self::Text | Self::Oid | Self::Float8)
    }

    pub const fn type_ref(self) -> TypeRef {
        TypeRef {
            oid: self.oid(),
            typmod: -1,
            collation: match self {
                Self::Name => Oid(950), // C
                Self::Text | Self::Varchar | Self::Bpchar | Self::PgNodeTree => Oid(100), // default
                _ => Oid::INVALID,
            },
        }
    }

    pub fn declared(self, size: u32) -> Option<TypeRef> {
        let mut ty = self.type_ref();
        if matches!(self, Self::Varchar | Self::Bpchar) {
            ty.typmod = i32::try_from(size).ok()?.checked_add(4)?;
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
            Self::Bool => SqlType::Integer(Signed(Bits8)),
            Self::Int2 => SqlType::Integer(Signed(Bits16)),
            Self::Int4 => SqlType::Integer(Signed(Bits32)),
            Self::Int8 | Self::Oid | Self::Regproc | Self::Regtype => SqlType::Integer(Signed(Bits64)),
            Self::Float4 => SqlType::Floating(FloatingType::SINGLE),
            Self::Float8 => SqlType::Floating(FloatingType::DOUBLE),
            Self::Numeric => SqlType::Decimal(sql_decimal::DecimalType::new(
                sql_decimal::MAX_PRECISION, sql_decimal::MAX_SCALE,
            ).expect("valid numeric slot limits")),
            Self::Bytea => SqlType::Varbinary(BinaryStringType {
                max_bytes: BinaryStringType::MAX_VARBINARY_BYTES,
                coercibility,
            }),
            Self::Text | Self::Name | Self::Varchar | Self::Bpchar | Self::Char | Self::Any | Self::Unknown
            | Self::PgNodeTree | Self::Int2Vector | Self::OidVector | Self::Int4Array => SqlType::Varchar(CharacterType {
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
    Float4, Float4: Eq(620,287,float4eq), Ne(621,288,float4ne), Lt(622,289,float4lt), Gt(623,291,float4gt), Le(624,290,float4le), Ge(625,292,float4ge);
    Float8, Float8: Eq(670,293,float8eq), Ne(671,294,float8ne), Lt(672,295,float8lt), Le(673,296,float8le), Gt(674,297,float8gt), Ge(675,298,float8ge);
    Float4, Float8: Eq(1120,299,float48eq), Ne(1121,300,float48ne), Lt(1122,301,float48lt), Gt(1123,303,float48gt), Le(1124,302,float48le), Ge(1125,304,float48ge);
    Float8, Float4: Eq(1130,305,float84eq), Ne(1131,306,float84ne), Lt(1132,307,float84lt), Gt(1133,309,float84gt), Le(1134,308,float84le), Ge(1135,310,float84ge);
    Numeric, Numeric: Eq(1752,1718,numeric_eq), Ne(1753,1719,numeric_ne), Lt(1754,1722,numeric_lt), Le(1755,1723,numeric_le), Gt(1756,1720,numeric_gt), Ge(1757,1721,numeric_ge);
    Bool, Bool: Eq(91,60,booleq), Ne(85,84,boolne), Lt(58,56,boollt), Le(1694,1691,boolle), Gt(59,57,boolgt), Ge(1695,1692,boolge);
    Bytea, Bytea: Eq(1955,1948,byteaeq), Ne(1956,1953,byteane), Lt(1957,1949,bytealt), Le(1958,1950,byteale), Gt(1959,1951,byteagt), Ge(1960,1952,byteage);
    Char, Char: Eq(92,61,chareq), Ne(630,70,charne), Lt(631,1246,charlt), Le(632,72,charle), Gt(633,73,chargt), Ge(634,74,charge);
    Name, Name: Eq(93,62,nameeq), Ne(643,659,namene), Lt(660,655,namelt), Le(661,656,namele), Gt(662,657,namegt), Ge(663,658,namege);
    Int8, Int8: Eq(410,467,int8eq), Ne(411,468,int8ne), Lt(412,469,int8lt), Le(414,471,int8le), Gt(413,470,int8gt), Ge(415,472,int8ge);
    Int2, Int2: Eq(94,63,int2eq), Ne(519,145,int2ne), Lt(95,64,int2lt), Le(522,148,int2le), Gt(520,146,int2gt), Ge(524,151,int2ge);
    Int4, Int4: Eq(96,65,int4eq), Ne(518,144,int4ne), Lt(97,66,int4lt), Le(523,149,int4le), Gt(521,147,int4gt), Ge(525,150,int4ge);
    Text, Text: Eq(98,67,texteq), Ne(531,157,textne), Lt(664,740,text_lt), Le(665,741,text_le), Gt(666,742,text_gt), Ge(667,743,text_ge);
    Oid, Oid: Eq(607,184,oideq), Ne(608,185,oidne), Lt(609,716,oidlt), Le(611,717,oidle), Gt(610,1638,oidgt), Ge(612,1639,oidge);
    Bpchar, Bpchar: Eq(1054,1048,bpchareq), Ne(1057,1053,bpcharne), Lt(1058,1049,bpcharlt), Le(1059,1050,bpcharle), Gt(1060,1051,bpchargt), Ge(1061,1052,bpcharge);
    Int8, Int2: Eq(1868,1856,int82eq), Ne(1869,1857,int82ne), Lt(1870,1858,int82lt), Le(1872,1860,int82le), Gt(1871,1859,int82gt), Ge(1873,1861,int82ge);
    Int8, Int4: Eq(416,474,int84eq), Ne(417,475,int84ne), Lt(418,476,int84lt), Le(420,478,int84le), Gt(419,477,int84gt), Ge(430,479,int84ge);
    Int2, Int8: Eq(1862,1850,int28eq), Ne(1863,1851,int28ne), Lt(1864,1852,int28lt), Le(1866,1854,int28le), Gt(1865,1853,int28gt), Ge(1867,1855,int28ge);
    Int2, Int4: Eq(532,158,int24eq), Ne(538,164,int24ne), Lt(534,160,int24lt), Le(540,166,int24le), Gt(536,162,int24gt), Ge(542,168,int24ge);
    Int4, Int8: Eq(15,852,int48eq), Ne(36,853,int48ne), Lt(37,854,int48lt), Le(80,856,int48le), Gt(76,855,int48gt), Ge(82,857,int48ge);
    Int4, Int2: Eq(533,159,int42eq), Ne(539,165,int42ne), Lt(535,161,int42lt), Le(541,167,int42le), Gt(537,163,int42gt), Ge(543,169,int42ge);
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
    pub args: &'static [Builtin],
    pub result: Builtin,
}

pub const SESSION_PROCEDURES: &[Procedure] = &[
    Procedure {
        function: SessionFunction::BackendPid,
        oid: Oid(2026), name: "pg_backend_pid", args: &[], result: Builtin::Int4,
    },
    Procedure {
        function: SessionFunction::CurrentSetting,
        oid: Oid(2077), name: "current_setting", args: &[Builtin::Text], result: Builtin::Text,
    },
    Procedure {
        function: SessionFunction::CurrentSetting,
        oid: Oid(3294), name: "current_setting", args: &[Builtin::Text, Builtin::Bool], result: Builtin::Text,
    },
    Procedure {
        function: SessionFunction::SetConfig,
        oid: Oid(2078), name: "set_config", args: &[Builtin::Text, Builtin::Text, Builtin::Bool], result: Builtin::Text,
    },
    Procedure {
        function: SessionFunction::IsBlocked,
        oid: Oid(3378), name: "pg_isolation_test_session_is_blocked",
        args: &[Builtin::Int4, Builtin::Int4Array], result: Builtin::Bool,
    },
];
