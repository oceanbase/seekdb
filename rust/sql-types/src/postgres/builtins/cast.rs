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
use crate::postgres::routines::{Cast, CastMethod, Coercion};

macro_rules! casts {
    ($($oid:literal: $from:ident => $to:ident, $context:ident, $proc:path;)+) => {
        pub const CASTS: &[Cast] = &[$(Cast {
            oid: Oid($oid), source: Oid::$from, target: Oid::$to,
            context: Coercion::$context, function: $proc,
            method: match (Oid::$from, Oid::$to, $proc) {
                (Oid::JSON, Oid::JSONB, _) | (Oid::JSONB, Oid::JSON, _) => CastMethod::InputOutput,
                (_, _, Oid::INVALID) => CastMethod::Binary,
                _ => CastMethod::Function,
            },
        },)+];
    }
}

casts! {
    10161: BYTEA => UUID, Explicit, procedure::BYTEA_TO_UUID;
    10162: UUID => BYTEA, Explicit, procedure::UUID_TO_BYTEA;
    10174: TIME => INTERVAL, Implicit, procedure::INTERVAL_TIME;
    10175: TIME => TIME_WITH_TIME_ZONE, Implicit, procedure::TIMETZ_TIME;
    10183: INTERVAL => TIME, Assignment, procedure::TIME_INTERVAL;
    10184: TIME_WITH_TIME_ZONE => TIME, Assignment, procedure::TIME_TIMETZ;
    10226: TIME => TIME, Implicit, procedure::TIME_SCALE;
    10227: TIMESTAMP => TIMESTAMP, Implicit, procedure::TIMESTAMP_SCALE;
    10228: TIMESTAMPTZ => TIMESTAMPTZ, Implicit, procedure::TIMESTAMPTZ_SCALE;
    10229: INTERVAL => INTERVAL, Implicit, procedure::INTERVAL_SCALE;
    10230: TIME_WITH_TIME_ZONE => TIME_WITH_TIME_ZONE, Implicit, procedure::TIMETZ_SCALE;
    10125: OID => REGDATABASE, Implicit, Oid::INVALID;
    10126: REGDATABASE => OID, Implicit, Oid::INVALID;
    10129: INT4 => REGDATABASE, Implicit, Oid::INVALID;
    10131: REGDATABASE => INT4, Assignment, Oid::INVALID;
    10132: INT8 => OID8, Implicit, Oid::INVALID;
    10133: INT2 => OID8, Implicit, procedure::INT8_FROM_INT2;
    10134: INT4 => OID8, Implicit, procedure::INT8_FROM_INT4;
    10135: OID8 => INT8, Assignment, Oid::INVALID;
    10136: OID => OID8, Assignment, procedure::OID8_FROM_OID;
    10199: MACADDR => MACADDR8, Implicit, procedure::MACADDR_TO_MACADDR8;
    10200: MACADDR8 => MACADDR, Implicit, procedure::MACADDR8_TO_MACADDR;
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
    10030: MONEY => NUMERIC, Assignment, procedure::NUMERIC_MONEY;
    10031: NUMERIC => MONEY, Assignment, procedure::MONEY_NUMERIC;
    10032: INT4 => MONEY, Assignment, procedure::MONEY_INT4;
    10033: INT8 => MONEY, Assignment, procedure::MONEY_INT8;
    10034: INT4 => BOOL, Explicit, procedure::BOOL_FROM_INT4;
    10035: BOOL => INT4, Explicit, procedure::INT4_FROM_BOOL;
    10036: XID8 => XID, Explicit, procedure::XID;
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
    10049: REGPROC => REGPROCEDURE, Implicit, Oid::INVALID;
    10050: REGPROCEDURE => REGPROC, Implicit, Oid::INVALID;
    10051: OID => REGPROCEDURE, Implicit, Oid::INVALID;
    10052: REGPROCEDURE => OID, Implicit, Oid::INVALID;
    10055: INT4 => REGPROCEDURE, Implicit, Oid::INVALID;
    10057: REGPROCEDURE => INT4, Assignment, Oid::INVALID;
    10058: OID => REGOPER, Implicit, Oid::INVALID;
    10059: REGOPER => OID, Implicit, Oid::INVALID;
    10062: INT4 => REGOPER, Implicit, Oid::INVALID;
    10064: REGOPER => INT4, Assignment, Oid::INVALID;
    10067: OID => REGOPERATOR, Implicit, Oid::INVALID;
    10068: REGOPERATOR => OID, Implicit, Oid::INVALID;
    10071: INT4 => REGOPERATOR, Implicit, Oid::INVALID;
    10073: REGOPERATOR => INT4, Assignment, Oid::INVALID;
    10074: OID => REGCLASS, Implicit, Oid::INVALID;
    10075: REGCLASS => OID, Implicit, Oid::INVALID;
    10076: INT8 => REGCLASS, Implicit, procedure::OID_FROM_INT8;
    10077: INT2 => REGCLASS, Implicit, procedure::INT4_FROM_INT2;
    10078: INT4 => REGCLASS, Implicit, Oid::INVALID;
    10079: REGCLASS => INT8, Assignment, procedure::INT8_FROM_OID;
    10080: REGCLASS => INT4, Assignment, Oid::INVALID;
    10081: OID => REGCOLLATION, Implicit, Oid::INVALID;
    10082: REGCOLLATION => OID, Implicit, Oid::INVALID;
    10085: INT4 => REGCOLLATION, Implicit, Oid::INVALID;
    10087: REGCOLLATION => INT4, Assignment, Oid::INVALID;
    10088: OID => REGTYPE, Implicit, Oid::INVALID;
    10089: REGTYPE => OID, Implicit, Oid::INVALID;
    10090: INT8 => REGTYPE, Implicit, procedure::OID_FROM_INT8;
    10091: INT2 => REGTYPE, Implicit, procedure::INT4_FROM_INT2;
    10092: INT4 => REGTYPE, Implicit, Oid::INVALID;
    10093: REGTYPE => INT8, Assignment, procedure::INT8_FROM_OID;
    10094: REGTYPE => INT4, Assignment, Oid::INVALID;
    10109: TEXT => REGCLASS, Implicit, procedure::REGCLASS;
    10110: VARCHAR => REGCLASS, Implicit, procedure::REGCLASS;
    10095: OID => REGCONFIG, Implicit, Oid::INVALID;
    10096: REGCONFIG => OID, Implicit, Oid::INVALID;
    10097: INT8 => REGCONFIG, Implicit, procedure::OID_FROM_INT8;
    10098: INT2 => REGCONFIG, Implicit, procedure::INT4_FROM_INT2;
    10099: INT4 => REGCONFIG, Implicit, Oid::INVALID;
    10100: REGCONFIG => INT8, Assignment, procedure::INT8_FROM_OID;
    10101: REGCONFIG => INT4, Assignment, Oid::INVALID;
    10102: OID => REGDICTIONARY, Implicit, Oid::INVALID;
    10103: REGDICTIONARY => OID, Implicit, Oid::INVALID;
    10106: INT4 => REGDICTIONARY, Implicit, Oid::INVALID;
    10108: REGDICTIONARY => INT4, Assignment, Oid::INVALID;
    10111: OID => REGROLE, Implicit, Oid::INVALID;
    10112: REGROLE => OID, Implicit, Oid::INVALID;
    10113: INT8 => REGROLE, Implicit, procedure::OID_FROM_INT8;
    10114: INT2 => REGROLE, Implicit, procedure::INT4_FROM_INT2;
    10115: INT4 => REGROLE, Implicit, Oid::INVALID;
    10116: REGROLE => INT8, Assignment, procedure::INT8_FROM_OID;
    10117: REGROLE => INT4, Assignment, Oid::INVALID;
    10118: OID => REGNAMESPACE, Implicit, Oid::INVALID;
    10119: REGNAMESPACE => OID, Implicit, Oid::INVALID;
    10120: INT8 => REGNAMESPACE, Implicit, procedure::OID_FROM_INT8;
    10121: INT2 => REGNAMESPACE, Implicit, procedure::INT4_FROM_INT2;
    10122: INT4 => REGNAMESPACE, Implicit, Oid::INVALID;
    10123: REGNAMESPACE => INT8, Assignment, procedure::INT8_FROM_OID;
    10124: REGNAMESPACE => INT4, Assignment, Oid::INVALID;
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
    10172: DATE => TIMESTAMP, Implicit, procedure::TIMESTAMP_DATE;
    10173: DATE => TIMESTAMPTZ, Implicit, procedure::TIMESTAMPTZ_DATE;
    10176: TIMESTAMP => DATE, Assignment, procedure::DATE_TIMESTAMP;
    10177: TIMESTAMP => TIME, Assignment, procedure::TIME_TIMESTAMP;
    10178: TIMESTAMP => TIMESTAMPTZ, Implicit, procedure::TIMESTAMPTZ_TIMESTAMP;
    10179: TIMESTAMPTZ => DATE, Assignment, procedure::DATE_TIMESTAMPTZ;
    10180: TIMESTAMPTZ => TIME, Assignment, procedure::TIME_TIMESTAMPTZ;
    10182: TIMESTAMPTZ => TIME_WITH_TIME_ZONE, Assignment, procedure::TIMETZ_TIMESTAMPTZ;
    10234: JSON => JSONB, Assignment, Oid::INVALID;
    10235: JSONB => JSON, Assignment, Oid::INVALID;
    10236: JSONB => BOOL, Explicit, procedure::BOOL_FROM_JSONB;
    10237: JSONB => NUMERIC, Explicit, procedure::NUMERIC_FROM_JSONB;
    10238: JSONB => INT2, Explicit, procedure::INT2_FROM_JSONB;
    10239: JSONB => INT4, Explicit, procedure::INT4_FROM_JSONB;
    10240: JSONB => INT8, Explicit, procedure::INT8_FROM_JSONB;
    10241: JSONB => FLOAT4, Explicit, procedure::FLOAT4_FROM_JSONB;
    10242: JSONB => FLOAT8, Explicit, procedure::FLOAT8_FROM_JSONB;
    10181: TIMESTAMPTZ => TIMESTAMP, Assignment, procedure::TIMESTAMP_TIMESTAMPTZ;
    10211: BOOL => TEXT, Assignment, procedure::TEXT_FROM_BOOL;
    10216: BOOL => VARCHAR, Assignment, procedure::TEXT_FROM_BOOL;
    10221: BOOL => BPCHAR, Assignment, procedure::TEXT_FROM_BOOL;
    10224: BPCHAR => BPCHAR, Implicit, procedure::BPCHAR_TYPMOD;
    10225: VARCHAR => VARCHAR, Implicit, procedure::VARCHAR_TYPMOD;
    10203: BIT => VARBIT, Implicit, Oid::INVALID;
    10204: VARBIT => BIT, Implicit, Oid::INVALID;
    10205: INT8 => BIT, Explicit, procedure::BIT_FROM_INT8;
    10206: INT4 => BIT, Explicit, procedure::BIT_FROM_INT4;
    10207: BIT => INT8, Explicit, procedure::INT8_FROM_BIT;
    10208: BIT => INT4, Explicit, procedure::INT4_FROM_BIT;
    10231: BIT => BIT, Implicit, procedure::BIT_TYPMOD;
    10232: VARBIT => VARBIT, Implicit, procedure::VARBIT_TYPMOD;
    10233: NUMERIC => NUMERIC, Implicit, procedure::NUMERIC_TYPMOD;
}
