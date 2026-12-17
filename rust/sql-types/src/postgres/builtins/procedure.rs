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
//! sql-function expands the same declarations into its process-local registry.

use super::{Comparison, Oid, OperatorName, OperatorSignature, ProcedureKind, ProcedureSignature};

use crate::postgres::routines::{NullBehavior, ResultCollation, ResultNullability, Volatility};

macro_rules! procedures {
    (@comparison) => { None };
    (@comparison $operation:ident) => { Some(Comparison::$operation) };
    (@comparison $symbol:literal) => { None };
    (@executable support) => { false };
    (@executable declaration_only) => { false };
    (@executable $entry:ident) => { true };
    (@support transition) => { true };
    (@support final_function) => { true };
    (@support support) => { true };
    (@support $entry:ident) => { false };
    (@collation) => { ResultCollation::FromArguments };
    (@collation $strategy:ident) => { ResultCollation::$strategy };
    (@operator $operation:ident) => { OperatorName::Comparison(Comparison::$operation) };
    (@operator $symbol:literal) => { OperatorName::Symbol($symbol) };
    (@kind) => { ProcedureKind::Function };
    (@kind $kind:ident) => { ProcedureKind::$kind };
    (@variadic) => { Oid::INVALID };
    (@variadic $ty:ident) => { Oid::$ty };
    ($($id:ident = $oid:literal: $name:ident($($arg:ident),*) -> $result:ident
        $(, kind $kind:ident)? $(, variadic $variadic:ident)?
        , null $null:ident, $volatility:ident, $nullable:ident, $entry:ident $(($handler:ident))?
        $(, collation $collation:ident)? $(, operator $op:literal $symbol:tt)*;)+) => {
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
                    null_behavior: NullBehavior::$null,
                    volatility: Volatility::$volatility,
                    nullability: ResultNullability::$nullable,
                    collation: procedures!(@collation $($collation)?),
                    comparison: procedures!(@comparison $($symbol)*),
                    executable: procedures!(@executable $entry),
                    support_only: procedures!(@support $entry),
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

/// The callback receives the complete list, so each consumer can generate a
/// single exhaustive OID match. Handler names resolve only in sql-function.
#[macro_export]
macro_rules! builtin_procedures {
    ($callback:ident) => {
        $callback! {
            // Session functions
            PG_BACKEND_PID = 2026: pg_backend_pid() -> INT4, null Strict, Stable, Never, scalar(pg_backend_pid);
            CURRENT_SETTING = 2077: current_setting(TEXT) -> TEXT, null Strict, Stable, Always, scalar(current_setting);
            CURRENT_SETTING_MISSING_OK = 3294: current_setting(TEXT, BOOL) -> TEXT, null Strict, Stable, Always, scalar(current_setting_missing_ok);
            SET_CONFIG = 2078: set_config(TEXT, TEXT, BOOL) -> TEXT, null CalledOnNullInput, Volatile, Always, scalar(set_config);
            PG_ISOLATION_TEST_SESSION_IS_BLOCKED = 3378: pg_isolation_test_session_is_blocked(INT4, INT4_ARRAY) -> BOOL, null Strict, Volatile, Propagate, scalar(pg_isolation_test_session_is_blocked);

            // Aggregates and window functions
            COUNT_STAR = 2803: count() -> INT8, kind Aggregate, null CalledOnNullInput, Immutable, Never, aggregate;
            COUNT_ANY = 2147: count(ANY) -> INT8, kind Aggregate, null CalledOnNullInput, Immutable, Never, aggregate;
            SUM_INT2 = 2109: sum(INT2) -> INT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            SUM_INT4 = 2108: sum(INT4) -> INT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            SUM_INT8 = 2107: sum(INT8) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            SUM_FLOAT4 = 2110: sum(FLOAT4) -> FLOAT4, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            SUM_FLOAT8 = 2111: sum(FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            SUM_NUMERIC = 2114: sum(NUMERIC) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            ROW_NUMBER = 3100: row_number() -> INT8, kind Window, null CalledOnNullInput, Immutable, Never, window(row_number);

            // Scalar functions
            CONCAT = 3058: concat(ANY) -> TEXT, variadic ANY, null CalledOnNullInput, Stable, Never, scalar(concat_values);
            CURRENT_SCHEMA = 1402: current_schema() -> NAME, null Strict, Stable, Always, scalar(current_schema);
            PG_TYPEOF = 1619: pg_typeof(ANY) -> REGTYPE, null CalledOnNullInput, Stable, Never, scalar(pg_typeof);
            OCTET_LENGTH_BYTEA = 720: octet_length(BYTEA) -> INT4, null Strict, Immutable, Propagate, scalar(octets);
            LOWER = 870: lower(TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(lower);
            UPPER = 871: upper(TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(upper);
            SUBSTR_TEXT_INT4_INT4 = 877: substr(TEXT, INT4, INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(substr_length);
            SUBSTR_TEXT_INT4 = 883: substr(TEXT, INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(substr_from);
            SUBSTRING_TEXT_INT4_INT4 = 936: substring(TEXT, INT4, INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(substr_length);
            SUBSTRING_TEXT_INT4 = 937: substring(TEXT, INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(substr_from);
            LENGTH_TEXT = 1317: length(TEXT) -> INT4, null Strict, Immutable, Propagate, scalar(length);
            LENGTH_BPCHAR = 1318: length(BPCHAR) -> INT4, null Strict, Immutable, Propagate, scalar(length);
            CHAR_LENGTH_BPCHAR = 1372: char_length(BPCHAR) -> INT4, null Strict, Immutable, Propagate, scalar(length);
            OCTET_LENGTH_TEXT = 1374: octet_length(TEXT) -> INT4, null Strict, Immutable, Propagate, scalar(octets);
            OCTET_LENGTH_BPCHAR = 1375: octet_length(BPCHAR) -> INT4, null Strict, Immutable, Propagate, scalar(octets);
            CHAR_LENGTH_TEXT = 1381: char_length(TEXT) -> INT4, null Strict, Immutable, Propagate, scalar(length);
            ROUND_FLOAT8 = 1342: round(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(round);
            TRUNC_FLOAT8 = 1343: trunc(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(trunc);
            SQRT_FLOAT8 = 1344: sqrt(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(square_root);
            SIGN_NUMERIC = 1706: sign(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(sign);
            ROUND_NUMERIC_INT4 = 1707: round(NUMERIC, INT4) -> NUMERIC, null Strict, Immutable, Propagate, scalar(round_scale);
            ROUND_NUMERIC = 1708: round(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(round);
            TRUNC_NUMERIC_INT4 = 1709: trunc(NUMERIC, INT4) -> NUMERIC, null Strict, Immutable, Propagate, scalar(trunc_scale);
            TRUNC_NUMERIC = 1710: trunc(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(trunc);
            CEIL_NUMERIC = 1711: ceil(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(ceil);
            FLOOR_NUMERIC = 1712: floor(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(floor);
            SQRT_NUMERIC = 1730: sqrt(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(square_root);
            CEILING_NUMERIC = 2167: ceiling(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(ceil);
            CEIL_FLOAT8 = 2308: ceil(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(ceil);
            FLOOR_FLOAT8 = 2309: floor(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(floor);
            SIGN_FLOAT8 = 2310: sign(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(sign);
            CEILING_FLOAT8 = 2320: ceiling(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(ceil);
            ABS_FLOAT4 = 1394: abs(FLOAT4) -> FLOAT4, null Strict, Immutable, Propagate, scalar(abs);
            ABS_FLOAT8 = 1395: abs(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(abs);
            ABS_INT8 = 1396: abs(INT8) -> INT8, null Strict, Immutable, Propagate, scalar(abs);
            ABS_INT4 = 1397: abs(INT4) -> INT4, null Strict, Immutable, Propagate, scalar(abs);
            ABS_INT2 = 1398: abs(INT2) -> INT2, null Strict, Immutable, Propagate, scalar(abs);
            ABS_NUMERIC = 1705: abs(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(abs);
            LENGTH_BYTEA = 2010: length(BYTEA) -> INT4, null Strict, Immutable, Propagate, scalar(octets);

            // Local compatibility functions below the first user OID
            CHARSET = 16382: charset(ANY) -> TEXT, null CalledOnNullInput, Immutable, Always, scalar(charset), collation Default;
            COLLATION = 16383: collation(ANY) -> TEXT, null CalledOnNullInput, Immutable, Always, scalar(collation), collation Default;

            // Type conversions
            INT2_FROM_INT8 = 714: int2(INT8) -> INT2, null Strict, Immutable, Propagate, scalar(convert);
            INT4_FROM_INT8 = 480: int4(INT8) -> INT4, null Strict, Immutable, Propagate, scalar(convert);
            FLOAT4_FROM_INT8 = 652: float4(INT8) -> FLOAT4, null Strict, Immutable, Propagate, scalar(convert);
            FLOAT8_FROM_INT8 = 482: float8(INT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(convert);
            NUMERIC_FROM_INT8 = 1781: numeric(INT8) -> NUMERIC, null Strict, Immutable, Propagate, scalar(convert);
            INT8_FROM_INT2 = 754: int8(INT2) -> INT8, null Strict, Immutable, Propagate, scalar(convert);
            INT4_FROM_INT2 = 313: int4(INT2) -> INT4, null Strict, Immutable, Propagate, scalar(convert);
            FLOAT4_FROM_INT2 = 236: float4(INT2) -> FLOAT4, null Strict, Immutable, Propagate, scalar(convert);
            FLOAT8_FROM_INT2 = 235: float8(INT2) -> FLOAT8, null Strict, Immutable, Propagate, scalar(convert);
            NUMERIC_FROM_INT2 = 1782: numeric(INT2) -> NUMERIC, null Strict, Immutable, Propagate, scalar(convert);
            INT8_FROM_INT4 = 481: int8(INT4) -> INT8, null Strict, Immutable, Propagate, scalar(convert);
            INT2_FROM_INT4 = 314: int2(INT4) -> INT2, null Strict, Immutable, Propagate, scalar(convert);
            FLOAT4_FROM_INT4 = 318: float4(INT4) -> FLOAT4, null Strict, Immutable, Propagate, scalar(convert);
            FLOAT8_FROM_INT4 = 316: float8(INT4) -> FLOAT8, null Strict, Immutable, Propagate, scalar(convert);
            NUMERIC_FROM_INT4 = 1740: numeric(INT4) -> NUMERIC, null Strict, Immutable, Propagate, scalar(convert);
            INT8_FROM_FLOAT4 = 653: int8(FLOAT4) -> INT8, null Strict, Immutable, Propagate, scalar(convert);
            INT2_FROM_FLOAT4 = 238: int2(FLOAT4) -> INT2, null Strict, Immutable, Propagate, scalar(convert);
            INT4_FROM_FLOAT4 = 319: int4(FLOAT4) -> INT4, null Strict, Immutable, Propagate, scalar(convert);
            FLOAT8_FROM_FLOAT4 = 311: float8(FLOAT4) -> FLOAT8, null Strict, Immutable, Propagate, scalar(convert);
            NUMERIC_FROM_FLOAT4 = 1742: numeric(FLOAT4) -> NUMERIC, null Strict, Immutable, Propagate, scalar(convert);
            INT8_FROM_FLOAT8 = 483: int8(FLOAT8) -> INT8, null Strict, Immutable, Propagate, scalar(convert);
            INT2_FROM_FLOAT8 = 237: int2(FLOAT8) -> INT2, null Strict, Immutable, Propagate, scalar(convert);
            INT4_FROM_FLOAT8 = 317: int4(FLOAT8) -> INT4, null Strict, Immutable, Propagate, scalar(convert);
            FLOAT4_FROM_FLOAT8 = 312: float4(FLOAT8) -> FLOAT4, null Strict, Immutable, Propagate, scalar(convert);
            NUMERIC_FROM_FLOAT8 = 1743: numeric(FLOAT8) -> NUMERIC, null Strict, Immutable, Propagate, scalar(convert);
            INT8_FROM_NUMERIC = 1779: int8(NUMERIC) -> INT8, null Strict, Immutable, Propagate, scalar(convert);
            INT2_FROM_NUMERIC = 1783: int2(NUMERIC) -> INT2, null Strict, Immutable, Propagate, scalar(convert);
            INT4_FROM_NUMERIC = 1744: int4(NUMERIC) -> INT4, null Strict, Immutable, Propagate, scalar(convert);
            FLOAT4_FROM_NUMERIC = 1745: float4(NUMERIC) -> FLOAT4, null Strict, Immutable, Propagate, scalar(convert);
            FLOAT8_FROM_NUMERIC = 1746: float8(NUMERIC) -> FLOAT8, null Strict, Immutable, Propagate, scalar(convert);
            BOOL_FROM_INT4 = 2557: bool(INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(convert);
            INT4_FROM_BOOL = 2558: int4(BOOL) -> INT4, null Strict, Immutable, Propagate, scalar(convert);
            OID_FROM_INT8 = 1287: oid(INT8) -> OID, null Strict, Immutable, Propagate, scalar(convert);
            INT8_FROM_OID = 1288: int8(OID) -> INT8, null Strict, Immutable, Propagate, scalar(convert);
            TEXT_FROM_BPCHAR = 401: text(BPCHAR) -> TEXT, null Strict, Immutable, Propagate, scalar(convert);
            TEXT_FROM_CHAR = 946: text(CHAR) -> TEXT, null Strict, Immutable, Propagate, scalar(convert);
            BPCHAR_FROM_CHAR = 860: bpchar(CHAR) -> BPCHAR, null Strict, Immutable, Propagate, scalar(convert);
            TEXT_FROM_NAME = 406: text(NAME) -> TEXT, null Strict, Immutable, Propagate, scalar(convert);
            BPCHAR_FROM_NAME = 408: bpchar(NAME) -> BPCHAR, null Strict, Immutable, Propagate, scalar(convert);
            VARCHAR_FROM_NAME = 1401: varchar(NAME) -> VARCHAR, null Strict, Immutable, Propagate, scalar(convert);
            CHAR_FROM_TEXT = 944: char(TEXT) -> CHAR, null Strict, Immutable, Propagate, scalar(convert);
            NAME_FROM_TEXT = 407: name(TEXT) -> NAME, null Strict, Immutable, Propagate, scalar(convert);
            NAME_FROM_BPCHAR = 409: name(BPCHAR) -> NAME, null Strict, Immutable, Propagate, scalar(convert);
            NAME_FROM_VARCHAR = 1400: name(VARCHAR) -> NAME, null Strict, Immutable, Propagate, scalar(convert);
            BYTEA_FROM_INT2 = 6367: bytea(INT2) -> BYTEA, null Strict, Immutable, Propagate, scalar(convert);
            BYTEA_FROM_INT4 = 6368: bytea(INT4) -> BYTEA, null Strict, Immutable, Propagate, scalar(convert);
            BYTEA_FROM_INT8 = 6369: bytea(INT8) -> BYTEA, null Strict, Immutable, Propagate, scalar(convert);
            INT2_FROM_BYTEA = 6370: int2(BYTEA) -> INT2, null Strict, Immutable, Propagate, scalar(convert);
            INT4_FROM_BYTEA = 6371: int4(BYTEA) -> INT4, null Strict, Immutable, Propagate, scalar(convert);
            INT8_FROM_BYTEA = 6372: int8(BYTEA) -> INT8, null Strict, Immutable, Propagate, scalar(convert);
            INT4_FROM_CHAR = 77: int4(CHAR) -> INT4, null Strict, Immutable, Propagate, scalar(convert);
            CHAR_FROM_INT4 = 78: char(INT4) -> CHAR, null Strict, Immutable, Propagate, scalar(convert);
            TEXT_FROM_BOOL = 2971: text(BOOL) -> TEXT, null Strict, Immutable, Propagate, scalar(convert);
            BPCHAR_TYPMOD = 668: bpchar(BPCHAR, INT4, BOOL) -> BPCHAR, null Strict, Immutable, Propagate, scalar(convert);
            VARCHAR_TYPMOD = 669: varchar(VARCHAR, INT4, BOOL) -> VARCHAR, null Strict, Immutable, Propagate, scalar(convert);
            NUMERIC_TYPMOD = 1703: numeric(NUMERIC, INT4) -> NUMERIC, null Strict, Immutable, Propagate, scalar(convert);

            // Aggregate support functions
            INT8INC = 1219: int8inc(INT8) -> INT8, null Strict, Immutable, Always, transition(increment_rows);
            INT8INC_ANY = 2804: int8inc_any(INT8, ANY) -> INT8, null Strict, Immutable, Always, transition(increment_non_null);
            INT8DEC = 3546: int8dec(INT8) -> INT8, null Strict, Immutable, Always, transition(decrement_rows);
            INT8DEC_ANY = 3547: int8dec_any(INT8, ANY) -> INT8, null Strict, Immutable, Always, transition(decrement_non_null);
            INT2_SUM = 1840: int2_sum(INT8, INT2) -> INT8, null CalledOnNullInput, Immutable, Always, transition(integer_sum);
            INT4_SUM = 1841: int4_sum(INT8, INT4) -> INT8, null CalledOnNullInput, Immutable, Always, transition(integer_sum);
            INT2_AVG_ACCUM = 1962: int2_avg_accum(INT8_ARRAY, INT2) -> INT8_ARRAY, null Strict, Immutable, Always, support;
            INT4_AVG_ACCUM = 1963: int4_avg_accum(INT8_ARRAY, INT4) -> INT8_ARRAY, null Strict, Immutable, Always, support;
            INT2_AVG_ACCUM_INV = 3570: int2_avg_accum_inv(INT8_ARRAY, INT2) -> INT8_ARRAY, null Strict, Immutable, Always, support;
            INT4_AVG_ACCUM_INV = 3571: int4_avg_accum_inv(INT8_ARRAY, INT4) -> INT8_ARRAY, null Strict, Immutable, Always, support;
            INT2INT4_SUM = 3572: int2int4_sum(INT8_ARRAY) -> INT8, null Strict, Immutable, Always, support;
            INT8_AVG_ACCUM = 2746: int8_avg_accum(INTERNAL, INT8) -> INTERNAL, null CalledOnNullInput, Immutable, Always, transition(bigint_sum);
            INT8_AVG_ACCUM_INV = 3387: int8_avg_accum_inv(INTERNAL, INT8) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            INT8_AVG_COMBINE = 2785: int8_avg_combine(INTERNAL, INTERNAL) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            INT8_AVG_SERIALIZE = 2786: int8_avg_serialize(INTERNAL) -> BYTEA, null Strict, Immutable, Always, support;
            INT8_AVG_DESERIALIZE = 2787: int8_avg_deserialize(BYTEA, INTERNAL) -> INTERNAL, null Strict, Immutable, Always, support;
            NUMERIC_POLY_SUM = 3388: numeric_poly_sum(INTERNAL) -> NUMERIC, null CalledOnNullInput, Immutable, Always, final_function(numeric_poly_sum);
            NUMERIC_AVG_ACCUM = 2858: numeric_avg_accum(INTERNAL, NUMERIC) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            NUMERIC_ACCUM_INV = 3548: numeric_accum_inv(INTERNAL, NUMERIC) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            NUMERIC_AVG_COMBINE = 3337: numeric_avg_combine(INTERNAL, INTERNAL) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            NUMERIC_AVG_SERIALIZE = 2740: numeric_avg_serialize(INTERNAL) -> BYTEA, null Strict, Immutable, Always, support;
            NUMERIC_AVG_DESERIALIZE = 2741: numeric_avg_deserialize(BYTEA, INTERNAL) -> INTERNAL, null Strict, Immutable, Always, support;
            NUMERIC_SUM = 3178: numeric_sum(INTERNAL) -> NUMERIC, null CalledOnNullInput, Immutable, Always, support;

            // Comparison operators
            FLOAT4EQ = 287: float4eq(FLOAT4, FLOAT4) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 620 Eq;
            FLOAT4NE = 288: float4ne(FLOAT4, FLOAT4) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 621 Ne;
            FLOAT4LT = 289: float4lt(FLOAT4, FLOAT4) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 622 Lt;
            FLOAT4GT = 291: float4gt(FLOAT4, FLOAT4) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 623 Gt;
            FLOAT4LE = 290: float4le(FLOAT4, FLOAT4) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 624 Le;
            FLOAT4GE = 292: float4ge(FLOAT4, FLOAT4) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 625 Ge;
            FLOAT8EQ = 293: float8eq(FLOAT8, FLOAT8) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 670 Eq;
            FLOAT8NE = 294: float8ne(FLOAT8, FLOAT8) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 671 Ne;
            FLOAT8LT = 295: float8lt(FLOAT8, FLOAT8) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 672 Lt;
            FLOAT8LE = 296: float8le(FLOAT8, FLOAT8) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 673 Le;
            FLOAT8GT = 297: float8gt(FLOAT8, FLOAT8) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 674 Gt;
            FLOAT8GE = 298: float8ge(FLOAT8, FLOAT8) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 675 Ge;
            FLOAT48EQ = 299: float48eq(FLOAT4, FLOAT8) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1120 Eq;
            FLOAT48NE = 300: float48ne(FLOAT4, FLOAT8) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1121 Ne;
            FLOAT48LT = 301: float48lt(FLOAT4, FLOAT8) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1122 Lt;
            FLOAT48GT = 303: float48gt(FLOAT4, FLOAT8) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1123 Gt;
            FLOAT48LE = 302: float48le(FLOAT4, FLOAT8) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1124 Le;
            FLOAT48GE = 304: float48ge(FLOAT4, FLOAT8) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1125 Ge;
            FLOAT84EQ = 305: float84eq(FLOAT8, FLOAT4) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1130 Eq;
            FLOAT84NE = 306: float84ne(FLOAT8, FLOAT4) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1131 Ne;
            FLOAT84LT = 307: float84lt(FLOAT8, FLOAT4) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1132 Lt;
            FLOAT84GT = 309: float84gt(FLOAT8, FLOAT4) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1133 Gt;
            FLOAT84LE = 308: float84le(FLOAT8, FLOAT4) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1134 Le;
            FLOAT84GE = 310: float84ge(FLOAT8, FLOAT4) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1135 Ge;
            NUMERIC_EQ = 1718: numeric_eq(NUMERIC, NUMERIC) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1752 Eq;
            NUMERIC_NE = 1719: numeric_ne(NUMERIC, NUMERIC) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1753 Ne;
            NUMERIC_LT = 1722: numeric_lt(NUMERIC, NUMERIC) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1754 Lt;
            NUMERIC_LE = 1723: numeric_le(NUMERIC, NUMERIC) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1755 Le;
            NUMERIC_GT = 1720: numeric_gt(NUMERIC, NUMERIC) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1756 Gt;
            NUMERIC_GE = 1721: numeric_ge(NUMERIC, NUMERIC) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1757 Ge;
            BOOLEQ = 60: booleq(BOOL, BOOL) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 91 Eq;
            BOOLNE = 84: boolne(BOOL, BOOL) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 85 Ne;
            BOOLLT = 56: boollt(BOOL, BOOL) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 58 Lt;
            BOOLLE = 1691: boolle(BOOL, BOOL) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1694 Le;
            BOOLGT = 57: boolgt(BOOL, BOOL) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 59 Gt;
            BOOLGE = 1692: boolge(BOOL, BOOL) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1695 Ge;
            BYTEAEQ = 1948: byteaeq(BYTEA, BYTEA) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1955 Eq;
            BYTEANE = 1953: byteane(BYTEA, BYTEA) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1956 Ne;
            BYTEALT = 1949: bytealt(BYTEA, BYTEA) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1957 Lt;
            BYTEALE = 1950: byteale(BYTEA, BYTEA) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1958 Le;
            BYTEAGT = 1951: byteagt(BYTEA, BYTEA) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1959 Gt;
            BYTEAGE = 1952: byteage(BYTEA, BYTEA) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1960 Ge;
            CHAREQ = 61: chareq(CHAR, CHAR) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 92 Eq;
            CHARNE = 70: charne(CHAR, CHAR) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 630 Ne;
            CHARLT = 1246: charlt(CHAR, CHAR) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 631 Lt;
            CHARLE = 72: charle(CHAR, CHAR) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 632 Le;
            CHARGT = 73: chargt(CHAR, CHAR) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 633 Gt;
            CHARGE = 74: charge(CHAR, CHAR) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 634 Ge;
            NAMEEQ = 62: nameeq(NAME, NAME) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 93 Eq;
            NAMENE = 659: namene(NAME, NAME) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 643 Ne;
            NAMELT = 655: namelt(NAME, NAME) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 660 Lt;
            NAMELE = 656: namele(NAME, NAME) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 661 Le;
            NAMEGT = 657: namegt(NAME, NAME) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 662 Gt;
            NAMEGE = 658: namege(NAME, NAME) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 663 Ge;
            INT8EQ = 467: int8eq(INT8, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 410 Eq;
            INT8NE = 468: int8ne(INT8, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 411 Ne;
            INT8LT = 469: int8lt(INT8, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 412 Lt;
            INT8LE = 471: int8le(INT8, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 414 Le;
            INT8GT = 470: int8gt(INT8, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 413 Gt;
            INT8GE = 472: int8ge(INT8, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 415 Ge;
            INT2EQ = 63: int2eq(INT2, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 94 Eq;
            INT2NE = 145: int2ne(INT2, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 519 Ne;
            INT2LT = 64: int2lt(INT2, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 95 Lt;
            INT2LE = 148: int2le(INT2, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 522 Le;
            INT2GT = 146: int2gt(INT2, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 520 Gt;
            INT2GE = 151: int2ge(INT2, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 524 Ge;
            INT4EQ = 65: int4eq(INT4, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 96 Eq;
            INT4NE = 144: int4ne(INT4, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 518 Ne;
            INT4LT = 66: int4lt(INT4, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 97 Lt;
            INT4LE = 149: int4le(INT4, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 523 Le;
            INT4GT = 147: int4gt(INT4, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 521 Gt;
            INT4GE = 150: int4ge(INT4, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 525 Ge;
            TEXTEQ = 67: texteq(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 98 Eq;
            TEXTNE = 157: textne(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 531 Ne;
            TEXT_LT = 740: text_lt(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 664 Lt;
            TEXT_LE = 741: text_le(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 665 Le;
            TEXT_GT = 742: text_gt(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 666 Gt;
            TEXT_GE = 743: text_ge(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 667 Ge;
            OIDEQ = 184: oideq(OID, OID) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 607 Eq;
            OIDNE = 185: oidne(OID, OID) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 608 Ne;
            OIDLT = 716: oidlt(OID, OID) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 609 Lt;
            OIDLE = 717: oidle(OID, OID) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 611 Le;
            OIDGT = 1638: oidgt(OID, OID) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 610 Gt;
            OIDGE = 1639: oidge(OID, OID) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 612 Ge;
            BPCHAREQ = 1048: bpchareq(BPCHAR, BPCHAR) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1054 Eq;
            BPCHARNE = 1053: bpcharne(BPCHAR, BPCHAR) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1057 Ne;
            BPCHARLT = 1049: bpcharlt(BPCHAR, BPCHAR) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1058 Lt;
            BPCHARLE = 1050: bpcharle(BPCHAR, BPCHAR) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1059 Le;
            BPCHARGT = 1051: bpchargt(BPCHAR, BPCHAR) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1060 Gt;
            BPCHARGE = 1052: bpcharge(BPCHAR, BPCHAR) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1061 Ge;
            INT82EQ = 1856: int82eq(INT8, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1868 Eq;
            INT82NE = 1857: int82ne(INT8, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1869 Ne;
            INT82LT = 1858: int82lt(INT8, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1870 Lt;
            INT82LE = 1860: int82le(INT8, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1872 Le;
            INT82GT = 1859: int82gt(INT8, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1871 Gt;
            INT82GE = 1861: int82ge(INT8, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1873 Ge;
            INT84EQ = 474: int84eq(INT8, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 416 Eq;
            INT84NE = 475: int84ne(INT8, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 417 Ne;
            INT84LT = 476: int84lt(INT8, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 418 Lt;
            INT84LE = 478: int84le(INT8, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 420 Le;
            INT84GT = 477: int84gt(INT8, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 419 Gt;
            INT84GE = 479: int84ge(INT8, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 430 Ge;
            INT28EQ = 1850: int28eq(INT2, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1862 Eq;
            INT28NE = 1851: int28ne(INT2, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1863 Ne;
            INT28LT = 1852: int28lt(INT2, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1864 Lt;
            INT28LE = 1854: int28le(INT2, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1866 Le;
            INT28GT = 1853: int28gt(INT2, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1865 Gt;
            INT28GE = 1855: int28ge(INT2, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1867 Ge;
            INT24EQ = 158: int24eq(INT2, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 532 Eq;
            INT24NE = 164: int24ne(INT2, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 538 Ne;
            INT24LT = 160: int24lt(INT2, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 534 Lt;
            INT24LE = 166: int24le(INT2, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 540 Le;
            INT24GT = 162: int24gt(INT2, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 536 Gt;
            INT24GE = 168: int24ge(INT2, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 542 Ge;
            INT48EQ = 852: int48eq(INT4, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 15 Eq;
            INT48NE = 853: int48ne(INT4, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 36 Ne;
            INT48LT = 854: int48lt(INT4, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 37 Lt;
            INT48LE = 856: int48le(INT4, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 80 Le;
            INT48GT = 855: int48gt(INT4, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 76 Gt;
            INT48GE = 857: int48ge(INT4, INT8) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 82 Ge;
            INT42EQ = 159: int42eq(INT4, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 533 Eq;
            INT42NE = 165: int42ne(INT4, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 539 Ne;
            INT42LT = 161: int42lt(INT4, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 535 Lt;
            INT42LE = 167: int42le(INT4, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 541 Le;
            INT42GT = 163: int42gt(INT4, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 537 Gt;
            INT42GE = 169: int42ge(INT4, INT2) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 543 Ge;

            // Arithmetic operators
            INT8MOD = 945: int8mod(INT8, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(modulo), operator 439 "%";
            INT4MUL = 141: int4mul(INT4, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(multiply), operator 514 "*";
            INT2MUL = 152: int2mul(INT2, INT2) -> INT2, null Strict, Immutable, Propagate, scalar(multiply), operator 526 "*";
            INT2DIV = 153: int2div(INT2, INT2) -> INT2, null Strict, Immutable, Propagate, scalar(divide), operator 527 "/";
            INT4DIV = 154: int4div(INT4, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(divide), operator 528 "/";
            INT2MOD = 155: int2mod(INT2, INT2) -> INT2, null Strict, Immutable, Propagate, scalar(modulo), operator 529 "%";
            INT4MOD = 156: int4mod(INT4, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(modulo), operator 530 "%";
            INT24MUL = 170: int24mul(INT2, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(multiply), operator 544 "*";
            INT42MUL = 171: int42mul(INT4, INT2) -> INT4, null Strict, Immutable, Propagate, scalar(multiply), operator 545 "*";
            INT24DIV = 172: int24div(INT2, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(divide), operator 546 "/";
            INT42DIV = 173: int42div(INT4, INT2) -> INT4, null Strict, Immutable, Propagate, scalar(divide), operator 547 "/";
            INT2PL = 176: int2pl(INT2, INT2) -> INT2, null Strict, Immutable, Propagate, scalar(add), operator 550 "+";
            INT4PL = 177: int4pl(INT4, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(add), operator 551 "+";
            INT24PL = 178: int24pl(INT2, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(add), operator 552 "+";
            INT42PL = 179: int42pl(INT4, INT2) -> INT4, null Strict, Immutable, Propagate, scalar(add), operator 553 "+";
            INT2MI = 180: int2mi(INT2, INT2) -> INT2, null Strict, Immutable, Propagate, scalar(subtract), operator 554 "-";
            INT4MI = 181: int4mi(INT4, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(subtract), operator 555 "-";
            INT24MI = 182: int24mi(INT2, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(subtract), operator 556 "-";
            INT42MI = 183: int42mi(INT4, INT2) -> INT4, null Strict, Immutable, Propagate, scalar(subtract), operator 557 "-";
            INT8PL = 463: int8pl(INT8, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(add), operator 684 "+";
            INT8MI = 464: int8mi(INT8, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(subtract), operator 685 "-";
            INT8MUL = 465: int8mul(INT8, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(multiply), operator 686 "*";
            INT8DIV = 466: int8div(INT8, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(divide), operator 687 "/";
            INT84PL = 1274: int84pl(INT8, INT4) -> INT8, null Strict, Immutable, Propagate, scalar(add), operator 688 "+";
            INT84MI = 1275: int84mi(INT8, INT4) -> INT8, null Strict, Immutable, Propagate, scalar(subtract), operator 689 "-";
            INT84MUL = 1276: int84mul(INT8, INT4) -> INT8, null Strict, Immutable, Propagate, scalar(multiply), operator 690 "*";
            INT84DIV = 1277: int84div(INT8, INT4) -> INT8, null Strict, Immutable, Propagate, scalar(divide), operator 691 "/";
            INT48PL = 1278: int48pl(INT4, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(add), operator 692 "+";
            INT48MI = 1279: int48mi(INT4, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(subtract), operator 693 "-";
            INT48MUL = 1280: int48mul(INT4, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(multiply), operator 694 "*";
            INT48DIV = 1281: int48div(INT4, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(divide), operator 695 "/";
            INT82PL = 837: int82pl(INT8, INT2) -> INT8, null Strict, Immutable, Propagate, scalar(add), operator 818 "+";
            INT82MI = 838: int82mi(INT8, INT2) -> INT8, null Strict, Immutable, Propagate, scalar(subtract), operator 819 "-";
            INT82MUL = 839: int82mul(INT8, INT2) -> INT8, null Strict, Immutable, Propagate, scalar(multiply), operator 820 "*";
            INT82DIV = 840: int82div(INT8, INT2) -> INT8, null Strict, Immutable, Propagate, scalar(divide), operator 821 "/";
            INT28PL = 841: int28pl(INT2, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(add), operator 822 "+";
            INT28MI = 942: int28mi(INT2, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(subtract), operator 823 "-";
            INT28MUL = 943: int28mul(INT2, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(multiply), operator 824 "*";
            INT28DIV = 948: int28div(INT2, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(divide), operator 825 "/";
            FLOAT4PL = 204: float4pl(FLOAT4, FLOAT4) -> FLOAT4, null Strict, Immutable, Propagate, scalar(add), operator 586 "+";
            FLOAT4MI = 205: float4mi(FLOAT4, FLOAT4) -> FLOAT4, null Strict, Immutable, Propagate, scalar(subtract), operator 587 "-";
            FLOAT4DIV = 203: float4div(FLOAT4, FLOAT4) -> FLOAT4, null Strict, Immutable, Propagate, scalar(divide), operator 588 "/";
            FLOAT4MUL = 202: float4mul(FLOAT4, FLOAT4) -> FLOAT4, null Strict, Immutable, Propagate, scalar(multiply), operator 589 "*";
            FLOAT8PL = 218: float8pl(FLOAT8, FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(add), operator 591 "+";
            FLOAT8MI = 219: float8mi(FLOAT8, FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(subtract), operator 592 "-";
            FLOAT8DIV = 217: float8div(FLOAT8, FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(divide), operator 593 "/";
            FLOAT8MUL = 216: float8mul(FLOAT8, FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(multiply), operator 594 "*";
            FLOAT48PL = 281: float48pl(FLOAT4, FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(add), operator 1116 "+";
            FLOAT48MI = 282: float48mi(FLOAT4, FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(subtract), operator 1117 "-";
            FLOAT48DIV = 280: float48div(FLOAT4, FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(divide), operator 1118 "/";
            FLOAT48MUL = 279: float48mul(FLOAT4, FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(multiply), operator 1119 "*";
            FLOAT84PL = 285: float84pl(FLOAT8, FLOAT4) -> FLOAT8, null Strict, Immutable, Propagate, scalar(add), operator 1126 "+";
            FLOAT84MI = 286: float84mi(FLOAT8, FLOAT4) -> FLOAT8, null Strict, Immutable, Propagate, scalar(subtract), operator 1127 "-";
            FLOAT84DIV = 284: float84div(FLOAT8, FLOAT4) -> FLOAT8, null Strict, Immutable, Propagate, scalar(divide), operator 1128 "/";
            FLOAT84MUL = 283: float84mul(FLOAT8, FLOAT4) -> FLOAT8, null Strict, Immutable, Propagate, scalar(multiply), operator 1129 "*";
            NUMERIC_ADD = 1724: numeric_add(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(add), operator 1758 "+";
            NUMERIC_SUB = 1725: numeric_sub(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(subtract), operator 1759 "-";
            NUMERIC_MUL = 1726: numeric_mul(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(multiply), operator 1760 "*";
            NUMERIC_DIV = 1727: numeric_div(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(divide), operator 1761 "/";
            NUMERIC_MOD = 1729: numeric_mod(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(modulo), operator 1762 "%";

            // Concatenation
            TEXTCAT = 1258: textcat(TEXT, TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(concat), operator 654 "||";

            // Unary operators
            INT2UM = 213: int2um(INT2) -> INT2, null Strict, Immutable, Propagate, scalar(negate), operator 559 "-";
            INT2UP = 1911: int2up(INT2) -> INT2, null Strict, Immutable, Propagate, scalar(identity), operator 1917 "+";
            INT4UM = 212: int4um(INT4) -> INT4, null Strict, Immutable, Propagate, scalar(negate), operator 558 "-";
            INT4UP = 1912: int4up(INT4) -> INT4, null Strict, Immutable, Propagate, scalar(identity), operator 1918 "+";
            INT8UM = 462: int8um(INT8) -> INT8, null Strict, Immutable, Propagate, scalar(negate), operator 484 "-";
            INT8UP = 1910: int8up(INT8) -> INT8, null Strict, Immutable, Propagate, scalar(identity), operator 1916 "+";
            FLOAT4UM = 206: float4um(FLOAT4) -> FLOAT4, null Strict, Immutable, Propagate, scalar(negate), operator 584 "-";
            FLOAT4UP = 1913: float4up(FLOAT4) -> FLOAT4, null Strict, Immutable, Propagate, scalar(identity), operator 1919 "+";
            FLOAT8UM = 220: float8um(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(negate), operator 585 "-";
            FLOAT8UP = 1914: float8up(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(identity), operator 1920 "+";
            NUMERIC_UMINUS = 1771: numeric_uminus(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(negate), operator 1751 "-";
            NUMERIC_UPLUS = 1915: numeric_uplus(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(identity), operator 1921 "+";

            // Overloads that participate in SQL resolution and regproc name
            // qualification, even without local value representations.
            BOOL_FROM_JSONB = 3556: bool(JSONB) -> BOOL, null Strict, Immutable, Always, declaration_only;
            LOWER_RANGE = 3848: lower(ANY_RANGE) -> ANY_ELEMENT, null Strict, Immutable, Always, declaration_only;
            UPPER_RANGE = 3849: upper(ANY_RANGE) -> ANY_ELEMENT, null Strict, Immutable, Always, declaration_only;
            LOWER_MULTIRANGE = 4235: lower(ANY_MULTIRANGE) -> ANY_ELEMENT, null Strict, Immutable, Always, declaration_only;
            UPPER_MULTIRANGE = 4236: upper(ANY_MULTIRANGE) -> ANY_ELEMENT, null Strict, Immutable, Always, declaration_only;

            // Additional overloads used during operator resolution
            POINT_ADD = 1441: point_add(POINT, POINT) -> POINT, null Strict, Immutable, Always, declaration_only, operator 731 "+";
            POINT_SUB = 1442: point_sub(POINT, POINT) -> POINT, null Strict, Immutable, Always, declaration_only, operator 732 "-";
            POINT_MUL = 1443: point_mul(POINT, POINT) -> POINT, null Strict, Immutable, Always, declaration_only, operator 733 "*";
            POINT_DIV = 1444: point_div(POINT, POINT) -> POINT, null Strict, Immutable, Always, declaration_only, operator 734 "/";
            PATH_ADD = 1435: path_add(PATH, PATH) -> PATH, null Strict, Immutable, Always, declaration_only, operator 735 "+";
            PATH_ADD_PT = 1436: path_add_pt(PATH, POINT) -> PATH, null Strict, Immutable, Always, declaration_only, operator 736 "+";
            PATH_SUB_PT = 1437: path_sub_pt(PATH, POINT) -> PATH, null Strict, Immutable, Always, declaration_only, operator 737 "-";
            PATH_MUL_PT = 1438: path_mul_pt(PATH, POINT) -> PATH, null Strict, Immutable, Always, declaration_only, operator 738 "*";
            PATH_DIV_PT = 1439: path_div_pt(PATH, POINT) -> PATH, null Strict, Immutable, Always, declaration_only, operator 739 "/";
            BOX_ADD = 1422: box_add(BOX, POINT) -> BOX, null Strict, Immutable, Always, declaration_only, operator 804 "+";
            BOX_SUB = 1423: box_sub(BOX, POINT) -> BOX, null Strict, Immutable, Always, declaration_only, operator 805 "-";
            BOX_MUL = 1424: box_mul(BOX, POINT) -> BOX, null Strict, Immutable, Always, declaration_only, operator 806 "*";
            BOX_DIV = 1425: box_div(BOX, POINT) -> BOX, null Strict, Immutable, Always, declaration_only, operator 807 "/";
            CASH_MUL_FLT4 = 846: cash_mul_flt4(MONEY, FLOAT4) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 843 "*";
            CASH_DIV_FLT4 = 847: cash_div_flt4(MONEY, FLOAT4) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 844 "/";
            FLT4_MUL_CASH = 848: flt4_mul_cash(FLOAT4, MONEY) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 845 "*";
            CASH_PL = 894: cash_pl(MONEY, MONEY) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 906 "+";
            CASH_MI = 895: cash_mi(MONEY, MONEY) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 907 "-";
            CASH_MUL_FLT8 = 896: cash_mul_flt8(MONEY, FLOAT8) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 908 "*";
            CASH_DIV_FLT8 = 897: cash_div_flt8(MONEY, FLOAT8) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 909 "/";
            CASH_MUL_INT4 = 864: cash_mul_int4(MONEY, INT4) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 912 "*";
            CASH_DIV_INT4 = 865: cash_div_int4(MONEY, INT4) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 913 "/";
            CASH_MUL_INT2 = 866: cash_mul_int2(MONEY, INT2) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 914 "*";
            CASH_DIV_INT2 = 867: cash_div_int2(MONEY, INT2) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 915 "/";
            FLT8_MUL_CASH = 919: flt8_mul_cash(FLOAT8, MONEY) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 916 "*";
            INT4_MUL_CASH = 862: int4_mul_cash(INT4, MONEY) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 917 "*";
            INT2_MUL_CASH = 863: int2_mul_cash(INT2, MONEY) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 918 "*";
            ACLINSERT = 1035: aclinsert(ACLITEM_ARRAY, ACLITEM) -> ACLITEM_ARRAY, null Strict, Immutable, Always, declaration_only, operator 966 "+";
            ACLREMOVE = 1036: aclremove(ACLITEM_ARRAY, ACLITEM) -> ACLITEM_ARRAY, null Strict, Immutable, Always, declaration_only, operator 967 "-";
            DATE_PL_INTERVAL = 2071: date_pl_interval(DATE, INTERVAL) -> TIMESTAMP, null Strict, Immutable, Always, declaration_only, operator 1076 "+";
            DATE_MI_INTERVAL = 2072: date_mi_interval(DATE, INTERVAL) -> TIMESTAMP, null Strict, Immutable, Always, declaration_only, operator 1077 "-";
            DATE_MI = 1140: date_mi(DATE, DATE) -> INT4, null Strict, Immutable, Always, declaration_only, operator 1099 "-";
            DATE_PLI = 1141: date_pli(DATE, INT4) -> DATE, null Strict, Immutable, Always, declaration_only, operator 1100 "+";
            DATE_MII = 1142: date_mii(DATE, INT4) -> DATE, null Strict, Immutable, Always, declaration_only, operator 1101 "-";
            TIMESTAMPTZ_PL_INTERVAL = 1189: timestamptz_pl_interval(TIMESTAMP_WITH_TIME_ZONE, INTERVAL) -> TIMESTAMP_WITH_TIME_ZONE, null Strict, Stable, Always, declaration_only, operator 1327 "+";
            TIMESTAMPTZ_MI = 1188: timestamptz_mi(TIMESTAMP_WITH_TIME_ZONE, TIMESTAMP_WITH_TIME_ZONE) -> INTERVAL, null Strict, Immutable, Always, declaration_only, operator 1328 "-";
            TIMESTAMPTZ_MI_INTERVAL = 1190: timestamptz_mi_interval(TIMESTAMP_WITH_TIME_ZONE, INTERVAL) -> TIMESTAMP_WITH_TIME_ZONE, null Strict, Stable, Always, declaration_only, operator 1329 "-";
            INTERVAL_UM = 1168: interval_um(INTERVAL) -> INTERVAL, null Strict, Immutable, Always, declaration_only, operator 1336 "-";
            INTERVAL_PL = 1169: interval_pl(INTERVAL, INTERVAL) -> INTERVAL, null Strict, Immutable, Always, declaration_only, operator 1337 "+";
            INTERVAL_MI = 1170: interval_mi(INTERVAL, INTERVAL) -> INTERVAL, null Strict, Immutable, Always, declaration_only, operator 1338 "-";
            DATETIME_PL = 1272: datetime_pl(DATE, TIME) -> TIMESTAMP, null Strict, Immutable, Always, declaration_only, operator 1360 "+";
            DATETIMETZ_PL = 1297: datetimetz_pl(DATE, TIME_WITH_TIME_ZONE) -> TIMESTAMP_WITH_TIME_ZONE, null Strict, Immutable, Always, declaration_only, operator 1361 "+";
            TIMEDATE_PL = 1296: timedate_pl(TIME, DATE) -> TIMESTAMP, null Strict, Immutable, Always, declaration_only, operator 1363 "+";
            TIMETZDATE_PL = 1298: timetzdate_pl(TIME_WITH_TIME_ZONE, DATE) -> TIMESTAMP_WITH_TIME_ZONE, null Strict, Immutable, Always, declaration_only, operator 1366 "+";
            TIME_MI_TIME = 1690: time_mi_time(TIME, TIME) -> INTERVAL, null Strict, Immutable, Always, declaration_only, operator 1399 "-";
            CIRCLE_ADD_PT = 1146: circle_add_pt(CIRCLE, POINT) -> CIRCLE, null Strict, Immutable, Always, declaration_only, operator 1516 "+";
            CIRCLE_SUB_PT = 1147: circle_sub_pt(CIRCLE, POINT) -> CIRCLE, null Strict, Immutable, Always, declaration_only, operator 1517 "-";
            CIRCLE_MUL_PT = 1148: circle_mul_pt(CIRCLE, POINT) -> CIRCLE, null Strict, Immutable, Always, declaration_only, operator 1518 "*";
            CIRCLE_DIV_PT = 1149: circle_div_pt(CIRCLE, POINT) -> CIRCLE, null Strict, Immutable, Always, declaration_only, operator 1519 "/";
            INTERVAL_MUL = 1618: interval_mul(INTERVAL, FLOAT8) -> INTERVAL, null Strict, Immutable, Always, declaration_only, operator 1583 "*";
            MUL_D_INTERVAL = 1624: mul_d_interval(FLOAT8, INTERVAL) -> INTERVAL, null Strict, Immutable, Always, declaration_only, operator 1584 "*";
            INTERVAL_DIV = 1326: interval_div(INTERVAL, FLOAT8) -> INTERVAL, null Strict, Immutable, Always, declaration_only, operator 1585 "/";
            TIME_PL_INTERVAL = 1747: time_pl_interval(TIME, INTERVAL) -> TIME, null Strict, Immutable, Always, declaration_only, operator 1800 "+";
            TIME_MI_INTERVAL = 1748: time_mi_interval(TIME, INTERVAL) -> TIME, null Strict, Immutable, Always, declaration_only, operator 1801 "-";
            TIMETZ_PL_INTERVAL = 1749: timetz_pl_interval(TIME_WITH_TIME_ZONE, INTERVAL) -> TIME_WITH_TIME_ZONE, null Strict, Immutable, Always, declaration_only, operator 1802 "+";
            TIMETZ_MI_INTERVAL = 1750: timetz_mi_interval(TIME_WITH_TIME_ZONE, INTERVAL) -> TIME_WITH_TIME_ZONE, null Strict, Immutable, Always, declaration_only, operator 1803 "-";
            INTERVAL_PL_TIME = 1848: interval_pl_time(INTERVAL, TIME) -> TIME, null Strict, Immutable, Always, declaration_only, operator 1849 "+";
            TIMESTAMP_PL_INTERVAL = 2032: timestamp_pl_interval(TIMESTAMP, INTERVAL) -> TIMESTAMP, null Strict, Immutable, Always, declaration_only, operator 2066 "+";
            TIMESTAMP_MI = 2031: timestamp_mi(TIMESTAMP, TIMESTAMP) -> INTERVAL, null Strict, Immutable, Always, declaration_only, operator 2067 "-";
            TIMESTAMP_MI_INTERVAL = 2033: timestamp_mi_interval(TIMESTAMP, INTERVAL) -> TIMESTAMP, null Strict, Immutable, Always, declaration_only, operator 2068 "-";
            INTERVAL_PL_DATE = 2546: interval_pl_date(INTERVAL, DATE) -> TIMESTAMP, null Strict, Immutable, Always, declaration_only, operator 2551 "+";
            INTERVAL_PL_TIMETZ = 2547: interval_pl_timetz(INTERVAL, TIME_WITH_TIME_ZONE) -> TIME_WITH_TIME_ZONE, null Strict, Immutable, Always, declaration_only, operator 2552 "+";
            INTERVAL_PL_TIMESTAMP = 2548: interval_pl_timestamp(INTERVAL, TIMESTAMP) -> TIMESTAMP, null Strict, Immutable, Always, declaration_only, operator 2553 "+";
            INTERVAL_PL_TIMESTAMPTZ = 2549: interval_pl_timestamptz(INTERVAL, TIMESTAMP_WITH_TIME_ZONE) -> TIMESTAMP_WITH_TIME_ZONE, null Strict, Stable, Always, declaration_only, operator 2554 "+";
            INTEGER_PL_DATE = 2550: integer_pl_date(INT4, DATE) -> DATE, null Strict, Immutable, Always, declaration_only, operator 2555 "+";
            INETPL = 2630: inetpl(INET, INT8) -> INET, null Strict, Immutable, Always, declaration_only, operator 2637 "+";
            INT8PL_INET = 2631: int8pl_inet(INT8, INET) -> INET, null Strict, Immutable, Always, declaration_only, operator 2638 "+";
            INETMI_INT8 = 2632: inetmi_int8(INET, INT8) -> INET, null Strict, Immutable, Always, declaration_only, operator 2639 "-";
            INETMI = 2633: inetmi(INET, INET) -> INT8, null Strict, Immutable, Always, declaration_only, operator 2640 "-";
            PG_LSN_MI = 3237: pg_lsn_mi(PG_LSN, PG_LSN) -> NUMERIC, null Strict, Immutable, Always, declaration_only, operator 3228 "-";
            JSONB_DELETE_TEXT = 3302: jsonb_delete(JSONB, TEXT) -> JSONB, null Strict, Immutable, Always, declaration_only, operator 3285 "-";
            JSONB_DELETE_INT4 = 3303: jsonb_delete(JSONB, INT4) -> JSONB, null Strict, Immutable, Always, declaration_only, operator 3286 "-";
            CASH_MUL_INT8 = 3344: cash_mul_int8(MONEY, INT8) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 3346 "*";
            CASH_DIV_INT8 = 3345: cash_div_int8(MONEY, INT8) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 3347 "/";
            INT8_MUL_CASH = 3399: int8_mul_cash(INT8, MONEY) -> MONEY, null Strict, Immutable, Always, declaration_only, operator 3349 "*";
            JSONB_DELETE_TEXT_ARRAY = 3343: jsonb_delete(JSONB, TEXT_ARRAY) -> JSONB, variadic TEXT, null Strict, Immutable, Always, declaration_only, operator 3398 "-";
            CASH_DIV_CASH = 3822: cash_div_cash(MONEY, MONEY) -> FLOAT8, null Strict, Immutable, Always, declaration_only, operator 3825 "/";
            RANGE_UNION = 3867: range_union(ANY_RANGE, ANY_RANGE) -> ANY_RANGE, null Strict, Immutable, Always, declaration_only, operator 3898 "+";
            RANGE_MINUS = 3869: range_minus(ANY_RANGE, ANY_RANGE) -> ANY_RANGE, null Strict, Immutable, Always, declaration_only, operator 3899 "-";
            RANGE_INTERSECT = 3868: range_intersect(ANY_RANGE, ANY_RANGE) -> ANY_RANGE, null Strict, Immutable, Always, declaration_only, operator 3900 "*";
            MULTIRANGE_UNION = 4270: multirange_union(ANY_MULTIRANGE, ANY_MULTIRANGE) -> ANY_MULTIRANGE, null Strict, Immutable, Always, declaration_only, operator 4392 "+";
            MULTIRANGE_MINUS = 4271: multirange_minus(ANY_MULTIRANGE, ANY_MULTIRANGE) -> ANY_MULTIRANGE, null Strict, Immutable, Always, declaration_only, operator 4393 "-";
            MULTIRANGE_INTERSECT = 4272: multirange_intersect(ANY_MULTIRANGE, ANY_MULTIRANGE) -> ANY_MULTIRANGE, null Strict, Immutable, Always, declaration_only, operator 4394 "*";
            PG_LSN_PLI = 5022: pg_lsn_pli(PG_LSN, NUMERIC) -> PG_LSN, null Strict, Immutable, Always, declaration_only, operator 5025 "+";
            NUMERIC_PL_PG_LSN = 5023: numeric_pl_pg_lsn(NUMERIC, PG_LSN) -> PG_LSN, null Strict, Immutable, Always, declaration_only, operator 5026 "+";
            PG_LSN_MII = 5024: pg_lsn_mii(PG_LSN, NUMERIC) -> PG_LSN, null Strict, Immutable, Always, declaration_only, operator 5027 "-";
        }
    };
}

builtin_procedures!(procedures);
