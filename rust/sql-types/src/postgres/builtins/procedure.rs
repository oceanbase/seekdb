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

//! PostgreSQL 19 procedure OIDs and signatures. Each operator clause emits
//! a pg_operator row referencing the same pg_proc entry.
//! Execution support is registered separately in routines::registry.

use super::{Comparison, Oid, OperatorName, OperatorSignature, ProcedureKind, ProcedureSignature};

macro_rules! procedures {
    (@operator $operation:ident) => { OperatorName::Comparison(Comparison::$operation) };
    (@operator $symbol:literal) => { OperatorName::Symbol($symbol) };
    (@kind) => { ProcedureKind::Function };
    (@kind $kind:ident) => { ProcedureKind::$kind };
    (@variadic) => { Oid::INVALID };
    (@variadic $ty:ident) => { Oid::$ty };
    ($($id:ident = $oid:literal: $name:ident($($arg:ident),*) -> $result:ident
        $(, kind $kind:ident)? $(, variadic $variadic:ident)?
        $(, operator $op:literal $symbol:tt)*;)+) => {
        $(pub const $id: Oid = Oid($oid);)+

        #[deny(unreachable_patterns)]
        pub const fn signature(oid: Oid) -> Option<&'static ProcedureSignature> {
            match oid {
                $($id => Some(&ProcedureSignature {
                    oid: $id,
                    name: stringify!($name),
                    args: &[$(Oid::$arg),*],
                    result: Oid::$result,
                    kind: procedures!(@kind $($kind)?),
                    variadic: procedures!(@variadic $($variadic)?),
                }),)+
                _ => None,
            }
        }

        pub const PROCEDURES: &[&ProcedureSignature] = &[$(signature($id).unwrap(),)+];

        #[deny(unreachable_patterns)]
        pub const fn operator(oid: Oid) -> Option<OperatorSignature> {
            match oid {
                $($(Oid($op) => Some(OperatorSignature {
                    oid: Oid($op),
                    name: procedures!(@operator $symbol),
                    procedure: signature($id).unwrap(),
                }),)*)+
                _ => None,
            }
        }

        pub const OPERATORS: &[OperatorSignature] = &[$($(operator(Oid($op)).unwrap(),)*)+];
    };
}

