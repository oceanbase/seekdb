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

//! Initial pg_cast rows. Binary coercions have no supporting procedure.

use super::{procedure, Oid};
use crate::postgres::routines::{Cast, Coercion};

macro_rules! casts {
    ($($oid:literal: $from:ident => $to:ident, $context:ident, $proc:path;)+) => {
        pub const CASTS: &[Cast] = &[$(Cast {
            oid: Oid($oid), source: Oid::$from, target: Oid::$to,
            context: Coercion::$context, function: $proc,
        },)+];
    }
}

casts! {
    10000: INT8 => INT2, Assignment, procedure::INT2_FROM_INT8;
    10001: INT8 => INT4, Assignment, procedure::INT4_FROM_INT8;
    10002: INT8 => FLOAT4, Implicit, procedure::FLOAT4_FROM_INT8;
    10003: INT8 => FLOAT8, Implicit, procedure::FLOAT8_FROM_INT8;
    10004: INT8 => NUMERIC, Implicit, procedure::NUMERIC_FROM_INT8;
    10005: INT2 => INT8, Implicit, procedure::INT8_FROM_INT2;
    10006: INT2 => INT4, Implicit, procedure::INT4_FROM_INT2;
    10007: INT2 => FLOAT4, Implicit, procedure::FLOAT4_FROM_INT2;
    10008: INT2 => FLOAT8, Implicit, procedure::FLOAT8_FROM_INT2;
    10009: INT2 => NUMERIC, Implicit, procedure::NUMERIC_FROM_INT2;
    10010: INT4 => INT8, Implicit, procedure::INT8_FROM_INT4;
    10011: INT4 => INT2, Assignment, procedure::INT2_FROM_INT4;
    10012: INT4 => FLOAT4, Implicit, procedure::FLOAT4_FROM_INT4;
    10013: INT4 => FLOAT8, Implicit, procedure::FLOAT8_FROM_INT4;
    10014: INT4 => NUMERIC, Implicit, procedure::NUMERIC_FROM_INT4;
    10015: FLOAT4 => INT8, Assignment, procedure::INT8_FROM_FLOAT4;
    10016: FLOAT4 => INT2, Assignment, procedure::INT2_FROM_FLOAT4;
    10017: FLOAT4 => INT4, Assignment, procedure::INT4_FROM_FLOAT4;
    10018: FLOAT4 => FLOAT8, Implicit, procedure::FLOAT8_FROM_FLOAT4;
    10019: FLOAT4 => NUMERIC, Assignment, procedure::NUMERIC_FROM_FLOAT4;
    10020: FLOAT8 => INT8, Assignment, procedure::INT8_FROM_FLOAT8;
    10021: FLOAT8 => INT2, Assignment, procedure::INT2_FROM_FLOAT8;
    10022: FLOAT8 => INT4, Assignment, procedure::INT4_FROM_FLOAT8;
    10023: FLOAT8 => FLOAT4, Assignment, procedure::FLOAT4_FROM_FLOAT8;
    10024: FLOAT8 => NUMERIC, Assignment, procedure::NUMERIC_FROM_FLOAT8;
    10025: NUMERIC => INT8, Assignment, procedure::INT8_FROM_NUMERIC;
    10026: NUMERIC => INT2, Assignment, procedure::INT2_FROM_NUMERIC;
    10027: NUMERIC => INT4, Assignment, procedure::INT4_FROM_NUMERIC;
    10028: NUMERIC => FLOAT4, Implicit, procedure::FLOAT4_FROM_NUMERIC;
    10029: NUMERIC => FLOAT8, Implicit, procedure::FLOAT8_FROM_NUMERIC;
    10034: INT4 => BOOL, Explicit, procedure::BOOL_FROM_INT4;
    10035: BOOL => INT4, Explicit, procedure::INT4_FROM_BOOL;
    10037: INT8 => OID, Implicit, procedure::OID_FROM_INT8;
    10038: INT2 => OID, Implicit, procedure::INT4_FROM_INT2;
    10039: INT4 => OID, Implicit, Oid::INVALID;
    10040: OID => INT8, Assignment, procedure::INT8_FROM_OID;
    10041: OID => INT4, Assignment, Oid::INVALID;
    10042: OID => REGPROC, Implicit, Oid::INVALID;
    10043: REGPROC => OID, Implicit, Oid::INVALID;
    10044: INT8 => REGPROC, Implicit, procedure::OID_FROM_INT8;
    10045: INT2 => REGPROC, Implicit, procedure::INT4_FROM_INT2;
    10046: INT4 => REGPROC, Implicit, Oid::INVALID;
    10047: REGPROC => INT8, Assignment, procedure::INT8_FROM_OID;
    10048: REGPROC => INT4, Assignment, Oid::INVALID;
    10088: OID => REGTYPE, Implicit, Oid::INVALID;
    10089: REGTYPE => OID, Implicit, Oid::INVALID;
    10090: INT8 => REGTYPE, Implicit, procedure::OID_FROM_INT8;
    10091: INT2 => REGTYPE, Implicit, procedure::INT4_FROM_INT2;
    10092: INT4 => REGTYPE, Implicit, Oid::INVALID;
    10093: REGTYPE => INT8, Assignment, procedure::INT8_FROM_OID;
    10094: REGTYPE => INT4, Assignment, Oid::INVALID;
    10137: TEXT => BPCHAR, Implicit, Oid::INVALID;
    10138: TEXT => VARCHAR, Implicit, Oid::INVALID;
    10139: BPCHAR => TEXT, Implicit, procedure::TEXT_FROM_BPCHAR;
    10140: BPCHAR => VARCHAR, Implicit, procedure::TEXT_FROM_BPCHAR;
    10141: VARCHAR => TEXT, Implicit, Oid::INVALID;
    10142: VARCHAR => BPCHAR, Implicit, Oid::INVALID;
    10143: CHAR => TEXT, Implicit, procedure::TEXT_FROM_CHAR;
    10144: CHAR => BPCHAR, Assignment, procedure::BPCHAR_FROM_CHAR;
    10145: CHAR => VARCHAR, Assignment, procedure::TEXT_FROM_CHAR;
    10146: NAME => TEXT, Implicit, procedure::TEXT_FROM_NAME;
    10147: NAME => BPCHAR, Assignment, procedure::BPCHAR_FROM_NAME;
    10148: NAME => VARCHAR, Assignment, procedure::VARCHAR_FROM_NAME;
    10149: TEXT => CHAR, Assignment, procedure::CHAR_FROM_TEXT;
    10150: BPCHAR => CHAR, Assignment, procedure::CHAR_FROM_TEXT;
    10151: VARCHAR => CHAR, Assignment, procedure::CHAR_FROM_TEXT;
    10152: TEXT => NAME, Implicit, procedure::NAME_FROM_TEXT;
    10153: BPCHAR => NAME, Implicit, procedure::NAME_FROM_BPCHAR;
    10154: VARCHAR => NAME, Implicit, procedure::NAME_FROM_VARCHAR;
    10155: INT2 => BYTEA, Explicit, procedure::BYTEA_FROM_INT2;
    10156: INT4 => BYTEA, Explicit, procedure::BYTEA_FROM_INT4;
    10157: INT8 => BYTEA, Explicit, procedure::BYTEA_FROM_INT8;
    10158: BYTEA => INT2, Explicit, procedure::INT2_FROM_BYTEA;
    10159: BYTEA => INT4, Explicit, procedure::INT4_FROM_BYTEA;
    10160: BYTEA => INT8, Explicit, procedure::INT8_FROM_BYTEA;
    10163: CHAR => INT4, Explicit, procedure::INT4_FROM_CHAR;
    10164: INT4 => CHAR, Explicit, procedure::CHAR_FROM_INT4;
    10211: BOOL => TEXT, Assignment, procedure::TEXT_FROM_BOOL;
    10216: BOOL => VARCHAR, Assignment, procedure::TEXT_FROM_BOOL;
    10221: BOOL => BPCHAR, Assignment, procedure::TEXT_FROM_BOOL;
    10224: BPCHAR => BPCHAR, Implicit, procedure::BPCHAR_TYPMOD;
    10225: VARCHAR => VARCHAR, Implicit, procedure::VARCHAR_TYPMOD;
    10233: NUMERIC => NUMERIC, Implicit, procedure::NUMERIC_TYPMOD;
}