procedures! {
    // Session functions
    PG_BACKEND_PID = 2026: pg_backend_pid() -> INT4;
    CURRENT_SETTING = 2077: current_setting(TEXT) -> TEXT;
    CURRENT_SETTING_MISSING_OK = 3294: current_setting(TEXT, BOOL) -> TEXT;
    SET_CONFIG = 2078: set_config(TEXT, TEXT, BOOL) -> TEXT;
    PG_ISOLATION_TEST_SESSION_IS_BLOCKED = 3378: pg_isolation_test_session_is_blocked(INT4, INT4_ARRAY) -> BOOL;

    // Aggregates and window functions
    COUNT_STAR = 2803: count() -> INT8, kind Aggregate;
    COUNT_ANY = 2147: count(ANY) -> INT8, kind Aggregate;
    SUM_INT2 = 2109: sum(INT2) -> INT8, kind Aggregate;
    SUM_INT4 = 2108: sum(INT4) -> INT8, kind Aggregate;
    SUM_INT8 = 2107: sum(INT8) -> NUMERIC, kind Aggregate;
    SUM_FLOAT4 = 2110: sum(FLOAT4) -> FLOAT4, kind Aggregate;
    SUM_FLOAT8 = 2111: sum(FLOAT8) -> FLOAT8, kind Aggregate;
    SUM_NUMERIC = 2114: sum(NUMERIC) -> NUMERIC, kind Aggregate;
    ROW_NUMBER = 3100: row_number() -> INT8, kind Window;

    // Scalar functions
    CONCAT = 3058: concat(ANY) -> TEXT, variadic ANY;
    CURRENT_SCHEMA = 1402: current_schema() -> NAME;
    PG_TYPEOF = 1619: pg_typeof(ANY) -> REGTYPE;
    OCTET_LENGTH_BYTEA = 720: octet_length(BYTEA) -> INT4;
    LOWER = 870: lower(TEXT) -> TEXT;
    UPPER = 871: upper(TEXT) -> TEXT;
    SUBSTR_TEXT_INT4_INT4 = 877: substr(TEXT, INT4, INT4) -> TEXT;
    SUBSTR_TEXT_INT4 = 883: substr(TEXT, INT4) -> TEXT;
    SUBSTRING_TEXT_INT4_INT4 = 936: substring(TEXT, INT4, INT4) -> TEXT;
    SUBSTRING_TEXT_INT4 = 937: substring(TEXT, INT4) -> TEXT;
    LENGTH_TEXT = 1317: length(TEXT) -> INT4;
    LENGTH_BPCHAR = 1318: length(BPCHAR) -> INT4;
    CHAR_LENGTH_BPCHAR = 1372: char_length(BPCHAR) -> INT4;
    OCTET_LENGTH_TEXT = 1374: octet_length(TEXT) -> INT4;
    OCTET_LENGTH_BPCHAR = 1375: octet_length(BPCHAR) -> INT4;
    CHAR_LENGTH_TEXT = 1381: char_length(TEXT) -> INT4;
    ROUND_FLOAT8 = 1342: round(FLOAT8) -> FLOAT8;
    TRUNC_FLOAT8 = 1343: trunc(FLOAT8) -> FLOAT8;
    SQRT_FLOAT8 = 1344: sqrt(FLOAT8) -> FLOAT8;
    SIGN_NUMERIC = 1706: sign(NUMERIC) -> NUMERIC;
    ROUND_NUMERIC_INT4 = 1707: round(NUMERIC, INT4) -> NUMERIC;
    ROUND_NUMERIC = 1708: round(NUMERIC) -> NUMERIC;
    TRUNC_NUMERIC_INT4 = 1709: trunc(NUMERIC, INT4) -> NUMERIC;
    TRUNC_NUMERIC = 1710: trunc(NUMERIC) -> NUMERIC;
    CEIL_NUMERIC = 1711: ceil(NUMERIC) -> NUMERIC;
    FLOOR_NUMERIC = 1712: floor(NUMERIC) -> NUMERIC;
    SQRT_NUMERIC = 1730: sqrt(NUMERIC) -> NUMERIC;
    CEILING_NUMERIC = 2167: ceiling(NUMERIC) -> NUMERIC;
    CEIL_FLOAT8 = 2308: ceil(FLOAT8) -> FLOAT8;
    FLOOR_FLOAT8 = 2309: floor(FLOAT8) -> FLOAT8;
    SIGN_FLOAT8 = 2310: sign(FLOAT8) -> FLOAT8;
    CEILING_FLOAT8 = 2320: ceiling(FLOAT8) -> FLOAT8;
    ABS_FLOAT4 = 1394: abs(FLOAT4) -> FLOAT4;
    ABS_FLOAT8 = 1395: abs(FLOAT8) -> FLOAT8;
    ABS_INT8 = 1396: abs(INT8) -> INT8;
    ABS_INT4 = 1397: abs(INT4) -> INT4;
    ABS_INT2 = 1398: abs(INT2) -> INT2;
    ABS_NUMERIC = 1705: abs(NUMERIC) -> NUMERIC;
    LENGTH_BYTEA = 2010: length(BYTEA) -> INT4;

    // Local compatibility functions below the first user OID
    CHARSET = 16382: charset(ANY) -> TEXT;
    COLLATION = 16383: collation(ANY) -> TEXT;

    // Type conversions
    INT2_FROM_INT8 = 714: int2(INT8) -> INT2;
    INT4_FROM_INT8 = 480: int4(INT8) -> INT4;
    FLOAT4_FROM_INT8 = 652: float4(INT8) -> FLOAT4;
    FLOAT8_FROM_INT8 = 482: float8(INT8) -> FLOAT8;
    NUMERIC_FROM_INT8 = 1781: numeric(INT8) -> NUMERIC;
    INT8_FROM_INT2 = 754: int8(INT2) -> INT8;
    INT4_FROM_INT2 = 313: int4(INT2) -> INT4;
    FLOAT4_FROM_INT2 = 236: float4(INT2) -> FLOAT4;
    FLOAT8_FROM_INT2 = 235: float8(INT2) -> FLOAT8;
    NUMERIC_FROM_INT2 = 1782: numeric(INT2) -> NUMERIC;
    INT8_FROM_INT4 = 481: int8(INT4) -> INT8;
    INT2_FROM_INT4 = 314: int2(INT4) -> INT2;
    FLOAT4_FROM_INT4 = 318: float4(INT4) -> FLOAT4;
    FLOAT8_FROM_INT4 = 316: float8(INT4) -> FLOAT8;
    NUMERIC_FROM_INT4 = 1740: numeric(INT4) -> NUMERIC;
    INT8_FROM_FLOAT4 = 653: int8(FLOAT4) -> INT8;
    INT2_FROM_FLOAT4 = 238: int2(FLOAT4) -> INT2;
    INT4_FROM_FLOAT4 = 319: int4(FLOAT4) -> INT4;
    FLOAT8_FROM_FLOAT4 = 311: float8(FLOAT4) -> FLOAT8;
    NUMERIC_FROM_FLOAT4 = 1742: numeric(FLOAT4) -> NUMERIC;
    INT8_FROM_FLOAT8 = 483: int8(FLOAT8) -> INT8;
    INT2_FROM_FLOAT8 = 237: int2(FLOAT8) -> INT2;
    INT4_FROM_FLOAT8 = 317: int4(FLOAT8) -> INT4;
    FLOAT4_FROM_FLOAT8 = 312: float4(FLOAT8) -> FLOAT4;
    NUMERIC_FROM_FLOAT8 = 1743: numeric(FLOAT8) -> NUMERIC;
    INT8_FROM_NUMERIC = 1779: int8(NUMERIC) -> INT8;
    INT2_FROM_NUMERIC = 1783: int2(NUMERIC) -> INT2;
    INT4_FROM_NUMERIC = 1744: int4(NUMERIC) -> INT4;
    FLOAT4_FROM_NUMERIC = 1745: float4(NUMERIC) -> FLOAT4;
    FLOAT8_FROM_NUMERIC = 1746: float8(NUMERIC) -> FLOAT8;
    BOOL_FROM_INT4 = 2557: bool(INT4) -> BOOL;
    INT4_FROM_BOOL = 2558: int4(BOOL) -> INT4;
    OID_FROM_INT8 = 1287: oid(INT8) -> OID;
    INT8_FROM_OID = 1288: int8(OID) -> INT8;
    TEXT_FROM_BPCHAR = 401: text(BPCHAR) -> TEXT;
    TEXT_FROM_CHAR = 946: text(CHAR) -> TEXT;
    BPCHAR_FROM_CHAR = 860: bpchar(CHAR) -> BPCHAR;
    TEXT_FROM_NAME = 406: text(NAME) -> TEXT;
    BPCHAR_FROM_NAME = 408: bpchar(NAME) -> BPCHAR;
    VARCHAR_FROM_NAME = 1401: varchar(NAME) -> VARCHAR;
    CHAR_FROM_TEXT = 944: char(TEXT) -> CHAR;
    NAME_FROM_TEXT = 407: name(TEXT) -> NAME;
    NAME_FROM_BPCHAR = 409: name(BPCHAR) -> NAME;
    NAME_FROM_VARCHAR = 1400: name(VARCHAR) -> NAME;
    BYTEA_FROM_INT2 = 6367: bytea(INT2) -> BYTEA;
    BYTEA_FROM_INT4 = 6368: bytea(INT4) -> BYTEA;
    BYTEA_FROM_INT8 = 6369: bytea(INT8) -> BYTEA;
    INT2_FROM_BYTEA = 6370: int2(BYTEA) -> INT2;
    INT4_FROM_BYTEA = 6371: int4(BYTEA) -> INT4;
    INT8_FROM_BYTEA = 6372: int8(BYTEA) -> INT8;
    INT4_FROM_CHAR = 77: int4(CHAR) -> INT4;
    CHAR_FROM_INT4 = 78: char(INT4) -> CHAR;
    TEXT_FROM_BOOL = 2971: text(BOOL) -> TEXT;
    BPCHAR_TYPMOD = 668: bpchar(BPCHAR, INT4, BOOL) -> BPCHAR;
    VARCHAR_TYPMOD = 669: varchar(VARCHAR, INT4, BOOL) -> VARCHAR;
    NUMERIC_TYPMOD = 1703: numeric(NUMERIC, INT4) -> NUMERIC;

    // Aggregate support functions
    INT8INC = 1219: int8inc(INT8) -> INT8;
    INT8INC_ANY = 2804: int8inc_any(INT8, ANY) -> INT8;
    INT8DEC = 3546: int8dec(INT8) -> INT8;
    INT8DEC_ANY = 3547: int8dec_any(INT8, ANY) -> INT8;
    INT2_SUM = 1840: int2_sum(INT8, INT2) -> INT8;
    INT4_SUM = 1841: int4_sum(INT8, INT4) -> INT8;
    INT2_AVG_ACCUM = 1962: int2_avg_accum(INT8_ARRAY, INT2) -> INT8_ARRAY;
    INT4_AVG_ACCUM = 1963: int4_avg_accum(INT8_ARRAY, INT4) -> INT8_ARRAY;
    INT2_AVG_ACCUM_INV = 3570: int2_avg_accum_inv(INT8_ARRAY, INT2) -> INT8_ARRAY;
    INT4_AVG_ACCUM_INV = 3571: int4_avg_accum_inv(INT8_ARRAY, INT4) -> INT8_ARRAY;
    INT2INT4_SUM = 3572: int2int4_sum(INT8_ARRAY) -> INT8;
    INT8_AVG_ACCUM = 2746: int8_avg_accum(INTERNAL, INT8) -> INTERNAL;
    INT8_AVG_ACCUM_INV = 3387: int8_avg_accum_inv(INTERNAL, INT8) -> INTERNAL;
    INT8_AVG_COMBINE = 2785: int8_avg_combine(INTERNAL, INTERNAL) -> INTERNAL;
    INT8_AVG_SERIALIZE = 2786: int8_avg_serialize(INTERNAL) -> BYTEA;
    INT8_AVG_DESERIALIZE = 2787: int8_avg_deserialize(BYTEA, INTERNAL) -> INTERNAL;
    NUMERIC_POLY_SUM = 3388: numeric_poly_sum(INTERNAL) -> NUMERIC;
    NUMERIC_AVG_ACCUM = 2858: numeric_avg_accum(INTERNAL, NUMERIC) -> INTERNAL;
    NUMERIC_ACCUM_INV = 3548: numeric_accum_inv(INTERNAL, NUMERIC) -> INTERNAL;
    NUMERIC_AVG_COMBINE = 3337: numeric_avg_combine(INTERNAL, INTERNAL) -> INTERNAL;
    NUMERIC_AVG_SERIALIZE = 2740: numeric_avg_serialize(INTERNAL) -> BYTEA;
    NUMERIC_AVG_DESERIALIZE = 2741: numeric_avg_deserialize(BYTEA, INTERNAL) -> INTERNAL;
    NUMERIC_SUM = 3178: numeric_sum(INTERNAL) -> NUMERIC;

    // Comparison operators
    FLOAT4EQ = 287: float4eq(FLOAT4, FLOAT4) -> BOOL, operator 620 Eq;
    FLOAT4NE = 288: float4ne(FLOAT4, FLOAT4) -> BOOL, operator 621 Ne;
    FLOAT4LT = 289: float4lt(FLOAT4, FLOAT4) -> BOOL, operator 622 Lt;
    FLOAT4GT = 291: float4gt(FLOAT4, FLOAT4) -> BOOL, operator 623 Gt;
    FLOAT4LE = 290: float4le(FLOAT4, FLOAT4) -> BOOL, operator 624 Le;
    FLOAT4GE = 292: float4ge(FLOAT4, FLOAT4) -> BOOL, operator 625 Ge;
    FLOAT8EQ = 293: float8eq(FLOAT8, FLOAT8) -> BOOL, operator 670 Eq;
    FLOAT8NE = 294: float8ne(FLOAT8, FLOAT8) -> BOOL, operator 671 Ne;
    FLOAT8LT = 295: float8lt(FLOAT8, FLOAT8) -> BOOL, operator 672 Lt;
    FLOAT8LE = 296: float8le(FLOAT8, FLOAT8) -> BOOL, operator 673 Le;
    FLOAT8GT = 297: float8gt(FLOAT8, FLOAT8) -> BOOL, operator 674 Gt;
    FLOAT8GE = 298: float8ge(FLOAT8, FLOAT8) -> BOOL, operator 675 Ge;
    FLOAT48EQ = 299: float48eq(FLOAT4, FLOAT8) -> BOOL, operator 1120 Eq;
    FLOAT48NE = 300: float48ne(FLOAT4, FLOAT8) -> BOOL, operator 1121 Ne;
    FLOAT48LT = 301: float48lt(FLOAT4, FLOAT8) -> BOOL, operator 1122 Lt;
    FLOAT48GT = 303: float48gt(FLOAT4, FLOAT8) -> BOOL, operator 1123 Gt;
    FLOAT48LE = 302: float48le(FLOAT4, FLOAT8) -> BOOL, operator 1124 Le;
    FLOAT48GE = 304: float48ge(FLOAT4, FLOAT8) -> BOOL, operator 1125 Ge;
    FLOAT84EQ = 305: float84eq(FLOAT8, FLOAT4) -> BOOL, operator 1130 Eq;
    FLOAT84NE = 306: float84ne(FLOAT8, FLOAT4) -> BOOL, operator 1131 Ne;
    FLOAT84LT = 307: float84lt(FLOAT8, FLOAT4) -> BOOL, operator 1132 Lt;
    FLOAT84GT = 309: float84gt(FLOAT8, FLOAT4) -> BOOL, operator 1133 Gt;
    FLOAT84LE = 308: float84le(FLOAT8, FLOAT4) -> BOOL, operator 1134 Le;
    FLOAT84GE = 310: float84ge(FLOAT8, FLOAT4) -> BOOL, operator 1135 Ge;
    NUMERIC_EQ = 1718: numeric_eq(NUMERIC, NUMERIC) -> BOOL, operator 1752 Eq;
    NUMERIC_NE = 1719: numeric_ne(NUMERIC, NUMERIC) -> BOOL, operator 1753 Ne;
    NUMERIC_LT = 1722: numeric_lt(NUMERIC, NUMERIC) -> BOOL, operator 1754 Lt;
    NUMERIC_LE = 1723: numeric_le(NUMERIC, NUMERIC) -> BOOL, operator 1755 Le;
    NUMERIC_GT = 1720: numeric_gt(NUMERIC, NUMERIC) -> BOOL, operator 1756 Gt;
    NUMERIC_GE = 1721: numeric_ge(NUMERIC, NUMERIC) -> BOOL, operator 1757 Ge;
    BOOLEQ = 60: booleq(BOOL, BOOL) -> BOOL, operator 91 Eq;
    BOOLNE = 84: boolne(BOOL, BOOL) -> BOOL, operator 85 Ne;
    BOOLLT = 56: boollt(BOOL, BOOL) -> BOOL, operator 58 Lt;
    BOOLLE = 1691: boolle(BOOL, BOOL) -> BOOL, operator 1694 Le;
    BOOLGT = 57: boolgt(BOOL, BOOL) -> BOOL, operator 59 Gt;
    BOOLGE = 1692: boolge(BOOL, BOOL) -> BOOL, operator 1695 Ge;
    BYTEAEQ = 1948: byteaeq(BYTEA, BYTEA) -> BOOL, operator 1955 Eq;
    BYTEANE = 1953: byteane(BYTEA, BYTEA) -> BOOL, operator 1956 Ne;
    BYTEALT = 1949: bytealt(BYTEA, BYTEA) -> BOOL, operator 1957 Lt;
    BYTEALE = 1950: byteale(BYTEA, BYTEA) -> BOOL, operator 1958 Le;
    BYTEAGT = 1951: byteagt(BYTEA, BYTEA) -> BOOL, operator 1959 Gt;
    BYTEAGE = 1952: byteage(BYTEA, BYTEA) -> BOOL, operator 1960 Ge;
    CHAREQ = 61: chareq(CHAR, CHAR) -> BOOL, operator 92 Eq;
    CHARNE = 70: charne(CHAR, CHAR) -> BOOL, operator 630 Ne;
    CHARLT = 1246: charlt(CHAR, CHAR) -> BOOL, operator 631 Lt;
    CHARLE = 72: charle(CHAR, CHAR) -> BOOL, operator 632 Le;
    CHARGT = 73: chargt(CHAR, CHAR) -> BOOL, operator 633 Gt;
    CHARGE = 74: charge(CHAR, CHAR) -> BOOL, operator 634 Ge;
    NAMEEQ = 62: nameeq(NAME, NAME) -> BOOL, operator 93 Eq;
    NAMENE = 659: namene(NAME, NAME) -> BOOL, operator 643 Ne;
    NAMELT = 655: namelt(NAME, NAME) -> BOOL, operator 660 Lt;
    NAMELE = 656: namele(NAME, NAME) -> BOOL, operator 661 Le;
    NAMEGT = 657: namegt(NAME, NAME) -> BOOL, operator 662 Gt;
    NAMEGE = 658: namege(NAME, NAME) -> BOOL, operator 663 Ge;
    INT8EQ = 467: int8eq(INT8, INT8) -> BOOL, operator 410 Eq;
    INT8NE = 468: int8ne(INT8, INT8) -> BOOL, operator 411 Ne;
    INT8LT = 469: int8lt(INT8, INT8) -> BOOL, operator 412 Lt;
    INT8LE = 471: int8le(INT8, INT8) -> BOOL, operator 414 Le;
    INT8GT = 470: int8gt(INT8, INT8) -> BOOL, operator 413 Gt;
    INT8GE = 472: int8ge(INT8, INT8) -> BOOL, operator 415 Ge;
    INT2EQ = 63: int2eq(INT2, INT2) -> BOOL, operator 94 Eq;
    INT2NE = 145: int2ne(INT2, INT2) -> BOOL, operator 519 Ne;
    INT2LT = 64: int2lt(INT2, INT2) -> BOOL, operator 95 Lt;
    INT2LE = 148: int2le(INT2, INT2) -> BOOL, operator 522 Le;
    INT2GT = 146: int2gt(INT2, INT2) -> BOOL, operator 520 Gt;
    INT2GE = 151: int2ge(INT2, INT2) -> BOOL, operator 524 Ge;
    INT4EQ = 65: int4eq(INT4, INT4) -> BOOL, operator 96 Eq;
    INT4NE = 144: int4ne(INT4, INT4) -> BOOL, operator 518 Ne;
    INT4LT = 66: int4lt(INT4, INT4) -> BOOL, operator 97 Lt;
    INT4LE = 149: int4le(INT4, INT4) -> BOOL, operator 523 Le;
    INT4GT = 147: int4gt(INT4, INT4) -> BOOL, operator 521 Gt;
    INT4GE = 150: int4ge(INT4, INT4) -> BOOL, operator 525 Ge;
    TEXTEQ = 67: texteq(TEXT, TEXT) -> BOOL, operator 98 Eq;
    TEXTNE = 157: textne(TEXT, TEXT) -> BOOL, operator 531 Ne;
    TEXT_LT = 740: text_lt(TEXT, TEXT) -> BOOL, operator 664 Lt;
    TEXT_LE = 741: text_le(TEXT, TEXT) -> BOOL, operator 665 Le;
    TEXT_GT = 742: text_gt(TEXT, TEXT) -> BOOL, operator 666 Gt;
    TEXT_GE = 743: text_ge(TEXT, TEXT) -> BOOL, operator 667 Ge;
    OIDEQ = 184: oideq(OID, OID) -> BOOL, operator 607 Eq;
    OIDNE = 185: oidne(OID, OID) -> BOOL, operator 608 Ne;
    OIDLT = 716: oidlt(OID, OID) -> BOOL, operator 609 Lt;
    OIDLE = 717: oidle(OID, OID) -> BOOL, operator 611 Le;
    OIDGT = 1638: oidgt(OID, OID) -> BOOL, operator 610 Gt;
    OIDGE = 1639: oidge(OID, OID) -> BOOL, operator 612 Ge;
    BPCHAREQ = 1048: bpchareq(BPCHAR, BPCHAR) -> BOOL, operator 1054 Eq;
    BPCHARNE = 1053: bpcharne(BPCHAR, BPCHAR) -> BOOL, operator 1057 Ne;
    BPCHARLT = 1049: bpcharlt(BPCHAR, BPCHAR) -> BOOL, operator 1058 Lt;
    BPCHARLE = 1050: bpcharle(BPCHAR, BPCHAR) -> BOOL, operator 1059 Le;
    BPCHARGT = 1051: bpchargt(BPCHAR, BPCHAR) -> BOOL, operator 1060 Gt;
    BPCHARGE = 1052: bpcharge(BPCHAR, BPCHAR) -> BOOL, operator 1061 Ge;
    INT82EQ = 1856: int82eq(INT8, INT2) -> BOOL, operator 1868 Eq;
    INT82NE = 1857: int82ne(INT8, INT2) -> BOOL, operator 1869 Ne;
    INT82LT = 1858: int82lt(INT8, INT2) -> BOOL, operator 1870 Lt;
    INT82LE = 1860: int82le(INT8, INT2) -> BOOL, operator 1872 Le;
    INT82GT = 1859: int82gt(INT8, INT2) -> BOOL, operator 1871 Gt;
    INT82GE = 1861: int82ge(INT8, INT2) -> BOOL, operator 1873 Ge;
    INT84EQ = 474: int84eq(INT8, INT4) -> BOOL, operator 416 Eq;
    INT84NE = 475: int84ne(INT8, INT4) -> BOOL, operator 417 Ne;
    INT84LT = 476: int84lt(INT8, INT4) -> BOOL, operator 418 Lt;
    INT84LE = 478: int84le(INT8, INT4) -> BOOL, operator 420 Le;
    INT84GT = 477: int84gt(INT8, INT4) -> BOOL, operator 419 Gt;
    INT84GE = 479: int84ge(INT8, INT4) -> BOOL, operator 430 Ge;
    INT28EQ = 1850: int28eq(INT2, INT8) -> BOOL, operator 1862 Eq;
    INT28NE = 1851: int28ne(INT2, INT8) -> BOOL, operator 1863 Ne;
    INT28LT = 1852: int28lt(INT2, INT8) -> BOOL, operator 1864 Lt;
    INT28LE = 1854: int28le(INT2, INT8) -> BOOL, operator 1866 Le;
    INT28GT = 1853: int28gt(INT2, INT8) -> BOOL, operator 1865 Gt;
    INT28GE = 1855: int28ge(INT2, INT8) -> BOOL, operator 1867 Ge;
    INT24EQ = 158: int24eq(INT2, INT4) -> BOOL, operator 532 Eq;
    INT24NE = 164: int24ne(INT2, INT4) -> BOOL, operator 538 Ne;
    INT24LT = 160: int24lt(INT2, INT4) -> BOOL, operator 534 Lt;
    INT24LE = 166: int24le(INT2, INT4) -> BOOL, operator 540 Le;
    INT24GT = 162: int24gt(INT2, INT4) -> BOOL, operator 536 Gt;
    INT24GE = 168: int24ge(INT2, INT4) -> BOOL, operator 542 Ge;
    INT48EQ = 852: int48eq(INT4, INT8) -> BOOL, operator 15 Eq;
    INT48NE = 853: int48ne(INT4, INT8) -> BOOL, operator 36 Ne;
    INT48LT = 854: int48lt(INT4, INT8) -> BOOL, operator 37 Lt;
    INT48LE = 856: int48le(INT4, INT8) -> BOOL, operator 80 Le;
    INT48GT = 855: int48gt(INT4, INT8) -> BOOL, operator 76 Gt;
    INT48GE = 857: int48ge(INT4, INT8) -> BOOL, operator 82 Ge;
    INT42EQ = 159: int42eq(INT4, INT2) -> BOOL, operator 533 Eq;
    INT42NE = 165: int42ne(INT4, INT2) -> BOOL, operator 539 Ne;
    INT42LT = 161: int42lt(INT4, INT2) -> BOOL, operator 535 Lt;
    INT42LE = 167: int42le(INT4, INT2) -> BOOL, operator 541 Le;
    INT42GT = 163: int42gt(INT4, INT2) -> BOOL, operator 537 Gt;
    INT42GE = 169: int42ge(INT4, INT2) -> BOOL, operator 543 Ge;

    // Arithmetic operators
    INT8MOD = 945: int8mod(INT8, INT8) -> INT8, operator 439 "%";
    INT4MUL = 141: int4mul(INT4, INT4) -> INT4, operator 514 "*";
    INT2MUL = 152: int2mul(INT2, INT2) -> INT2, operator 526 "*";
    INT2DIV = 153: int2div(INT2, INT2) -> INT2, operator 527 "/";
    INT4DIV = 154: int4div(INT4, INT4) -> INT4, operator 528 "/";
    INT2MOD = 155: int2mod(INT2, INT2) -> INT2, operator 529 "%";
    INT4MOD = 156: int4mod(INT4, INT4) -> INT4, operator 530 "%";
    INT24MUL = 170: int24mul(INT2, INT4) -> INT4, operator 544 "*";
    INT42MUL = 171: int42mul(INT4, INT2) -> INT4, operator 545 "*";
    INT24DIV = 172: int24div(INT2, INT4) -> INT4, operator 546 "/";
    INT42DIV = 173: int42div(INT4, INT2) -> INT4, operator 547 "/";
    INT2PL = 176: int2pl(INT2, INT2) -> INT2, operator 550 "+";
    INT4PL = 177: int4pl(INT4, INT4) -> INT4, operator 551 "+";
    INT24PL = 178: int24pl(INT2, INT4) -> INT4, operator 552 "+";
    INT42PL = 179: int42pl(INT4, INT2) -> INT4, operator 553 "+";
    INT2MI = 180: int2mi(INT2, INT2) -> INT2, operator 554 "-";
    INT4MI = 181: int4mi(INT4, INT4) -> INT4, operator 555 "-";
    INT24MI = 182: int24mi(INT2, INT4) -> INT4, operator 556 "-";
    INT42MI = 183: int42mi(INT4, INT2) -> INT4, operator 557 "-";
    INT8PL = 463: int8pl(INT8, INT8) -> INT8, operator 684 "+";
    INT8MI = 464: int8mi(INT8, INT8) -> INT8, operator 685 "-";
    INT8MUL = 465: int8mul(INT8, INT8) -> INT8, operator 686 "*";
    INT8DIV = 466: int8div(INT8, INT8) -> INT8, operator 687 "/";
    INT84PL = 1274: int84pl(INT8, INT4) -> INT8, operator 688 "+";
    INT84MI = 1275: int84mi(INT8, INT4) -> INT8, operator 689 "-";
    INT84MUL = 1276: int84mul(INT8, INT4) -> INT8, operator 690 "*";
    INT84DIV = 1277: int84div(INT8, INT4) -> INT8, operator 691 "/";
    INT48PL = 1278: int48pl(INT4, INT8) -> INT8, operator 692 "+";
    INT48MI = 1279: int48mi(INT4, INT8) -> INT8, operator 693 "-";
    INT48MUL = 1280: int48mul(INT4, INT8) -> INT8, operator 694 "*";
    INT48DIV = 1281: int48div(INT4, INT8) -> INT8, operator 695 "/";
    INT82PL = 837: int82pl(INT8, INT2) -> INT8, operator 818 "+";
    INT82MI = 838: int82mi(INT8, INT2) -> INT8, operator 819 "-";
    INT82MUL = 839: int82mul(INT8, INT2) -> INT8, operator 820 "*";
    INT82DIV = 840: int82div(INT8, INT2) -> INT8, operator 821 "/";
    INT28PL = 841: int28pl(INT2, INT8) -> INT8, operator 822 "+";
    INT28MI = 942: int28mi(INT2, INT8) -> INT8, operator 823 "-";
    INT28MUL = 943: int28mul(INT2, INT8) -> INT8, operator 824 "*";
    INT28DIV = 948: int28div(INT2, INT8) -> INT8, operator 825 "/";
    FLOAT4PL = 204: float4pl(FLOAT4, FLOAT4) -> FLOAT4, operator 586 "+";
    FLOAT4MI = 205: float4mi(FLOAT4, FLOAT4) -> FLOAT4, operator 587 "-";
    FLOAT4DIV = 203: float4div(FLOAT4, FLOAT4) -> FLOAT4, operator 588 "/";
    FLOAT4MUL = 202: float4mul(FLOAT4, FLOAT4) -> FLOAT4, operator 589 "*";
    FLOAT8PL = 218: float8pl(FLOAT8, FLOAT8) -> FLOAT8, operator 591 "+";
    FLOAT8MI = 219: float8mi(FLOAT8, FLOAT8) -> FLOAT8, operator 592 "-";
    FLOAT8DIV = 217: float8div(FLOAT8, FLOAT8) -> FLOAT8, operator 593 "/";
    FLOAT8MUL = 216: float8mul(FLOAT8, FLOAT8) -> FLOAT8, operator 594 "*";
    FLOAT48PL = 281: float48pl(FLOAT4, FLOAT8) -> FLOAT8, operator 1116 "+";
    FLOAT48MI = 282: float48mi(FLOAT4, FLOAT8) -> FLOAT8, operator 1117 "-";
    FLOAT48DIV = 280: float48div(FLOAT4, FLOAT8) -> FLOAT8, operator 1118 "/";
    FLOAT48MUL = 279: float48mul(FLOAT4, FLOAT8) -> FLOAT8, operator 1119 "*";
    FLOAT84PL = 285: float84pl(FLOAT8, FLOAT4) -> FLOAT8, operator 1126 "+";
    FLOAT84MI = 286: float84mi(FLOAT8, FLOAT4) -> FLOAT8, operator 1127 "-";
    FLOAT84DIV = 284: float84div(FLOAT8, FLOAT4) -> FLOAT8, operator 1128 "/";
    FLOAT84MUL = 283: float84mul(FLOAT8, FLOAT4) -> FLOAT8, operator 1129 "*";
    NUMERIC_ADD = 1724: numeric_add(NUMERIC, NUMERIC) -> NUMERIC, operator 1758 "+";
    NUMERIC_SUB = 1725: numeric_sub(NUMERIC, NUMERIC) -> NUMERIC, operator 1759 "-";
    NUMERIC_MUL = 1726: numeric_mul(NUMERIC, NUMERIC) -> NUMERIC, operator 1760 "*";
    NUMERIC_DIV = 1727: numeric_div(NUMERIC, NUMERIC) -> NUMERIC, operator 1761 "/";
    NUMERIC_MOD = 1729: numeric_mod(NUMERIC, NUMERIC) -> NUMERIC, operator 1762 "%";

    // Concatenation
    TEXTCAT = 1258: textcat(TEXT, TEXT) -> TEXT, operator 654 "||";

    // Unary operators
    INT2UM = 213: int2um(INT2) -> INT2, operator 559 "-";
    INT2UP = 1911: int2up(INT2) -> INT2, operator 1917 "+";
    INT4UM = 212: int4um(INT4) -> INT4, operator 558 "-";
    INT4UP = 1912: int4up(INT4) -> INT4, operator 1918 "+";
    INT8UM = 462: int8um(INT8) -> INT8, operator 484 "-";
    INT8UP = 1910: int8up(INT8) -> INT8, operator 1916 "+";
    FLOAT4UM = 206: float4um(FLOAT4) -> FLOAT4, operator 584 "-";
    FLOAT4UP = 1913: float4up(FLOAT4) -> FLOAT4, operator 1919 "+";
    FLOAT8UM = 220: float8um(FLOAT8) -> FLOAT8, operator 585 "-";
    FLOAT8UP = 1914: float8up(FLOAT8) -> FLOAT8, operator 1920 "+";
    NUMERIC_UMINUS = 1771: numeric_uminus(NUMERIC) -> NUMERIC, operator 1751 "-";
    NUMERIC_UPLUS = 1915: numeric_uplus(NUMERIC) -> NUMERIC, operator 1921 "+";

    // Additional overloads used during operator resolution
    POINT_ADD = 1441: point_add(POINT, POINT) -> POINT, operator 731 "+";
    POINT_SUB = 1442: point_sub(POINT, POINT) -> POINT, operator 732 "-";
    POINT_MUL = 1443: point_mul(POINT, POINT) -> POINT, operator 733 "*";
    POINT_DIV = 1444: point_div(POINT, POINT) -> POINT, operator 734 "/";
    PATH_ADD = 1435: path_add(PATH, PATH) -> PATH, operator 735 "+";
    PATH_ADD_PT = 1436: path_add_pt(PATH, POINT) -> PATH, operator 736 "+";
    PATH_SUB_PT = 1437: path_sub_pt(PATH, POINT) -> PATH, operator 737 "-";
    PATH_MUL_PT = 1438: path_mul_pt(PATH, POINT) -> PATH, operator 738 "*";
    PATH_DIV_PT = 1439: path_div_pt(PATH, POINT) -> PATH, operator 739 "/";
    BOX_ADD = 1422: box_add(BOX, POINT) -> BOX, operator 804 "+";
    BOX_SUB = 1423: box_sub(BOX, POINT) -> BOX, operator 805 "-";
    BOX_MUL = 1424: box_mul(BOX, POINT) -> BOX, operator 806 "*";
    BOX_DIV = 1425: box_div(BOX, POINT) -> BOX, operator 807 "/";
    CASH_MUL_FLT4 = 846: cash_mul_flt4(MONEY, FLOAT4) -> MONEY, operator 843 "*";
    CASH_DIV_FLT4 = 847: cash_div_flt4(MONEY, FLOAT4) -> MONEY, operator 844 "/";
    FLT4_MUL_CASH = 848: flt4_mul_cash(FLOAT4, MONEY) -> MONEY, operator 845 "*";
    CASH_PL = 894: cash_pl(MONEY, MONEY) -> MONEY, operator 906 "+";
    CASH_MI = 895: cash_mi(MONEY, MONEY) -> MONEY, operator 907 "-";
    CASH_MUL_FLT8 = 896: cash_mul_flt8(MONEY, FLOAT8) -> MONEY, operator 908 "*";
    CASH_DIV_FLT8 = 897: cash_div_flt8(MONEY, FLOAT8) -> MONEY, operator 909 "/";
    CASH_MUL_INT4 = 864: cash_mul_int4(MONEY, INT4) -> MONEY, operator 912 "*";
    CASH_DIV_INT4 = 865: cash_div_int4(MONEY, INT4) -> MONEY, operator 913 "/";
    CASH_MUL_INT2 = 866: cash_mul_int2(MONEY, INT2) -> MONEY, operator 914 "*";
    CASH_DIV_INT2 = 867: cash_div_int2(MONEY, INT2) -> MONEY, operator 915 "/";
    FLT8_MUL_CASH = 919: flt8_mul_cash(FLOAT8, MONEY) -> MONEY, operator 916 "*";
    INT4_MUL_CASH = 862: int4_mul_cash(INT4, MONEY) -> MONEY, operator 917 "*";
    INT2_MUL_CASH = 863: int2_mul_cash(INT2, MONEY) -> MONEY, operator 918 "*";
    ACLINSERT = 1035: aclinsert(ACLITEM_ARRAY, ACLITEM) -> ACLITEM_ARRAY, operator 966 "+";
    ACLREMOVE = 1036: aclremove(ACLITEM_ARRAY, ACLITEM) -> ACLITEM_ARRAY, operator 967 "-";
    DATE_PL_INTERVAL = 2071: date_pl_interval(DATE, INTERVAL) -> TIMESTAMP, operator 1076 "+";
    DATE_MI_INTERVAL = 2072: date_mi_interval(DATE, INTERVAL) -> TIMESTAMP, operator 1077 "-";
    DATE_MI = 1140: date_mi(DATE, DATE) -> INT4, operator 1099 "-";
    DATE_PLI = 1141: date_pli(DATE, INT4) -> DATE, operator 1100 "+";
    DATE_MII = 1142: date_mii(DATE, INT4) -> DATE, operator 1101 "-";
    TIMESTAMPTZ_PL_INTERVAL = 1189: timestamptz_pl_interval(TIMESTAMP_WITH_TIME_ZONE, INTERVAL) -> TIMESTAMP_WITH_TIME_ZONE, operator 1327 "+";
    TIMESTAMPTZ_MI = 1188: timestamptz_mi(TIMESTAMP_WITH_TIME_ZONE, TIMESTAMP_WITH_TIME_ZONE) -> INTERVAL, operator 1328 "-";
    TIMESTAMPTZ_MI_INTERVAL = 1190: timestamptz_mi_interval(TIMESTAMP_WITH_TIME_ZONE, INTERVAL) -> TIMESTAMP_WITH_TIME_ZONE, operator 1329 "-";
    INTERVAL_UM = 1168: interval_um(INTERVAL) -> INTERVAL, operator 1336 "-";
    INTERVAL_PL = 1169: interval_pl(INTERVAL, INTERVAL) -> INTERVAL, operator 1337 "+";
    INTERVAL_MI = 1170: interval_mi(INTERVAL, INTERVAL) -> INTERVAL, operator 1338 "-";
    DATETIME_PL = 1272: datetime_pl(DATE, TIME) -> TIMESTAMP, operator 1360 "+";
    DATETIMETZ_PL = 1297: datetimetz_pl(DATE, TIME_WITH_TIME_ZONE) -> TIMESTAMP_WITH_TIME_ZONE, operator 1361 "+";
    TIMEDATE_PL = 1296: timedate_pl(TIME, DATE) -> TIMESTAMP, operator 1363 "+";
    TIMETZDATE_PL = 1298: timetzdate_pl(TIME_WITH_TIME_ZONE, DATE) -> TIMESTAMP_WITH_TIME_ZONE, operator 1366 "+";
    TIME_MI_TIME = 1690: time_mi_time(TIME, TIME) -> INTERVAL, operator 1399 "-";
    CIRCLE_ADD_PT = 1146: circle_add_pt(CIRCLE, POINT) -> CIRCLE, operator 1516 "+";
    CIRCLE_SUB_PT = 1147: circle_sub_pt(CIRCLE, POINT) -> CIRCLE, operator 1517 "-";
    CIRCLE_MUL_PT = 1148: circle_mul_pt(CIRCLE, POINT) -> CIRCLE, operator 1518 "*";
    CIRCLE_DIV_PT = 1149: circle_div_pt(CIRCLE, POINT) -> CIRCLE, operator 1519 "/";
    INTERVAL_MUL = 1618: interval_mul(INTERVAL, FLOAT8) -> INTERVAL, operator 1583 "*";
    MUL_D_INTERVAL = 1624: mul_d_interval(FLOAT8, INTERVAL) -> INTERVAL, operator 1584 "*";
    INTERVAL_DIV = 1326: interval_div(INTERVAL, FLOAT8) -> INTERVAL, operator 1585 "/";
    TIME_PL_INTERVAL = 1747: time_pl_interval(TIME, INTERVAL) -> TIME, operator 1800 "+";
    TIME_MI_INTERVAL = 1748: time_mi_interval(TIME, INTERVAL) -> TIME, operator 1801 "-";
    TIMETZ_PL_INTERVAL = 1749: timetz_pl_interval(TIME_WITH_TIME_ZONE, INTERVAL) -> TIME_WITH_TIME_ZONE, operator 1802 "+";
    TIMETZ_MI_INTERVAL = 1750: timetz_mi_interval(TIME_WITH_TIME_ZONE, INTERVAL) -> TIME_WITH_TIME_ZONE, operator 1803 "-";
    INTERVAL_PL_TIME = 1848: interval_pl_time(INTERVAL, TIME) -> TIME, operator 1849 "+";
    TIMESTAMP_PL_INTERVAL = 2032: timestamp_pl_interval(TIMESTAMP, INTERVAL) -> TIMESTAMP, operator 2066 "+";
    TIMESTAMP_MI = 2031: timestamp_mi(TIMESTAMP, TIMESTAMP) -> INTERVAL, operator 2067 "-";
    TIMESTAMP_MI_INTERVAL = 2033: timestamp_mi_interval(TIMESTAMP, INTERVAL) -> TIMESTAMP, operator 2068 "-";
    INTERVAL_PL_DATE = 2546: interval_pl_date(INTERVAL, DATE) -> TIMESTAMP, operator 2551 "+";
    INTERVAL_PL_TIMETZ = 2547: interval_pl_timetz(INTERVAL, TIME_WITH_TIME_ZONE) -> TIME_WITH_TIME_ZONE, operator 2552 "+";
    INTERVAL_PL_TIMESTAMP = 2548: interval_pl_timestamp(INTERVAL, TIMESTAMP) -> TIMESTAMP, operator 2553 "+";
    INTERVAL_PL_TIMESTAMPTZ = 2549: interval_pl_timestamptz(INTERVAL, TIMESTAMP_WITH_TIME_ZONE) -> TIMESTAMP_WITH_TIME_ZONE, operator 2554 "+";
    INTEGER_PL_DATE = 2550: integer_pl_date(INT4, DATE) -> DATE, operator 2555 "+";
    INETPL = 2630: inetpl(INET, INT8) -> INET, operator 2637 "+";
    INT8PL_INET = 2631: int8pl_inet(INT8, INET) -> INET, operator 2638 "+";
    INETMI_INT8 = 2632: inetmi_int8(INET, INT8) -> INET, operator 2639 "-";
    INETMI = 2633: inetmi(INET, INET) -> INT8, operator 2640 "-";
    PG_LSN_MI = 3237: pg_lsn_mi(PG_LSN, PG_LSN) -> NUMERIC, operator 3228 "-";
    JSONB_DELETE_TEXT = 3302: jsonb_delete(JSONB, TEXT) -> JSONB, operator 3285 "-";
    JSONB_DELETE_INT4 = 3303: jsonb_delete(JSONB, INT4) -> JSONB, operator 3286 "-";
    CASH_MUL_INT8 = 3344: cash_mul_int8(MONEY, INT8) -> MONEY, operator 3346 "*";
    CASH_DIV_INT8 = 3345: cash_div_int8(MONEY, INT8) -> MONEY, operator 3347 "/";
    INT8_MUL_CASH = 3399: int8_mul_cash(INT8, MONEY) -> MONEY, operator 3349 "*";
    JSONB_DELETE_TEXT_ARRAY = 3343: jsonb_delete(JSONB, TEXT_ARRAY) -> JSONB, variadic TEXT, operator 3398 "-";
    CASH_DIV_CASH = 3822: cash_div_cash(MONEY, MONEY) -> FLOAT8, operator 3825 "/";
    RANGE_UNION = 3867: range_union(ANY_RANGE, ANY_RANGE) -> ANY_RANGE, operator 3898 "+";
    RANGE_MINUS = 3869: range_minus(ANY_RANGE, ANY_RANGE) -> ANY_RANGE, operator 3899 "-";
    RANGE_INTERSECT = 3868: range_intersect(ANY_RANGE, ANY_RANGE) -> ANY_RANGE, operator 3900 "*";
    MULTIRANGE_UNION = 4270: multirange_union(ANY_MULTIRANGE, ANY_MULTIRANGE) -> ANY_MULTIRANGE, operator 4392 "+";
    MULTIRANGE_MINUS = 4271: multirange_minus(ANY_MULTIRANGE, ANY_MULTIRANGE) -> ANY_MULTIRANGE, operator 4393 "-";
    MULTIRANGE_INTERSECT = 4272: multirange_intersect(ANY_MULTIRANGE, ANY_MULTIRANGE) -> ANY_MULTIRANGE, operator 4394 "*";
    PG_LSN_PLI = 5022: pg_lsn_pli(PG_LSN, NUMERIC) -> PG_LSN, operator 5025 "+";
    NUMERIC_PL_PG_LSN = 5023: numeric_pl_pg_lsn(NUMERIC, PG_LSN) -> PG_LSN, operator 5026 "+";
    PG_LSN_MII = 5024: pg_lsn_mii(PG_LSN, NUMERIC) -> PG_LSN, operator 5027 "-";
}
