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

use crate::postgres::routines::{
    ArrayPredicate, Implementation, NullBehavior,
    ResultNullability, SessionFunction, TransactionIdFormat, Volatility,
};

const fn signature_length(len: usize) -> u8 {
    assert!(len <= u8::MAX as usize, "built-in signature field too long");
    len as u8
}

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
    (@text $operation:ident) => { "" };
    (@text $symbol:literal) => { $symbol };
    (@operator $offset:ident $operation:ident) => { OperatorName::Comparison(Comparison::$operation) };
    (@operator $offset:ident $symbol:literal) => {{
        let start = $offset;
        let len = $symbol.len();
        $offset += len;
        assert!(len <= u8::MAX as usize);
        OperatorName::Symbol { start: start as u16, len: len as u8 }
    }};
    (@kind) => { ProcedureKind::Function };
    (@kind $kind:ident) => { ProcedureKind::$kind };
    (@variadic) => { Oid::INVALID };
    (@variadic $ty:ident) => { Oid::$ty };
    ($($id:ident = $oid:literal: $name:ident($($arg:ident),*) -> $result:ident
        $(, kind $kind:ident)? $(, variadic $variadic:ident)?
        , null $null:ident, $volatility:ident, $nullable:ident, $entry:ident $(($handler:ident))?
        $(, implementation $implementation:expr)? $(, operator $op:literal $symbol:tt)*;)+) => {
        $(pub const $id: Oid = Oid($oid);)+

        const PROCEDURE_IDS: &[Oid] = &[$($id),+];
        const OPERATOR_IDS: &[Oid] = &[$($(Oid($op),)*)+];

        // Names and argument lists follow declaration order. Store offsets
        // in the rows instead of two wide pointers per built-in.
        pub(super) const NAMES: &str = concat!($(stringify!($name),)+);
        pub(super) static ARGUMENTS: &[Oid] = &[$($(Oid::$arg,)*)+];
        static SIGNATURES: [ProcedureSignature; PROCEDURE_IDS.len()] = {
            let mut rows = [
                $(ProcedureSignature {
                    oid: $id,
                    name_start: 0,
                    args_start: 0,
                    name_len: signature_length(stringify!($name).len()),
                    arg_count: signature_length(<[Oid]>::len(&[$(Oid::$arg),*])),
                    result: Oid::$result,
                    kind: procedures!(@kind $($kind)?),
                    variadic: procedures!(@variadic $($variadic)?),
                    null_behavior: NullBehavior::$null,
                    volatility: Volatility::$volatility,
                    nullability: ResultNullability::$nullable,
                    comparison: procedures!(@comparison $($symbol)*),
                    executable: procedures!(@executable $entry),
                    support_only: procedures!(@support $entry),
                },)+
            ];
            let (mut names, mut args) = (0usize, 0usize);
            let mut i = 0;
            while i < rows.len() {
                rows[i].name_start = names as u16;
                rows[i].args_start = args as u16;
                names += rows[i].name_len as usize;
                args += rows[i].arg_count as usize;
                i += 1;
            }
            assert!(names == NAMES.len() && names <= u16::MAX as usize);
            assert!(args == ARGUMENTS.len() && args <= u16::MAX as usize);
            rows
        };
        pub const PROCEDURES: &[ProcedureSignature] = &SIGNATURES;

        /// Semantics needed by binding or by kernels shared between procedures.
        pub const fn implementation(oid: Oid) -> Implementation {
            match oid {
                $($($id => $implementation,)?)*
                _ => Implementation::Builtin,
            }
        }

        // Store the short spellings consecutively, without a string pointer
        // per overload. Both expansions follow the same declaration order.
        pub(super) const SYMBOLS: &str = concat!($($(procedures!(@text $symbol),)*)+);
        static OPERATOR_ROWS: [OperatorSignature; OPERATOR_IDS.len()] = {
            let mut offset = 0usize;
            let rows = [
                $($(OperatorSignature {
                    oid: Oid($op),
                    name: procedures!(@operator offset $symbol),
                    procedure: signature($id).unwrap(),
                },)*)+
            ];
            assert!(offset == SYMBOLS.len() && offset <= u16::MAX as usize);
            rows
        };
        pub static OPERATORS: &[OperatorSignature] = &OPERATOR_ROWS;
    };
}

// The built-in OID space has large gaps. Keep only occupied pages, with
// one byte per directory entry and one u16 per slot in an occupied page.
const PAGE_SIZE: usize = 32;
const DIRECTORY_SIZE: usize = (Oid::FIRST_USER.0 as usize).div_ceil(PAGE_SIZE);

struct OidIndex<const PAGES: usize> {
    directory: [u8; DIRECTORY_SIZE],
    slots: [[u16; PAGE_SIZE]; PAGES],
}

const fn page_count(ids: &[Oid]) -> usize {
    let mut occupied = [false; DIRECTORY_SIZE];
    let mut count = 0;
    let mut i = 0;
    while i < ids.len() {
        let oid = ids[i].0;
        assert!(oid != 0 && oid < Oid::FIRST_USER.0, "invalid built-in OID");
        let page = oid as usize / PAGE_SIZE;
        if !occupied[page] {
            occupied[page] = true;
            count += 1;
        }
        i += 1;
    }
    count
}

impl<const PAGES: usize> OidIndex<PAGES> {
    const fn new(ids: &[Oid]) -> Self {
        assert!(PAGES <= u8::MAX as usize && ids.len() <= u16::MAX as usize);
        let mut index = Self {
            directory: [u8::MAX; DIRECTORY_SIZE],
            slots: [[u16::MAX; PAGE_SIZE]; PAGES],
        };
        let mut next = 0;
        let mut i = 0;
        while i < ids.len() {
            let oid = ids[i].0 as usize;
            let page = oid / PAGE_SIZE;
            if index.directory[page] == u8::MAX {
                index.directory[page] = next;
                next += 1;
            }
            let block = index.directory[page] as usize;
            let slot = oid % PAGE_SIZE;
            assert!(index.slots[block][slot] == u16::MAX, "duplicate built-in OID");
            index.slots[block][slot] = i as u16;
            i += 1;
        }
        index
    }

    const fn get(&self, oid: Oid) -> Option<usize> {
        if oid.0 >= Oid::FIRST_USER.0 {
            return None;
        }
        let oid = oid.0 as usize;
        let block = self.directory[oid / PAGE_SIZE];
        if block == u8::MAX {
            return None;
        }
        match self.slots[block as usize][oid % PAGE_SIZE] {
            u16::MAX => None,
            i => Some(i as usize),
        }
    }
}

static PROCEDURE_INDEX: OidIndex<{ page_count(PROCEDURE_IDS) }> = OidIndex::new(PROCEDURE_IDS);
static OPERATOR_INDEX: OidIndex<{ page_count(OPERATOR_IDS) }> = OidIndex::new(OPERATOR_IDS);

/// Position in the generated tables. Only the OID is stable across builds.
pub const fn index(oid: Oid) -> Option<usize> {
    PROCEDURE_INDEX.get(oid)
}

pub const fn operator(oid: Oid) -> Option<OperatorSignature> {
    match OPERATOR_INDEX.get(oid) {
        Some(i) => Some(OPERATORS[i]),
        None => None,
    }
}

pub const fn signature(oid: Oid) -> Option<&'static ProcedureSignature> {
    match index(oid) {
        Some(i) => Some(&SIGNATURES[i]),
        None => None,
    }
}

/// Both consumers receive the same declarations in the same order.
/// Handler names resolve only in sql-function.
#[macro_export]
macro_rules! builtin_procedures {
    ($callback:ident) => {
        $callback! {
            // Session functions
            EQSEL = 101: eqsel(INTERNAL, OID, INTERNAL, INT4) -> FLOAT8, null Strict, Stable, Always, support;
            NEQSEL = 102: neqsel(INTERNAL, OID, INTERNAL, INT4) -> FLOAT8, null Strict, Stable, Always, support;
            SCALARLTSEL = 103: scalarltsel(INTERNAL, OID, INTERNAL, INT4) -> FLOAT8, null Strict, Stable, Always, support;
            SCALARGTSEL = 104: scalargtsel(INTERNAL, OID, INTERNAL, INT4) -> FLOAT8, null Strict, Stable, Always, support;
            SCALARLESEL = 336: scalarlesel(INTERNAL, OID, INTERNAL, INT4) -> FLOAT8, null Strict, Stable, Always, support;
            SCALARGESEL = 337: scalargesel(INTERNAL, OID, INTERNAL, INT4) -> FLOAT8, null Strict, Stable, Always, support;
            PG_TERMINATE_BACKEND = 2096: pg_terminate_backend(INT4, INT8) -> BOOL, null Strict, Volatile, Never, scalar(session), implementation Implementation::Session(SessionFunction::TerminateBackend);
            PG_TRIGGER_DEPTH = 3163: pg_trigger_depth() -> INT4, null Strict, Stable, Never, scalar(session), implementation Implementation::Session(SessionFunction::TriggerDepth);
            PG_BACKEND_PID = 2026: pg_backend_pid() -> INT4, null Strict, Stable, Never, scalar(pg_backend_pid), implementation Implementation::Session(SessionFunction::BackendPid);
            CURRENT_SETTING = 2077: current_setting(TEXT) -> TEXT, null Strict, Stable, Always, scalar(current_setting), implementation Implementation::Session(SessionFunction::CurrentSetting);
            CURRENT_SETTING_MISSING_OK = 3294: current_setting(TEXT, BOOL) -> TEXT, null Strict, Stable, Always, scalar(current_setting_missing_ok), implementation Implementation::Session(SessionFunction::CurrentSetting);
            SET_CONFIG = 2078: set_config(TEXT, TEXT, BOOL) -> TEXT, null CalledOnNullInput, Volatile, Always, scalar(set_config), implementation Implementation::Session(SessionFunction::SetConfig);
            PG_ISOLATION_TEST_SESSION_IS_BLOCKED = 3378: pg_isolation_test_session_is_blocked(INT4, INT4_ARRAY) -> BOOL, null Strict, Volatile, Propagate, scalar(pg_isolation_test_session_is_blocked), implementation Implementation::Session(SessionFunction::IsBlocked);

            // Catalog, sequence, and session routines
            MD5_TEXT = 2311: md5(TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(md5);
            MD5_BYTEA = 2321: md5(BYTEA) -> TEXT, null Strict, Immutable, Propagate, scalar(md5);
            HASHINT2 = 449: hashint2(INT2) -> INT4, null Strict, Immutable, Propagate, scalar(hash_integer);
            HASHINT2EXTENDED = 441: hashint2extended(INT2, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(hash_integer);
            HASHINT4 = 450: hashint4(INT4) -> INT4, null Strict, Immutable, Propagate, scalar(hash_integer);
            HASHINT4EXTENDED = 425: hashint4extended(INT4, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(hash_integer);
            HASHINT8 = 949: hashint8(INT8) -> INT4, null Strict, Immutable, Propagate, scalar(hash_integer);
            HASHINT8EXTENDED = 442: hashint8extended(INT8, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(hash_integer);
            HASHTEXT = 400: hashtext(TEXT) -> INT4, null Strict, Immutable, Propagate, scalar(hash_text);
            HASHTEXTEXTENDED = 448: hashtextextended(TEXT, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(hash_text_extended);
            PG_SLEEP = 2626: pg_sleep(FLOAT8) -> VOID, null Strict, Volatile, Propagate, scalar(sleep);
            TIMEOFDAY = 274: timeofday() -> TEXT, null Strict, Volatile, Never, scalar(session), implementation Implementation::Session(SessionFunction::TimeOfDay);
            NOW = 1299: now() -> TIMESTAMPTZ, null Strict, Stable, Propagate, scalar(session), implementation Implementation::Session(SessionFunction::TransactionTimestamp);
            CLOCK_TIMESTAMP = 2649: clock_timestamp() -> TIMESTAMPTZ, null Strict, Volatile, Propagate, scalar(clock_timestamp);
            UUIDV4 = 6428: uuidv4() -> UUID, null Strict, Volatile, Never, scalar(random_uuid);
            UUIDV7 = 6429: uuidv7() -> UUID, null Strict, Volatile, Never, scalar(uuid_v7);
            UUIDV7_INTERVAL = 6430: uuidv7(INTERVAL) -> UUID, null Strict, Volatile, Propagate, scalar(uuid_v7);
            UUID_EXTRACT_TIMESTAMP = 6342: uuid_extract_timestamp(UUID) -> TIMESTAMPTZ, null Strict, Immutable, Always, scalar(uuid_timestamp);
            UUID_EXTRACT_VERSION = 6343: uuid_extract_version(UUID) -> INT2, null Strict, Immutable, Always, scalar(uuid_version);
            GEN_RANDOM_UUID = 3432: gen_random_uuid() -> UUID, null Strict, Volatile, Propagate, scalar(random_uuid);
            JSON_ARRAY_LENGTH = 3956: json_array_length(JSON) -> INT4, null Strict, Immutable, Propagate, scalar(json_array_length);
            JSON_TO_RECORD = 3204: json_to_record(JSON) -> RECORD, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonPopulate { mode: crate::postgres::routines::PopulateMode::ToRecord, target: Oid::INVALID, scan: false });
            JSON_TO_RECORDSET = 3205: json_to_recordset(JSON) -> RECORD, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonPopulate { mode: crate::postgres::routines::PopulateMode::ToSet, target: Oid::INVALID, scan: false });
            JSONB_TO_RECORD = 3490: jsonb_to_record(JSONB) -> RECORD, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonPopulate { mode: crate::postgres::routines::PopulateMode::ToRecord, target: Oid::INVALID, scan: false });
            JSONB_TO_RECORDSET = 3491: jsonb_to_recordset(JSONB) -> RECORD, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonPopulate { mode: crate::postgres::routines::PopulateMode::ToSet, target: Oid::INVALID, scan: false });
            JSON_POPULATE_RECORD = 3960: json_populate_record(ANYELEMENT, JSON, BOOL) -> ANYELEMENT, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonPopulate { mode: crate::postgres::routines::PopulateMode::One, target: Oid::INVALID, scan: false });
            JSON_POPULATE_RECORDSET = 3961: json_populate_recordset(ANYELEMENT, JSON, BOOL) -> ANYELEMENT, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonPopulate { mode: crate::postgres::routines::PopulateMode::Set, target: Oid::INVALID, scan: false });
            JSONB_POPULATE_RECORD = 3209: jsonb_populate_record(ANYELEMENT, JSONB) -> ANYELEMENT, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonPopulate { mode: crate::postgres::routines::PopulateMode::One, target: Oid::INVALID, scan: false });
            JSONB_POPULATE_RECORDSET = 3475: jsonb_populate_recordset(ANYELEMENT, JSONB) -> ANYELEMENT, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonPopulate { mode: crate::postgres::routines::PopulateMode::Set, target: Oid::INVALID, scan: false });
            JSONB_POPULATE_RECORD_VALID = 6338: jsonb_populate_record_valid(ANYELEMENT, JSONB) -> BOOL, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonPopulate { mode: crate::postgres::routines::PopulateMode::Validate, target: Oid::INVALID, scan: false });
            JSON_OBJECT = 3202: json_object(TEXT_ARRAY) -> JSON, null Strict, Immutable, Propagate, scalar(json_object);
            JSON_OBJECT_PAIRS = 3203: json_object(TEXT_ARRAY, TEXT_ARRAY) -> JSON, null Strict, Immutable, Propagate, scalar(json_object);
            JSONB_OBJECT = 3263: jsonb_object(TEXT_ARRAY) -> JSONB, null Strict, Immutable, Propagate, scalar(json_object);
            JSONB_OBJECT_PAIRS = 3264: jsonb_object(TEXT_ARRAY, TEXT_ARRAY) -> JSONB, null Strict, Immutable, Propagate, scalar(json_object);
            JSONB_ARRAY_LENGTH = 3207: jsonb_array_length(JSONB) -> INT4, null Strict, Immutable, Propagate, scalar(json_array_length);
            JSON_OBJECT_KEYS = 3957: json_object_keys(JSON) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonObjectKeys);
            JSON_EACH = 3958: json_each(JSON) -> RECORD, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonEach);
            JSON_EACH_TEXT = 3959: json_each_text(JSON) -> RECORD, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonEachText);
            JSON_ARRAY_ELEMENTS = 3955: json_array_elements(JSON) -> JSON, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonArrayElements);
            JSON_ARRAY_ELEMENTS_TEXT = 3969: json_array_elements_text(JSON) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonArrayElementsText);
            JSONB_ARRAY_ELEMENTS_TEXT = 3465: jsonb_array_elements_text(JSONB) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonbArrayElementsText);
            JSONB_OBJECT_KEYS = 3931: jsonb_object_keys(JSONB) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonbObjectKeys);
            JSONB_EACH = 3208: jsonb_each(JSONB) -> RECORD, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonbEach);
            JSONB_EACH_TEXT = 3932: jsonb_each_text(JSONB) -> RECORD, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonbEachText);
            JSONB_ARRAY_ELEMENTS = 3219: jsonb_array_elements(JSONB) -> JSONB, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonbArrayElements);
            BOOL_ACCUM = 3496: bool_accum(INTERNAL, BOOL) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            BOOL_ACCUM_INV = 3497: bool_accum_inv(INTERNAL, BOOL) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            BOOL_ALLTRUE = 3498: bool_alltrue(INTERNAL) -> BOOL, null Strict, Immutable, Always, support;
            BOOL_ANYTRUE = 3499: bool_anytrue(INTERNAL) -> BOOL, null Strict, Immutable, Always, support;
            BOOLAND_STATEFUNC = 2515: booland_statefunc(BOOL, BOOL) -> BOOL, null Strict, Immutable, Propagate, scalar(boolean_combine);
            BOOLOR_STATEFUNC = 2516: boolor_statefunc(BOOL, BOOL) -> BOOL, null Strict, Immutable, Propagate, scalar(boolean_combine);
            JSON_AGG_TRANSFN = 3173: json_agg_transfn(INTERNAL, ANYELEMENT) -> INTERNAL, null CalledOnNullInput, Stable, Always, support;
            JSON_AGG_FINALFN = 3174: json_agg_finalfn(INTERNAL) -> JSON, null CalledOnNullInput, Immutable, Always, support;
            JSON_AGG = 3175: json_agg(ANYELEMENT) -> JSON, kind Aggregate, null CalledOnNullInput, Stable, Always, aggregate;
            JSON_AGG_STRICT_TRANSFN = 6275: json_agg_strict_transfn(INTERNAL, ANYELEMENT) -> INTERNAL, null CalledOnNullInput, Stable, Always, support;
            JSON_AGG_STRICT = 6276: json_agg_strict(ANYELEMENT) -> JSON, kind Aggregate, null CalledOnNullInput, Stable, Always, aggregate;
            JSON_OBJECT_AGG_TRANSFN = 3180: json_object_agg_transfn(INTERNAL, ANY, ANY) -> INTERNAL, null CalledOnNullInput, Stable, Always, support;
            JSON_OBJECT_AGG_FINALFN = 3196: json_object_agg_finalfn(INTERNAL) -> JSON, null CalledOnNullInput, Immutable, Always, support;
            JSON_OBJECT_AGG = 3197: json_object_agg(ANY, ANY) -> JSON, kind Aggregate, null CalledOnNullInput, Stable, Always, aggregate;
            JSON_OBJECT_AGG_STRICT_TRANSFN = 6277: json_object_agg_strict_transfn(INTERNAL, ANY, ANY) -> INTERNAL, null CalledOnNullInput, Stable, Always, support;
            JSON_OBJECT_AGG_STRICT = 6280: json_object_agg_strict(ANY, ANY) -> JSON, kind Aggregate, null CalledOnNullInput, Stable, Always, aggregate;
            JSON_OBJECT_AGG_UNIQUE_TRANSFN = 6278: json_object_agg_unique_transfn(INTERNAL, ANY, ANY) -> INTERNAL, null CalledOnNullInput, Stable, Always, support;
            JSON_OBJECT_AGG_UNIQUE = 6281: json_object_agg_unique(ANY, ANY) -> JSON, kind Aggregate, null CalledOnNullInput, Stable, Always, aggregate;
            JSON_OBJECT_AGG_UNIQUE_STRICT_TRANSFN = 6279: json_object_agg_unique_strict_transfn(INTERNAL, ANY, ANY) -> INTERNAL, null CalledOnNullInput, Stable, Always, support;
            JSON_OBJECT_AGG_UNIQUE_STRICT = 6282: json_object_agg_unique_strict(ANY, ANY) -> JSON, kind Aggregate, null CalledOnNullInput, Stable, Always, aggregate;
            JSONB_AGG_STRICT_TRANSFN = 6283: jsonb_agg_strict_transfn(INTERNAL, ANYELEMENT) -> INTERNAL, null CalledOnNullInput, Stable, Always, support;
            JSONB_AGG_STRICT = 6284: jsonb_agg_strict(ANYELEMENT) -> JSONB, kind Aggregate, null CalledOnNullInput, Stable, Always, aggregate;
            JSONB_OBJECT_AGG_STRICT_TRANSFN = 6285: jsonb_object_agg_strict_transfn(INTERNAL, ANY, ANY) -> INTERNAL, null CalledOnNullInput, Stable, Always, support;
            JSONB_OBJECT_AGG_STRICT = 6288: jsonb_object_agg_strict(ANY, ANY) -> JSONB, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            JSONB_OBJECT_AGG_UNIQUE_TRANSFN = 6286: jsonb_object_agg_unique_transfn(INTERNAL, ANY, ANY) -> INTERNAL, null CalledOnNullInput, Stable, Always, support;
            JSONB_OBJECT_AGG_UNIQUE = 6289: jsonb_object_agg_unique(ANY, ANY) -> JSONB, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            JSONB_OBJECT_AGG_UNIQUE_STRICT_TRANSFN = 6287: jsonb_object_agg_unique_strict_transfn(INTERNAL, ANY, ANY) -> INTERNAL, null CalledOnNullInput, Stable, Always, support;
            JSONB_OBJECT_AGG_UNIQUE_STRICT = 6290: jsonb_object_agg_unique_strict(ANY, ANY) -> JSONB, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            JSONB_AGG_TRANSFN = 3265: jsonb_agg_transfn(INTERNAL, ANYELEMENT) -> INTERNAL, null CalledOnNullInput, Stable, Always, support;
            JSONB_AGG_FINALFN = 3266: jsonb_agg_finalfn(INTERNAL) -> JSONB, null CalledOnNullInput, Stable, Always, support;
            JSONB_OBJECT_AGG_TRANSFN = 3268: jsonb_object_agg_transfn(INTERNAL, ANY, ANY) -> INTERNAL, null CalledOnNullInput, Stable, Always, support;
            JSONB_OBJECT_AGG_FINALFN = 3269: jsonb_object_agg_finalfn(INTERNAL) -> JSONB, null CalledOnNullInput, Stable, Always, support;
            BOOL_AND = 2517: bool_and(BOOL) -> BOOL, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BOOL_OR = 2518: bool_or(BOOL) -> BOOL, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            EVERY = 2519: every(BOOL) -> BOOL, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            JSONB_OBJECT_AGG = 3270: jsonb_object_agg(ANY, ANY) -> JSONB, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            JSONB_AGG = 3267: jsonb_agg(ANYELEMENT) -> JSONB, kind Aggregate, null CalledOnNullInput, Stable, Always, aggregate;
            ARRAY_POSITIONS = 3279: array_positions(ANYCOMPATIBLEARRAY, ANYCOMPATIBLE) -> INT4_ARRAY, null CalledOnNullInput, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ArrayPositions(Oid::ANYCOMPATIBLEARRAY));
            ARRAY_POSITION_ANYCOMPATIBLEARRAY_ANYCOMPATIBLE = 3277: array_position(ANYCOMPATIBLEARRAY, ANYCOMPATIBLE) -> INT4, null CalledOnNullInput, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ArrayPosition(Oid::ANYCOMPATIBLEARRAY));
            ARRAY_POSITION_ANYCOMPATIBLEARRAY_ANYCOMPATIBLE_INT4 = 3278: array_position(ANYCOMPATIBLEARRAY, ANYCOMPATIBLE, INT4) -> INT4, null CalledOnNullInput, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ArrayPosition(Oid::ANYCOMPATIBLEARRAY));
            JSON_TYPEOF = 3968: json_typeof(JSON) -> TEXT, null Strict, Immutable, Propagate, scalar(json_type_of);
            BOOL_FROM_JSONB = 3556: bool(JSONB) -> BOOL, null Strict, Immutable, Always, scalar(convert);
            NUMERIC_FROM_JSONB = 3449: numeric(JSONB) -> NUMERIC, null Strict, Immutable, Always, scalar(convert);
            INT2_FROM_JSONB = 3450: int2(JSONB) -> INT2, null Strict, Immutable, Always, scalar(convert);
            INT4_FROM_JSONB = 3451: int4(JSONB) -> INT4, null Strict, Immutable, Always, scalar(convert);
            INT8_FROM_JSONB = 3452: int8(JSONB) -> INT8, null Strict, Immutable, Always, scalar(convert);
            FLOAT4_FROM_JSONB = 3453: float4(JSONB) -> FLOAT4, null Strict, Immutable, Always, scalar(convert);
            FLOAT8_FROM_JSONB = 2580: float8(JSONB) -> FLOAT8, null Strict, Immutable, Always, scalar(convert);
            JSONB_TYPEOF = 3210: jsonb_typeof(JSONB) -> TEXT, null Strict, Immutable, Propagate, scalar(json_type_of);
            PG_COLUMN_COMPRESSION = 2121: pg_column_compression(ANY) -> TEXT, null Strict, Stable, Always, scalar(column_compression);
            NUM_NULLS = 438: num_nulls(ANY) -> INT4, variadic ANY, null CalledOnNullInput, Immutable, Always, scalar(count_nulls);
            NUM_NONNULLS = 440: num_nonnulls(ANY) -> INT4, variadic ANY, null CalledOnNullInput, Immutable, Always, scalar(count_nulls);
            ERROR_ON_NULL = 6497: error_on_null(ANYELEMENT) -> ANYELEMENT, null CalledOnNullInput, Immutable, Always, scalar(error_on_null);
            PG_COLUMN_SIZE = 1269: pg_column_size(ANY) -> INT4, null Strict, Stable, Propagate, scalar(column_size);
            JSONB_INSERT = 3579: jsonb_insert(JSONB, TEXT_ARRAY, JSONB, BOOL) -> JSONB, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonbInsert);
            JSONB_SET_LAX = 5054: jsonb_set_lax(JSONB, TEXT_ARRAY, JSONB, BOOL, TEXT) -> JSONB, null CalledOnNullInput, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonbSetLax);
            JSONB_DELETE_PATH = 3304: jsonb_delete_path(JSONB, TEXT_ARRAY) -> JSONB, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonbDeletePath), operator 3287 "#-";
            JSONB_EXISTS_ANY = 4048: jsonb_exists_any(JSONB, TEXT_ARRAY) -> BOOL, null Strict, Immutable, Propagate, scalar(jsonb_exists_any), operator 3248 "?|";
            JSONB_EXISTS_ALL = 4049: jsonb_exists_all(JSONB, TEXT_ARRAY) -> BOOL, null Strict, Immutable, Propagate, scalar(jsonb_exists_all), operator 3249 "?&";
            JSONB_SET = 3305: jsonb_set(JSONB, TEXT_ARRAY, JSONB, BOOL) -> JSONB, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonbSet);
            JSON_STRIP_NULLS = 3261: json_strip_nulls(JSON, BOOL) -> JSON, null Strict, Immutable, Propagate, scalar(json_strip_nulls);
            JSONB_STRIP_NULLS = 3262: jsonb_strip_nulls(JSONB, BOOL) -> JSONB, null Strict, Immutable, Propagate, scalar(jsonb_strip_nulls);
            JSON_BUILD_ARRAY_ANY = 3198: json_build_array(ANY) -> JSON, variadic ANY, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonBuild { object: false, binary: false });
            JSONB_BUILD_ARRAY_ANY = 3271: jsonb_build_array(ANY) -> JSONB, variadic ANY, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonBuild { object: false, binary: true });
            JSON_BUILD_ARRAY_EMPTY = 3199: json_build_array() -> JSON, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonBuild { object: false, binary: false });
            JSONB_BUILD_ARRAY_EMPTY = 3272: jsonb_build_array() -> JSONB, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonBuild { object: false, binary: true });
            JSON_BUILD_OBJECT_ANY = 3200: json_build_object(ANY) -> JSON, variadic ANY, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonBuild { object: true, binary: false });
            JSONB_BUILD_OBJECT_ANY = 3273: jsonb_build_object(ANY) -> JSONB, variadic ANY, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonBuild { object: true, binary: true });
            JSON_BUILD_OBJECT_EMPTY = 3201: json_build_object() -> JSON, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonBuild { object: true, binary: false });
            JSONB_BUILD_OBJECT_EMPTY = 3274: jsonb_build_object() -> JSONB, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonBuild { object: true, binary: true });
            TO_JSONB = 3787: to_jsonb(ANYELEMENT) -> JSONB, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToJsonb(None));
            REPEAT = 1622: repeat(TEXT, INT4) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Repeat);
            LPAD_TEXT_INT4_TEXT = 873: lpad(TEXT, INT4, TEXT) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Lpad);
            RPAD_TEXT_INT4_TEXT = 874: rpad(TEXT, INT4, TEXT) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Rpad);
            LPAD_TEXT_INT4 = 879: lpad(TEXT, INT4) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Lpad);
            RPAD_TEXT_INT4 = 880: rpad(TEXT, INT4) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Rpad);
            LEFT = 3060: left(TEXT, INT4) -> TEXT, null Strict, Immutable, Always, scalar(left_text);
            RIGHT = 3061: right(TEXT, INT4) -> TEXT, null Strict, Immutable, Always, scalar(right_text);
            REGEXP_COUNT_TEXT_TEXT = 6254: regexp_count(TEXT, TEXT) -> INT4, null Strict, Immutable, Propagate, scalar(regexp_count);
            REGEXP_COUNT_TEXT_TEXT_INT4 = 6255: regexp_count(TEXT, TEXT, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(regexp_count);
            REGEXP_COUNT_TEXT_TEXT_INT4_TEXT = 6256: regexp_count(TEXT, TEXT, INT4, TEXT) -> INT4, null Strict, Immutable, Propagate, scalar(regexp_count);
            REGEXP_INSTR_TEXT_TEXT = 6257: regexp_instr(TEXT, TEXT) -> INT4, null Strict, Immutable, Propagate, scalar(regexp_search);
            REGEXP_INSTR_TEXT_TEXT_INT4 = 6258: regexp_instr(TEXT, TEXT, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(regexp_search);
            REGEXP_INSTR_TEXT_TEXT_INT4_INT4 = 6259: regexp_instr(TEXT, TEXT, INT4, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(regexp_search);
            REGEXP_INSTR_TEXT_TEXT_INT4_INT4_INT4 = 6260: regexp_instr(TEXT, TEXT, INT4, INT4, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(regexp_search);
            REGEXP_INSTR_TEXT_TEXT_INT4_INT4_INT4_TEXT = 6261: regexp_instr(TEXT, TEXT, INT4, INT4, INT4, TEXT) -> INT4, null Strict, Immutable, Propagate, scalar(regexp_search);
            REGEXP_INSTR_TEXT_TEXT_INT4_INT4_INT4_TEXT_INT4 = 6262: regexp_instr(TEXT, TEXT, INT4, INT4, INT4, TEXT, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(regexp_search);
            REGEXP_LIKE_TEXT_TEXT = 6263: regexp_like(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(regexp_like);
            REGEXP_LIKE_TEXT_TEXT_TEXT = 6264: regexp_like(TEXT, TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(regexp_like);
            REGEXP_REPLACE_TEXT_TEXT_TEXT_INT4 = 6253: regexp_replace(TEXT, TEXT, TEXT, INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(replace_at);
            REGEXP_REPLACE_TEXT_TEXT_TEXT_INT4_INT4 = 6252: regexp_replace(TEXT, TEXT, TEXT, INT4, INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(replace_at);
            REGEXP_REPLACE_TEXT_TEXT_TEXT_INT4_INT4_TEXT = 6251: regexp_replace(TEXT, TEXT, TEXT, INT4, INT4, TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(replace_at);
            REGEXP_SPLIT_TO_ARRAY_TEXT_TEXT = 2767: regexp_split_to_array(TEXT, TEXT) -> TEXT_ARRAY, null Strict, Immutable, Propagate, scalar(split_array);
            REGEXP_SPLIT_TO_ARRAY_TEXT_TEXT_TEXT = 2768: regexp_split_to_array(TEXT, TEXT, TEXT) -> TEXT_ARRAY, null Strict, Immutable, Propagate, scalar(split_array);
            REGEXP_SPLIT_TO_TABLE_TEXT_TEXT = 2765: regexp_split_to_table(TEXT, TEXT) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::RegexpSplitTable);
            REGEXP_SPLIT_TO_TABLE_TEXT_TEXT_TEXT = 2766: regexp_split_to_table(TEXT, TEXT, TEXT) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::RegexpSplitTable);
            REGEXP_SUBSTR_TEXT_TEXT = 6265: regexp_substr(TEXT, TEXT) -> TEXT, null Strict, Immutable, Always, scalar(regexp_search);
            REGEXP_SUBSTR_TEXT_TEXT_INT4 = 6266: regexp_substr(TEXT, TEXT, INT4) -> TEXT, null Strict, Immutable, Always, scalar(regexp_search);
            REGEXP_SUBSTR_TEXT_TEXT_INT4_INT4 = 6267: regexp_substr(TEXT, TEXT, INT4, INT4) -> TEXT, null Strict, Immutable, Always, scalar(regexp_search);
            REGEXP_SUBSTR_TEXT_TEXT_INT4_INT4_TEXT = 6268: regexp_substr(TEXT, TEXT, INT4, INT4, TEXT) -> TEXT, null Strict, Immutable, Always, scalar(regexp_search);
            REGEXP_SUBSTR_TEXT_TEXT_INT4_INT4_TEXT_INT4 = 6269: regexp_substr(TEXT, TEXT, INT4, INT4, TEXT, INT4) -> TEXT, null Strict, Immutable, Always, scalar(regexp_search);
            REGEXP_MATCH_TEXT_TEXT = 3396: regexp_match(TEXT, TEXT) -> TEXT_ARRAY, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::RegexpMatch);
            REGEXP_MATCH_TEXT_TEXT_TEXT = 3397: regexp_match(TEXT, TEXT, TEXT) -> TEXT_ARRAY, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::RegexpMatch);
            REGEXP_MATCHES_TEXT_TEXT = 2763: regexp_matches(TEXT, TEXT) -> TEXT_ARRAY, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::RegexpMatches);
            REGEXP_MATCHES_TEXT_TEXT_TEXT = 2764: regexp_matches(TEXT, TEXT, TEXT) -> TEXT_ARRAY, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::RegexpMatches);
            REGEXP_REPLACE_TEXT_TEXT_TEXT = 2284: regexp_replace(TEXT, TEXT, TEXT) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::RegexpReplace);
            REGEXP_REPLACE_TEXT_TEXT_TEXT_TEXT = 2285: regexp_replace(TEXT, TEXT, TEXT, TEXT) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::RegexpReplace);
            DPOW = 232: dpow(FLOAT8, FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(power), operator 965 "^";
            POW = 1346: pow(FLOAT8, FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(power);
            POWER = 1368: power(FLOAT8, FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(power);
            TO_TIMESTAMP_TEXT = 1778: to_timestamp(TEXT, TEXT) -> TIMESTAMPTZ, null Strict, Stable, Propagate, scalar(to_timestamp);
            TO_DATE = 1780: to_date(TEXT, TEXT) -> DATE, null Strict, Stable, Propagate, scalar(to_date);
            MAKE_INTERVAL = 3464: make_interval(INT4, INT4, INT4, INT4, INT4, INT4, FLOAT8) -> INTERVAL, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::MakeInterval);
            STRPOS = 868: strpos(TEXT, TEXT) -> INT4, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Strpos);
            ASCII = 1620: ascii(TEXT) -> INT4, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Ascii);
            PARSE_IDENT = 1268: parse_ident(TEXT, BOOL) -> TEXT_ARRAY, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ParseIdent);
            STRING_TO_TABLE = 6160: string_to_table(TEXT, TEXT) -> TEXT, null CalledOnNullInput, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::StringToTable);
            STRING_TO_TABLE_NULL = 6161: string_to_table(TEXT, TEXT, TEXT) -> TEXT, null CalledOnNullInput, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::StringToTable);
            STRING_TO_ARRAY_TEXT_TEXT = 394: string_to_array(TEXT, TEXT) -> TEXT_ARRAY, null CalledOnNullInput, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::StringToArray);
            STRING_TO_ARRAY_TEXT_TEXT_TEXT = 376: string_to_array(TEXT, TEXT, TEXT) -> TEXT_ARRAY, null CalledOnNullInput, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::StringToArray);
            SPLIT_PART = 2088: split_part(TEXT, TEXT, INT4) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SplitPart);
            CONVERT_FROM = 1714: convert_from(BYTEA, NAME) -> TEXT, null Strict, Stable, Propagate, scalar(convert_from);
            CONVERT_TO = 1717: convert_to(TEXT, NAME) -> BYTEA, null Strict, Stable, Propagate, scalar(convert_to);
            SHA224 = 3419: sha224(BYTEA) -> BYTEA, null Strict, Immutable, Propagate, scalar(sha224);
            SHA256 = 3420: sha256(BYTEA) -> BYTEA, null Strict, Immutable, Propagate, scalar(sha256);
            SHA384 = 3421: sha384(BYTEA) -> BYTEA, null Strict, Immutable, Propagate, scalar(sha384);
            SHA512 = 3422: sha512(BYTEA) -> BYTEA, null Strict, Immutable, Propagate, scalar(sha512);
            BIT_COUNT_BYTEA = 6163: bit_count(BYTEA) -> INT8, null Strict, Immutable, Propagate, scalar(bytea_bit_count);
            CRC32_BYTEA = 6364: crc32(BYTEA) -> INT8, null Strict, Immutable, Propagate, scalar(crc32);
            CRC32C_BYTEA = 6365: crc32c(BYTEA) -> INT8, null Strict, Immutable, Propagate, scalar(crc32c);
            GET_BIT_BYTEA_INT8 = 723: get_bit(BYTEA, INT8) -> INT4, null Strict, Immutable, Propagate, scalar(bytea_bit);
            OVERLAY_BYTEA_BYTEA_INT4 = 752: overlay(BYTEA, BYTEA, INT4) -> BYTEA, null Strict, Immutable, Propagate, scalar(bytea_overlay);
            OVERLAY_BYTEA_BYTEA_INT4_INT4 = 749: overlay(BYTEA, BYTEA, INT4, INT4) -> BYTEA, null Strict, Immutable, Propagate, scalar(bytea_overlay);
            SET_BIT_BYTEA_INT8_INT4 = 724: set_bit(BYTEA, INT8, INT4) -> BYTEA, null Strict, Immutable, Propagate, scalar(bytea_bit);
            SET_BYTE_BYTEA_INT4_INT4 = 722: set_byte(BYTEA, INT4, INT4) -> BYTEA, null Strict, Immutable, Propagate, scalar(set_byte);
            SUBSTR_BYTEA_INT4 = 2086: substr(BYTEA, INT4) -> BYTEA, null Strict, Immutable, Propagate, scalar(bytea_substr);
            SUBSTR_BYTEA_INT4_INT4 = 2085: substr(BYTEA, INT4, INT4) -> BYTEA, null Strict, Immutable, Propagate, scalar(bytea_substr);
            SUBSTRING_BYTEA_INT4 = 2013: substring(BYTEA, INT4) -> BYTEA, null Strict, Immutable, Propagate, scalar(bytea_substr);
            SUBSTRING_BYTEA_INT4_INT4 = 2012: substring(BYTEA, INT4, INT4) -> BYTEA, null Strict, Immutable, Propagate, scalar(bytea_substr);
            GET_BYTE = 721: get_byte(BYTEA, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(get_byte);
            DECODE = 1947: decode(TEXT, TEXT) -> BYTEA, null Strict, Immutable, Propagate, scalar(decode);
            ENCODE = 1946: encode(BYTEA, TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(encode);
            CARDINALITY = 3179: cardinality(ANYARRAY) -> INT4, null Strict, Immutable, Propagate, scalar(cardinality);
            DATE_BIN_TIMESTAMP = 6177: date_bin(INTERVAL, TIMESTAMP, TIMESTAMP) -> TIMESTAMP, null Strict, Immutable, Propagate, scalar(date_bin);
            DATE_BIN_TIMESTAMPTZ = 6178: date_bin(INTERVAL, TIMESTAMPTZ, TIMESTAMPTZ) -> TIMESTAMPTZ, null Strict, Immutable, Propagate, scalar(date_bin);
            ISFINITE_TIMESTAMP = 2048: isfinite(TIMESTAMP) -> BOOL, null Strict, Immutable, Propagate, scalar(isfinite_timestamp);
            ISFINITE_TIMESTAMPTZ = 1389: isfinite(TIMESTAMPTZ) -> BOOL, null Strict, Immutable, Propagate, scalar(isfinite_timestamp);
            AGE_TIMESTAMP = 2059: age(TIMESTAMP) -> INTERVAL, null Strict, Stable, Propagate, scalar(age);
            AGE_TIMESTAMPTZ = 1386: age(TIMESTAMPTZ) -> INTERVAL, null Strict, Stable, Propagate, scalar(age);
            AGE_TIMESTAMPS = 2058: age(TIMESTAMP, TIMESTAMP) -> INTERVAL, null Strict, Immutable, Propagate, scalar(age);
            AGE_TIMESTAMPTZS = 1199: age(TIMESTAMPTZ, TIMESTAMPTZ) -> INTERVAL, null Strict, Immutable, Propagate, scalar(age);
            DATE_TRUNC_TEXT_TIMESTAMP = 2020: date_trunc(TEXT, TIMESTAMP) -> TIMESTAMP, null Strict, Immutable, Propagate, scalar(date_trunc);
            DATE_TRUNC_TEXT_TIMESTAMPTZ = 1217: date_trunc(TEXT, TIMESTAMPTZ) -> TIMESTAMPTZ, null Strict, Stable, Propagate, scalar(date_trunc_zoned);
            TIMEZONE_TIMETZ = 6336: timezone(TIME_WITH_TIME_ZONE) -> TIME_WITH_TIME_ZONE, null Strict, Stable, Propagate, scalar(clock_zone);
            TIMEZONE_TEXT_TIMETZ = 2037: timezone(TEXT, TIME_WITH_TIME_ZONE) -> TIME_WITH_TIME_ZONE, null Strict, Stable, Propagate, scalar(clock_zone);
            TIME_INTERVAL = 1419: time(INTERVAL) -> TIME, null Strict, Immutable, Propagate, scalar(convert);
            TIMEZONE_INTERVAL_TIMESTAMP = 2070: timezone(INTERVAL, TIMESTAMP) -> TIMESTAMPTZ, null Strict, Immutable, Propagate, scalar(interval_zone);
            TIMEZONE_INTERVAL_TIMESTAMPTZ = 1026: timezone(INTERVAL, TIMESTAMPTZ) -> TIMESTAMP, null Strict, Immutable, Propagate, scalar(interval_zone);
            TIMEZONE_INTERVAL_TIMETZ = 2038: timezone(INTERVAL, TIME_WITH_TIME_ZONE) -> TIME_WITH_TIME_ZONE, null Strict, Immutable, Propagate, scalar(clock_zone);
            TO_TIMESTAMP_FLOAT8 = 1158: to_timestamp(FLOAT8) -> TIMESTAMPTZ, null Strict, Immutable, Propagate, scalar(epoch_timestamp);
            TIMEZONE_TIMESTAMPTZ = 6334: timezone(TIMESTAMPTZ) -> TIMESTAMP, null Strict, Stable, Propagate, scalar(convert);
            TIMEZONE_TIMESTAMP = 6335: timezone(TIMESTAMP) -> TIMESTAMPTZ, null Strict, Stable, Propagate, scalar(convert);
            DATE_ADD = 6221: date_add(TIMESTAMPTZ, INTERVAL) -> TIMESTAMPTZ, null Strict, Stable, Always, scalar(timestamptz_pl_interval);
            DATE_ADD_ZONE = 6222: date_add(TIMESTAMPTZ, INTERVAL, TEXT) -> TIMESTAMPTZ, null Strict, Immutable, Always, scalar(timestamptz_pl_interval);
            DATE_SUBTRACT = 6223: date_subtract(TIMESTAMPTZ, INTERVAL) -> TIMESTAMPTZ, null Strict, Stable, Always, scalar(timestamptz_mi_interval);
            DATE_SUBTRACT_ZONE = 6273: date_subtract(TIMESTAMPTZ, INTERVAL, TEXT) -> TIMESTAMPTZ, null Strict, Immutable, Always, scalar(timestamptz_mi_interval);
            TIMEZONE_TEXT_TIMESTAMPTZ = 1159: timezone(TEXT, TIMESTAMPTZ) -> TIMESTAMP, null Strict, Immutable, Propagate, scalar(timezone_local);
            TIMEZONE_TEXT_TIMESTAMP = 2069: timezone(TEXT, TIMESTAMP) -> TIMESTAMPTZ, null Strict, Immutable, Propagate, scalar(timezone_utc);
            TIME_EQ = 1145: time_eq(TIME, TIME) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1108 Eq;
            TIME_GE = 1105: time_ge(TIME, TIME) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1113 Ge;
            TIME_GT = 1104: time_gt(TIME, TIME) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1112 Gt;
            TIME_LE = 1103: time_le(TIME, TIME) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1111 Le;
            TIME_LT = 1102: time_lt(TIME, TIME) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1110 Lt;
            TIME_NE = 1106: time_ne(TIME, TIME) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1109 Ne;
            TIMETZ_EQ = 1352: timetz_eq(TIME_WITH_TIME_ZONE, TIME_WITH_TIME_ZONE) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1550 Eq;
            TIMETZ_GE = 1356: timetz_ge(TIME_WITH_TIME_ZONE, TIME_WITH_TIME_ZONE) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1555 Ge;
            TIMETZ_GT = 1357: timetz_gt(TIME_WITH_TIME_ZONE, TIME_WITH_TIME_ZONE) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1554 Gt;
            TIMETZ_LE = 1355: timetz_le(TIME_WITH_TIME_ZONE, TIME_WITH_TIME_ZONE) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1553 Le;
            TIMETZ_LT = 1354: timetz_lt(TIME_WITH_TIME_ZONE, TIME_WITH_TIME_ZONE) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1552 Lt;
            TIMETZ_NE = 1353: timetz_ne(TIME_WITH_TIME_ZONE, TIME_WITH_TIME_ZONE) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1551 Ne;
            INTERVAL_TIME = 1370: interval(TIME) -> INTERVAL, null Strict, Immutable, Propagate, scalar(convert);
            TIMETZ_TIME = 2047: timetz(TIME) -> TIME_WITH_TIME_ZONE, null Strict, Stable, Propagate, scalar(convert);
            TIME_TIMESTAMP = 1316: time(TIMESTAMP) -> TIME, null Strict, Immutable, Always, scalar(convert);
            TIME_TIMESTAMPTZ = 2019: time(TIMESTAMPTZ) -> TIME, null Strict, Stable, Always, scalar(convert);
            TIMETZ_TIMESTAMPTZ = 1388: timetz(TIMESTAMPTZ) -> TIME_WITH_TIME_ZONE, null Strict, Stable, Always, scalar(convert);
            TIME_TIMETZ = 2046: time(TIME_WITH_TIME_ZONE) -> TIME, null Strict, Immutable, Propagate, scalar(convert);
            TIMESTAMP_SCALE = 1961: timestamp(TIMESTAMP, INT4) -> TIMESTAMP, null Strict, Immutable, Propagate, scalar(convert);
            TIMESTAMPTZ_SCALE = 1967: timestamptz(TIMESTAMPTZ, INT4) -> TIMESTAMPTZ, null Strict, Immutable, Propagate, scalar(convert);
            TIME_SCALE = 1968: time(TIME, INT4) -> TIME, null Strict, Immutable, Propagate, scalar(convert);
            TIMETZ_SCALE = 1969: timetz(TIME_WITH_TIME_ZONE, INT4) -> TIME_WITH_TIME_ZONE, null Strict, Immutable, Propagate, scalar(convert);
            DATE_TRUNC_ZONE = 1284: date_trunc(TEXT, TIMESTAMPTZ, TEXT) -> TIMESTAMPTZ, null Strict, Immutable, Propagate, scalar(date_trunc_zoned);
            MAKE_TIMESTAMP = 3461: make_timestamp(INT4, INT4, INT4, INT4, INT4, FLOAT8) -> TIMESTAMP, null Strict, Immutable, Propagate, scalar(make_timestamp);
            MAKE_TIMESTAMPTZ = 3462: make_timestamptz(INT4, INT4, INT4, INT4, INT4, FLOAT8) -> TIMESTAMPTZ, null Strict, Stable, Propagate, scalar(make_timestamp);
            MAKE_TIMESTAMPTZ_ZONE = 3463: make_timestamptz(INT4, INT4, INT4, INT4, INT4, FLOAT8, TEXT) -> TIMESTAMPTZ, null Strict, Stable, Propagate, scalar(make_timestamp);
            MAKE_DATE = 3846: make_date(INT4, INT4, INT4) -> DATE, null Strict, Immutable, Propagate, scalar(make_date);
            MAKE_TIME = 3847: make_time(INT4, INT4, FLOAT8) -> TIME, null Strict, Immutable, Propagate, scalar(make_time);
            ISFINITE_DATE = 1373: isfinite(DATE) -> BOOL, null Strict, Immutable, Propagate, scalar(date_isfinite);
            DATE_PART_TIMESTAMP = 2021: date_part(TEXT, TIMESTAMP) -> FLOAT8, null Strict, Immutable, Always, scalar(extract_calendar);
            DATE_PART_TIMESTAMPTZ = 1171: date_part(TEXT, TIMESTAMPTZ) -> FLOAT8, null Strict, Stable, Always, scalar(extract_calendar);
            DATE_PART_DATE = 1384: date_part(TEXT, DATE) -> FLOAT8, null Strict, Immutable, Always, scalar(extract_calendar);
            DATE_PART_TIME = 1385: date_part(TEXT, TIME) -> FLOAT8, null Strict, Immutable, Propagate, scalar(extract_clock);
            DATE_PART_TIMETZ = 1273: date_part(TEXT, TIME_WITH_TIME_ZONE) -> FLOAT8, null Strict, Immutable, Propagate, scalar(extract_clock);
            EXTRACT_TEXT_TIME = 6200: extract(TEXT, TIME) -> NUMERIC, null Strict, Immutable, Propagate, scalar(extract_clock);
            EXTRACT_TEXT_TIMETZ = 6201: extract(TEXT, TIME_WITH_TIME_ZONE) -> NUMERIC, null Strict, Immutable, Propagate, scalar(extract_clock);
            EXTRACT_TEXT_DATE = 6199: extract(TEXT, DATE) -> NUMERIC, null Strict, Immutable, Always, scalar(extract_calendar);
            EXTRACT_TEXT_TIMESTAMP = 6202: extract(TEXT, TIMESTAMP) -> NUMERIC, null Strict, Immutable, Always, scalar(extract_calendar);
            EXTRACT_TEXT_TIMESTAMPTZ = 6203: extract(TEXT, TIMESTAMPTZ) -> NUMERIC, null Strict, Stable, Always, scalar(extract_calendar);
            DATE_PART_INTERVAL = 1172: date_part(TEXT, INTERVAL) -> FLOAT8, null Strict, Immutable, Always, scalar(extract_interval);
            DATE_TRUNC_INTERVAL = 1218: date_trunc(TEXT, INTERVAL) -> INTERVAL, null Strict, Immutable, Propagate, scalar(truncate_interval);
            INTERVAL_HASH = 1697: interval_hash(INTERVAL) -> INT4, null Strict, Immutable, Propagate, scalar(interval_hash);
            INTERVAL_HASH_EXTENDED = 3418: interval_hash_extended(INTERVAL, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(interval_hash);
            EXTRACT_TEXT_INTERVAL = 6204: extract(TEXT, INTERVAL) -> NUMERIC, null Strict, Immutable, Always, scalar(extract_interval);
            TXID_CURRENT = 2943: txid_current() -> INT8, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CurrentXactId(TransactionIdFormat::Bigint));
            TXID_CURRENT_SNAPSHOT = 2944: txid_current_snapshot() -> TXID_SNAPSHOT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CurrentSnapshot);
            TXID_SNAPSHOT_XMIN = 2945: txid_snapshot_xmin(TXID_SNAPSHOT) -> INT8, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SnapshotXmin(TransactionIdFormat::Bigint));
            TXID_SNAPSHOT_XMAX = 2946: txid_snapshot_xmax(TXID_SNAPSHOT) -> INT8, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SnapshotXmax(TransactionIdFormat::Bigint));
            TXID_SNAPSHOT_XIP = 2947: txid_snapshot_xip(TXID_SNAPSHOT) -> INT8, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SnapshotXip(TransactionIdFormat::Bigint));
            TXID_VISIBLE_IN_SNAPSHOT = 2948: txid_visible_in_snapshot(INT8, TXID_SNAPSHOT) -> BOOL, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::VisibleInSnapshot(TransactionIdFormat::Bigint));
            PG_SNAPSHOT_XIP = 5064: pg_snapshot_xip(PG_SNAPSHOT) -> XID8, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SnapshotXip(TransactionIdFormat::Xid8));
            PG_EXPORT_SNAPSHOT = 3809: pg_export_snapshot() -> TEXT, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::ExportSnapshot);
            PG_CURRENT_SNAPSHOT = 5061: pg_current_snapshot() -> PG_SNAPSHOT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CurrentSnapshot);
            PG_SNAPSHOT_XMIN = 5062: pg_snapshot_xmin(PG_SNAPSHOT) -> XID8, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SnapshotXmin(TransactionIdFormat::Xid8));
            PG_SNAPSHOT_XMAX = 5063: pg_snapshot_xmax(PG_SNAPSHOT) -> XID8, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SnapshotXmax(TransactionIdFormat::Xid8));
            PG_VISIBLE_IN_SNAPSHOT = 5065: pg_visible_in_snapshot(XID8, PG_SNAPSHOT) -> BOOL, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::VisibleInSnapshot(TransactionIdFormat::Xid8));
            PG_ADVISORY_LOCK_INT8 = 2880: pg_advisory_lock(INT8) -> VOID, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::AdvisoryLock(false));
            PG_ADVISORY_LOCK_SHARED_INT8 = 2881: pg_advisory_lock_shared(INT8) -> VOID, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::AdvisoryLock(true));
            PG_TRY_ADVISORY_LOCK_INT8 = 2882: pg_try_advisory_lock(INT8) -> BOOL, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::TryAdvisoryLock(false));
            PG_TRY_ADVISORY_LOCK_SHARED_INT8 = 2883: pg_try_advisory_lock_shared(INT8) -> BOOL, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::TryAdvisoryLock(true));
            PG_ADVISORY_UNLOCK_INT8 = 2884: pg_advisory_unlock(INT8) -> BOOL, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::AdvisoryUnlock(false));
            PG_ADVISORY_UNLOCK_SHARED_INT8 = 2885: pg_advisory_unlock_shared(INT8) -> BOOL, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::AdvisoryUnlock(true));
            PG_ADVISORY_LOCK_INT4_INT4 = 2886: pg_advisory_lock(INT4, INT4) -> VOID, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::AdvisoryLock(false));
            PG_ADVISORY_LOCK_SHARED_INT4_INT4 = 2887: pg_advisory_lock_shared(INT4, INT4) -> VOID, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::AdvisoryLock(true));
            PG_TRY_ADVISORY_LOCK_INT4_INT4 = 2888: pg_try_advisory_lock(INT4, INT4) -> BOOL, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::TryAdvisoryLock(false));
            PG_TRY_ADVISORY_LOCK_SHARED_INT4_INT4 = 2889: pg_try_advisory_lock_shared(INT4, INT4) -> BOOL, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::TryAdvisoryLock(true));
            PG_ADVISORY_UNLOCK_INT4_INT4 = 2890: pg_advisory_unlock(INT4, INT4) -> BOOL, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::AdvisoryUnlock(false));
            PG_ADVISORY_UNLOCK_SHARED_INT4_INT4 = 2891: pg_advisory_unlock_shared(INT4, INT4) -> BOOL, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::AdvisoryUnlock(true));
            PG_ADVISORY_UNLOCK_ALL = 2892: pg_advisory_unlock_all() -> VOID, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::AdvisoryUnlockAll);
            PG_ADVISORY_XACT_LOCK_INT8 = 3089: pg_advisory_xact_lock(INT8) -> VOID, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::AdvisoryXactLock(false));
            PG_ADVISORY_XACT_LOCK_SHARED_INT8 = 3090: pg_advisory_xact_lock_shared(INT8) -> VOID, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::AdvisoryXactLock(true));
            PG_TRY_ADVISORY_XACT_LOCK_INT8 = 3091: pg_try_advisory_xact_lock(INT8) -> BOOL, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::TryAdvisoryXactLock(false));
            PG_TRY_ADVISORY_XACT_LOCK_SHARED_INT8 = 3092: pg_try_advisory_xact_lock_shared(INT8) -> BOOL, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::TryAdvisoryXactLock(true));
            PG_ADVISORY_XACT_LOCK_INT4_INT4 = 3093: pg_advisory_xact_lock(INT4, INT4) -> VOID, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::AdvisoryXactLock(false));
            PG_ADVISORY_XACT_LOCK_SHARED_INT4_INT4 = 3094: pg_advisory_xact_lock_shared(INT4, INT4) -> VOID, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::AdvisoryXactLock(true));
            PG_TRY_ADVISORY_XACT_LOCK_INT4_INT4 = 3095: pg_try_advisory_xact_lock(INT4, INT4) -> BOOL, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::TryAdvisoryXactLock(false));
            PG_TRY_ADVISORY_XACT_LOCK_SHARED_INT4_INT4 = 3096: pg_try_advisory_xact_lock_shared(INT4, INT4) -> BOOL, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::TryAdvisoryXactLock(true));
            PG_BLOCKING_PIDS = 2561: pg_blocking_pids(INT4) -> INT4_ARRAY, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::BlockingPids);
            ARRAY_LT = 391: array_lt(ANYARRAY, ANYARRAY) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1072 Lt;
            ARRAY_LE = 393: array_le(ANYARRAY, ANYARRAY) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1074 Le;
            ARRAY_GT = 392: array_gt(ANYARRAY, ANYARRAY) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1073 Gt;
            ARRAY_GE = 396: array_ge(ANYARRAY, ANYARRAY) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1075 Ge;
            TS_HEADLINE_BYID_OPT = 3743: ts_headline(REGCONFIG, TEXT, TSQUERY, TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(headline);
            TS_HEADLINE_BYID = 3744: ts_headline(REGCONFIG, TEXT, TSQUERY) -> TEXT, null Strict, Immutable, Propagate, scalar(headline);
            TO_TSVECTOR_BYID = 3745: to_tsvector(REGCONFIG, TEXT) -> TSVECTOR, null Strict, Immutable, Propagate, scalar(document_vector);
            TO_TSVECTOR = 3749: to_tsvector(TEXT) -> TSVECTOR, null Strict, Stable, Propagate, scalar(document_vector);
            TS_HEADLINE_OPT = 3754: ts_headline(TEXT, TSQUERY, TEXT) -> TEXT, null Strict, Stable, Propagate, scalar(headline);
            TS_HEADLINE = 3755: ts_headline(TEXT, TSQUERY) -> TEXT, null Strict, Stable, Propagate, scalar(headline);
            TS_HEADLINE_JSONB_BYID_OPT = 4201: ts_headline(REGCONFIG, JSONB, TSQUERY, TEXT) -> JSONB, null Strict, Immutable, Propagate, scalar(headline);
            TS_HEADLINE_JSONB_BYID = 4202: ts_headline(REGCONFIG, JSONB, TSQUERY) -> JSONB, null Strict, Immutable, Propagate, scalar(headline);
            TS_HEADLINE_JSONB_OPT = 4203: ts_headline(JSONB, TSQUERY, TEXT) -> JSONB, null Strict, Stable, Propagate, scalar(headline);
            TS_HEADLINE_JSONB = 4204: ts_headline(JSONB, TSQUERY) -> JSONB, null Strict, Stable, Propagate, scalar(headline);
            TS_HEADLINE_JSON_BYID_OPT = 4205: ts_headline(REGCONFIG, JSON, TSQUERY, TEXT) -> JSON, null Strict, Immutable, Propagate, scalar(headline);
            TS_HEADLINE_JSON_BYID = 4206: ts_headline(REGCONFIG, JSON, TSQUERY) -> JSON, null Strict, Immutable, Propagate, scalar(headline);
            TS_HEADLINE_JSON_OPT = 4207: ts_headline(JSON, TSQUERY, TEXT) -> JSON, null Strict, Stable, Propagate, scalar(headline);
            TS_HEADLINE_JSON = 4208: ts_headline(JSON, TSQUERY) -> JSON, null Strict, Stable, Propagate, scalar(headline);
            JSONB_STRING_TO_TSVECTOR = 4209: to_tsvector(JSONB) -> TSVECTOR, null Strict, Stable, Propagate, scalar(document_vector);
            JSON_STRING_TO_TSVECTOR = 4210: to_tsvector(JSON) -> TSVECTOR, null Strict, Stable, Propagate, scalar(document_vector);
            JSONB_STRING_TO_TSVECTOR_BYID = 4211: to_tsvector(REGCONFIG, JSONB) -> TSVECTOR, null Strict, Immutable, Propagate, scalar(document_vector);
            JSON_STRING_TO_TSVECTOR_BYID = 4212: to_tsvector(REGCONFIG, JSON) -> TSVECTOR, null Strict, Immutable, Propagate, scalar(document_vector);
            JSONB_TO_TSVECTOR = 4213: jsonb_to_tsvector(JSONB, JSONB) -> TSVECTOR, null Strict, Stable, Propagate, scalar(document_vector);
            JSONB_TO_TSVECTOR_BYID = 4214: jsonb_to_tsvector(REGCONFIG, JSONB, JSONB) -> TSVECTOR, null Strict, Immutable, Propagate, scalar(document_vector);
            JSON_TO_TSVECTOR = 4215: json_to_tsvector(JSON, JSONB) -> TSVECTOR, null Strict, Stable, Propagate, scalar(document_vector);
            JSON_TO_TSVECTOR_BYID = 4216: json_to_tsvector(REGCONFIG, JSON, JSONB) -> TSVECTOR, null Strict, Immutable, Propagate, scalar(document_vector);
            TSVECTOR_LT = 3616: tsvector_lt(TSVECTOR, TSVECTOR) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 3627 Lt;
            TSVECTOR_LE = 3617: tsvector_le(TSVECTOR, TSVECTOR) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 3628 Le;
            TSVECTOR_EQ = 3618: tsvector_eq(TSVECTOR, TSVECTOR) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 3629 Eq;
            TSVECTOR_NE = 3619: tsvector_ne(TSVECTOR, TSVECTOR) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 3630 Ne;
            TSVECTOR_GE = 3620: tsvector_ge(TSVECTOR, TSVECTOR) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 3631 Ge;
            TSVECTOR_GT = 3621: tsvector_gt(TSVECTOR, TSVECTOR) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 3632 Gt;
            JSONB_LT = 4039: jsonb_lt(JSONB, JSONB) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 3242 Lt;
            JSONB_GT = 4040: jsonb_gt(JSONB, JSONB) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 3243 Gt;
            JSONB_LE = 4041: jsonb_le(JSONB, JSONB) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 3244 Le;
            JSONB_GE = 4042: jsonb_ge(JSONB, JSONB) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 3245 Ge;
            JSONB_CMP = 4044: jsonb_cmp(JSONB, JSONB) -> INT4, null Strict, Immutable, Propagate, scalar(jsonb_cmp);
            JSONB_PRETTY = 3306: jsonb_pretty(JSONB) -> TEXT, null Strict, Immutable, Propagate, scalar(jsonb_pretty);
            JSONB_EQ = 4043: jsonb_eq(JSONB, JSONB) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 3240 Eq;
            JSONB_NE = 4038: jsonb_ne(JSONB, JSONB) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 3241 Ne;

            TID_BLOCK = 6515: tid_block(TID) -> INT8, null Strict, Immutable, Propagate, scalar(tid_block);
            TID_OFFSET = 6516: tid_offset(TID) -> INT4, null Strict, Immutable, Propagate, scalar(tid_offset);
            TIDGT = 2790: tidgt(TID, TID) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 2800 Gt;
            TIDLT = 2791: tidlt(TID, TID) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 2799 Lt;
            TIDGE = 2792: tidge(TID, TID) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 2802 Ge;
            TIDLE = 2793: tidle(TID, TID) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 2801 Le;
            BTTIDCMP = 2794: bttidcmp(TID, TID) -> INT4, null Strict, Immutable, Propagate, scalar(integer_cmp);
            TIDLARGER = 2795: tidlarger(TID, TID) -> TID, null Strict, Immutable, Propagate, support;
            TIDSMALLER = 2796: tidsmaller(TID, TID) -> TID, null Strict, Immutable, Propagate, support;
            MAX_TID = 2797: max(TID) -> TID, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            MIN_TID = 2798: min(TID) -> TID, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            TIDEQ = 1292: tideq(TID, TID) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 387 Eq;
            TIDNE = 1265: tidne(TID, TID) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 402 Ne;
            MACADDR_EQ = 830: macaddr_eq(MACADDR, MACADDR) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1220 Eq;
            MACADDR_LT = 831: macaddr_lt(MACADDR, MACADDR) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1222 Lt;
            MACADDR_LE = 832: macaddr_le(MACADDR, MACADDR) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1223 Le;
            MACADDR_GT = 833: macaddr_gt(MACADDR, MACADDR) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1224 Gt;
            MACADDR_GE = 834: macaddr_ge(MACADDR, MACADDR) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1225 Ge;
            MACADDR_NE = 835: macaddr_ne(MACADDR, MACADDR) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1221 Ne;
            MACADDR_CMP = 836: macaddr_cmp(MACADDR, MACADDR) -> INT4, null Strict, Immutable, Propagate, scalar(mac_operation);
            MACADDR_TRUNC = 753: trunc(MACADDR) -> MACADDR, null Strict, Immutable, Propagate, scalar(mac_operation);
            MACADDR_NOT = 3144: macaddr_not(MACADDR) -> MACADDR, null Strict, Immutable, Propagate, scalar(mac_operation), operator 3147 "~";
            MACADDR_AND = 3145: macaddr_and(MACADDR, MACADDR) -> MACADDR, null Strict, Immutable, Propagate, scalar(mac_operation), operator 3148 "&";
            MACADDR_OR = 3146: macaddr_or(MACADDR, MACADDR) -> MACADDR, null Strict, Immutable, Propagate, scalar(mac_operation), operator 3149 "|";
            MACADDR8_EQ = 4113: macaddr8_eq(MACADDR8, MACADDR8) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 3362 Eq;
            MACADDR8_LT = 4114: macaddr8_lt(MACADDR8, MACADDR8) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 3364 Lt;
            MACADDR8_LE = 4115: macaddr8_le(MACADDR8, MACADDR8) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 3365 Le;
            MACADDR8_GT = 4116: macaddr8_gt(MACADDR8, MACADDR8) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 3366 Gt;
            MACADDR8_GE = 4117: macaddr8_ge(MACADDR8, MACADDR8) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 3367 Ge;
            MACADDR8_NE = 4118: macaddr8_ne(MACADDR8, MACADDR8) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 3363 Ne;
            MACADDR8_CMP = 4119: macaddr8_cmp(MACADDR8, MACADDR8) -> INT4, null Strict, Immutable, Propagate, scalar(mac_operation);
            MACADDR8_TRUNC = 4112: trunc(MACADDR8) -> MACADDR8, null Strict, Immutable, Propagate, scalar(mac_operation);
            MACADDR8_NOT = 4120: macaddr8_not(MACADDR8) -> MACADDR8, null Strict, Immutable, Propagate, scalar(mac_operation), operator 3368 "~";
            MACADDR8_AND = 4121: macaddr8_and(MACADDR8, MACADDR8) -> MACADDR8, null Strict, Immutable, Propagate, scalar(mac_operation), operator 3369 "&";
            MACADDR8_OR = 4122: macaddr8_or(MACADDR8, MACADDR8) -> MACADDR8, null Strict, Immutable, Propagate, scalar(mac_operation), operator 3370 "|";
            MACADDR_TO_MACADDR8 = 4123: macaddr8(MACADDR) -> MACADDR8, null Strict, Immutable, Propagate, scalar(convert);
            MACADDR8_TO_MACADDR = 4124: macaddr(MACADDR8) -> MACADDR, null Strict, Immutable, Propagate, scalar(convert);
            MACADDR8_SET7BIT = 4125: macaddr8_set7bit(MACADDR8) -> MACADDR8, null Strict, Immutable, Propagate, scalar(mac_operation);
            BYTEA_TO_UUID = 6511: uuid(BYTEA) -> UUID, null Strict, Immutable, Propagate, scalar(convert);
            UUID_TO_BYTEA = 6510: bytea(UUID) -> BYTEA, null Strict, Immutable, Propagate, scalar(convert);
            FLOAT4SEND = 2425: float4send(FLOAT4) -> BYTEA, null Strict, Immutable, Propagate, scalar(convert);
            FLOAT8SEND = 2427: float8send(FLOAT8) -> BYTEA, null Strict, Immutable, Propagate, scalar(convert);
            UUID_SEND = 2962: uuid_send(UUID) -> BYTEA, null Strict, Immutable, Propagate, scalar(convert);
            UUID_EQ = 2956: uuid_eq(UUID, UUID) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 2972 Eq;
            UUID_NE = 2959: uuid_ne(UUID, UUID) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 2973 Ne;
            UUID_LT = 2954: uuid_lt(UUID, UUID) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 2974 Lt;
            UUID_LE = 2955: uuid_le(UUID, UUID) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 2976 Le;
            UUID_GT = 2958: uuid_gt(UUID, UUID) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 2975 Gt;
            UUID_GE = 2957: uuid_ge(UUID, UUID) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 2977 Ge;
            XIDEQINT4 = 1319: xideqint4(XID, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 353 Eq;
            XIDNEQINT4 = 3309: xidneqint4(XID, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 3316 Ne;
            ARRAY_APPEND = 378: array_append(ANYCOMPATIBLEARRAY, ANYCOMPATIBLE) -> ANYCOMPATIBLEARRAY, null CalledOnNullInput, Immutable, Always, scalar(array_append), operator 349 "||";
            ARRAY_PREPEND = 379: array_prepend(ANYCOMPATIBLE, ANYCOMPATIBLEARRAY) -> ANYCOMPATIBLEARRAY, null CalledOnNullInput, Immutable, Always, scalar(array_prepend), operator 374 "||";
            INT2SHL = 1896: int2shl(INT2, INT4) -> INT2, null Strict, Immutable, Propagate, scalar(int2shl), operator 1878 "<<";
            INT4SHL = 1902: int4shl(INT4, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(int4shl), operator 1884 "<<";
            INT8SHL = 1908: int8shl(INT8, INT4) -> INT8, null Strict, Immutable, Propagate, scalar(int8shl), operator 1890 "<<";
            JSON_EXTRACT_PATH = 3951: json_extract_path(JSON, TEXT_ARRAY) -> JSON, variadic TEXT, null Strict, Immutable, Always, scalar(json_extract_path), operator 3966 "#>";
            JSON_EXTRACT_PATH_TEXT = 3953: json_extract_path_text(JSON, TEXT_ARRAY) -> TEXT, variadic TEXT, null Strict, Immutable, Always, scalar(json_extract_path_text), operator 3967 "#>>";
            JSONB_EXTRACT_PATH = 3217: jsonb_extract_path(JSONB, TEXT_ARRAY) -> JSONB, variadic TEXT, null Strict, Immutable, Always, scalar(json_extract_path), operator 3213 "#>";
            JSONB_EXTRACT_PATH_TEXT = 3940: jsonb_extract_path_text(JSONB, TEXT_ARRAY) -> TEXT, variadic TEXT, null Strict, Immutable, Always, scalar(json_extract_path_text), operator 3206 "#>>";
            JSON_OBJECT_FIELD = 3947: json_object_field(JSON, TEXT) -> JSON, null Strict, Immutable, Always, scalar(json_object_field), operator 3962 "->";
            JSON_OBJECT_FIELD_TEXT = 3948: json_object_field_text(JSON, TEXT) -> TEXT, null Strict, Immutable, Always, scalar(json_object_field_text), operator 3963 "->>";
            JSON_ARRAY_ELEMENT = 3949: json_array_element(JSON, INT4) -> JSON, null Strict, Immutable, Always, scalar(json_array_element), operator 3964 "->";
            JSON_ARRAY_ELEMENT_TEXT = 3950: json_array_element_text(JSON, INT4) -> TEXT, null Strict, Immutable, Always, scalar(json_array_element_text), operator 3965 "->>";
            JSONB_OBJECT_FIELD = 3478: jsonb_object_field(JSONB, TEXT) -> JSONB, null Strict, Immutable, Always, scalar(jsonb_object_field), operator 3211 "->";
            JSONB_OBJECT_FIELD_TEXT = 3214: jsonb_object_field_text(JSONB, TEXT) -> TEXT, null Strict, Immutable, Always, scalar(jsonb_object_field_text), operator 3477 "->>";
            JSONB_ARRAY_ELEMENT = 3215: jsonb_array_element(JSONB, INT4) -> JSONB, null Strict, Immutable, Always, scalar(jsonb_array_element), operator 3212 "->";
            JSONB_ARRAY_ELEMENT_TEXT = 3216: jsonb_array_element_text(JSONB, INT4) -> TEXT, null Strict, Immutable, Always, scalar(jsonb_array_element_text), operator 3481 "->>";
            JSONB_CONCAT = 3301: jsonb_concat(JSONB, JSONB) -> JSONB, null Strict, Immutable, Propagate, scalar(jsonb_concat), operator 3284 "||";
            JSONB_PATH_EXISTS = 4005: jsonb_path_exists(JSONB, JSONPATH, JSONB, BOOL) -> BOOL, null Strict, Immutable, Always, scalar(jsonb_path);
            JSONB_PATH_QUERY = 4006: jsonb_path_query(JSONB, JSONPATH, JSONB, BOOL) -> JSONB, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonbPathQuery);
            JSONB_PATH_QUERY_ARRAY = 4007: jsonb_path_query_array(JSONB, JSONPATH, JSONB, BOOL) -> JSONB, null Strict, Immutable, Always, scalar(jsonb_path);
            JSONB_PATH_QUERY_FIRST = 4008: jsonb_path_query_first(JSONB, JSONPATH, JSONB, BOOL) -> JSONB, null Strict, Immutable, Always, scalar(jsonb_path);
            JSONB_PATH_MATCH = 4009: jsonb_path_match(JSONB, JSONPATH, JSONB, BOOL) -> BOOL, null Strict, Immutable, Always, scalar(jsonb_path);
            JSONB_PATH_EXISTS_TZ = 1177: jsonb_path_exists_tz(JSONB, JSONPATH, JSONB, BOOL) -> BOOL, null Strict, Stable, Always, scalar(jsonb_path);
            JSONB_PATH_QUERY_TZ = 1179: jsonb_path_query_tz(JSONB, JSONPATH, JSONB, BOOL) -> JSONB, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonbPathQueryTz);
            JSONB_PATH_QUERY_ARRAY_TZ = 1180: jsonb_path_query_array_tz(JSONB, JSONPATH, JSONB, BOOL) -> JSONB, null Strict, Stable, Always, scalar(jsonb_path);
            JSONB_PATH_QUERY_FIRST_TZ = 2023: jsonb_path_query_first_tz(JSONB, JSONPATH, JSONB, BOOL) -> JSONB, null Strict, Stable, Always, scalar(jsonb_path);
            JSONB_PATH_MATCH_TZ = 2030: jsonb_path_match_tz(JSONB, JSONPATH, JSONB, BOOL) -> BOOL, null Strict, Stable, Always, scalar(jsonb_path);
            JSONB_PATH_EXISTS_OPR = 4010: jsonb_path_exists_opr(JSONB, JSONPATH) -> BOOL, null Strict, Immutable, Propagate, scalar(jsonb_path), operator 4012 "@?";
            JSONB_PATH_MATCH_OPR = 4011: jsonb_path_match_opr(JSONB, JSONPATH) -> BOOL, null Strict, Immutable, Propagate, scalar(jsonb_path), operator 4013 "@@";
            JSONB_CONTAINS = 4046: jsonb_contains(JSONB, JSONB) -> BOOL, null Strict, Immutable, Propagate, scalar(jsonb_contains), operator 3246 "@>";
            JSONB_CONTAINED = 4050: jsonb_contained(JSONB, JSONB) -> BOOL, null Strict, Immutable, Propagate, scalar(jsonb_contained), operator 3250 "<@";
            JSONB_EXISTS = 4047: jsonb_exists(JSONB, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(jsonb_exists), operator 3247 "?";
            RI_FKEY_CHECK_INS = 1644: RI_FKey_check_ins() -> TRIGGER, null Strict, Volatile, Propagate, declaration_only, implementation Implementation::ReferentialTrigger;
            RI_FKEY_CHECK_UPD = 1645: RI_FKey_check_upd() -> TRIGGER, null Strict, Volatile, Propagate, declaration_only, implementation Implementation::ReferentialTrigger;
            RI_FKEY_CASCADE_DEL = 1646: RI_FKey_cascade_del() -> TRIGGER, null Strict, Volatile, Propagate, declaration_only, implementation Implementation::ReferentialTrigger;
            RI_FKEY_CASCADE_UPD = 1647: RI_FKey_cascade_upd() -> TRIGGER, null Strict, Volatile, Propagate, declaration_only, implementation Implementation::ReferentialTrigger;
            RI_FKEY_RESTRICT_DEL = 1648: RI_FKey_restrict_del() -> TRIGGER, null Strict, Volatile, Propagate, declaration_only, implementation Implementation::ReferentialTrigger;
            RI_FKEY_RESTRICT_UPD = 1649: RI_FKey_restrict_upd() -> TRIGGER, null Strict, Volatile, Propagate, declaration_only, implementation Implementation::ReferentialTrigger;
            RI_FKEY_SETNULL_DEL = 1650: RI_FKey_setnull_del() -> TRIGGER, null Strict, Volatile, Propagate, declaration_only, implementation Implementation::ReferentialTrigger;
            RI_FKEY_SETNULL_UPD = 1651: RI_FKey_setnull_upd() -> TRIGGER, null Strict, Volatile, Propagate, declaration_only, implementation Implementation::ReferentialTrigger;
            RI_FKEY_SETDEFAULT_DEL = 1652: RI_FKey_setdefault_del() -> TRIGGER, null Strict, Volatile, Propagate, declaration_only, implementation Implementation::ReferentialTrigger;
            RI_FKEY_SETDEFAULT_UPD = 1653: RI_FKey_setdefault_upd() -> TRIGGER, null Strict, Volatile, Propagate, declaration_only, implementation Implementation::ReferentialTrigger;
            RI_FKEY_NOACTION_DEL = 1654: RI_FKey_noaction_del() -> TRIGGER, null Strict, Volatile, Propagate, declaration_only, implementation Implementation::ReferentialTrigger;
            RI_FKEY_NOACTION_UPD = 1655: RI_FKey_noaction_upd() -> TRIGGER, null Strict, Volatile, Propagate, declaration_only, implementation Implementation::ReferentialTrigger;
            CASH_WORDS = 935: cash_words(MONEY) -> TEXT, null Strict, Immutable, Propagate, scalar(cash_words);
            NUMERIC_MONEY = 3823: numeric(MONEY) -> NUMERIC, null Strict, Stable, Propagate, scalar(convert);
            MONEY_NUMERIC = 3824: money(NUMERIC) -> MONEY, null Strict, Stable, Propagate, scalar(convert);
            MONEY_INT4 = 3811: money(INT4) -> MONEY, null Strict, Stable, Propagate, scalar(convert);
            MONEY_INT8 = 3812: money(INT8) -> MONEY, null Strict, Stable, Propagate, scalar(convert);
            INT4GCD = 5044: gcd(INT4, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(gcd);
            INT8GCD = 5045: gcd(INT8, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(gcd);
            INT4LCM = 5046: lcm(INT4, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(lcm);
            INT8LCM = 5047: lcm(INT8, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(lcm);
            TO_CHAR_TIMESTAMP = 2049: to_char(TIMESTAMP, TEXT) -> TEXT, null Strict, Stable, Always, scalar(format_temporal);
            TO_CHAR_TIMESTAMPTZ = 1770: to_char(TIMESTAMPTZ, TEXT) -> TEXT, null Strict, Stable, Always, scalar(format_temporal);
            TO_CHAR_INTERVAL = 1768: to_char(INTERVAL, TEXT) -> TEXT, null Strict, Stable, Always, scalar(format_temporal);
            TO_NUMBER = 1777: to_number(TEXT, TEXT) -> NUMERIC, null Strict, Stable, Always, scalar(parse_number);
            TO_CHAR_NUMERIC = 1772: to_char(NUMERIC, TEXT) -> TEXT, null Strict, Stable, Propagate, scalar(format_number);
            TO_CHAR_FLOAT4 = 1775: to_char(FLOAT4, TEXT) -> TEXT, null Strict, Stable, Propagate, scalar(format_number);
            TO_CHAR_FLOAT8 = 1776: to_char(FLOAT8, TEXT) -> TEXT, null Strict, Stable, Propagate, scalar(format_number);
            TO_CHAR_INT4_TEXT = 1773: to_char(INT4, TEXT) -> TEXT, null Strict, Stable, Propagate, scalar(format_integer);
            TO_CHAR_INT8_TEXT = 1774: to_char(INT8, TEXT) -> TEXT, null Strict, Stable, Propagate, scalar(format_integer);
            PG_GET_VIEWDEF_TEXT = 1640: pg_get_viewdef(TEXT) -> TEXT, null Strict, Stable, Always, scalar(view_definition), implementation Implementation::ViewDefinition;
            PG_GET_VIEWDEF_OID = 1641: pg_get_viewdef(OID) -> TEXT, null Strict, Stable, Always, scalar(view_definition), implementation Implementation::ViewDefinition;
            PG_GET_VIEWDEF_TEXT_BOOL = 2505: pg_get_viewdef(TEXT, BOOL) -> TEXT, null Strict, Stable, Always, scalar(view_definition), implementation Implementation::ViewDefinition;
            PG_GET_VIEWDEF_OID_BOOL = 2506: pg_get_viewdef(OID, BOOL) -> TEXT, null Strict, Stable, Always, scalar(view_definition), implementation Implementation::ViewDefinition;
            PG_GET_VIEWDEF_OID_INT4 = 3159: pg_get_viewdef(OID, INT4) -> TEXT, null Strict, Stable, Always, scalar(view_definition), implementation Implementation::ViewDefinition;
            SETSEED = 1599: setseed(FLOAT8) -> VOID, null Strict, Volatile, Propagate, scalar(setseed);
            RANDOM_NORMAL = 6212: random_normal(FLOAT8, FLOAT8) -> FLOAT8, null Strict, Volatile, Propagate, scalar(random_normal);
            RANDOM_NUMERIC_NUMERIC = 6341: random(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Volatile, Propagate, scalar(random);
            RANDOM_DATE_DATE = 6431: random(DATE, DATE) -> DATE, null Strict, Volatile, Propagate, scalar(random);
            RANDOM_TIMESTAMP_TIMESTAMP = 6432: random(TIMESTAMP, TIMESTAMP) -> TIMESTAMP, null Strict, Volatile, Propagate, scalar(random);
            RANDOM_TIMESTAMPTZ_TIMESTAMPTZ = 6433: random(TIMESTAMPTZ, TIMESTAMPTZ) -> TIMESTAMPTZ, null Strict, Volatile, Propagate, scalar(random);
            RANDOM = 1598: random() -> FLOAT8, null Strict, Volatile, Propagate, scalar(random);
            RANDOM_INT4_INT4 = 6339: random(INT4, INT4) -> INT4, null Strict, Volatile, Propagate, scalar(random);
            RANDOM_INT8_INT8 = 6340: random(INT8, INT8) -> INT8, null Strict, Volatile, Propagate, scalar(random);
            TO_REGPROC = 3494: to_regproc(TEXT) -> REGPROC, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToRegproc);
            TO_REGPROCEDURE = 3479: to_regprocedure(TEXT) -> REGPROCEDURE, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToRegprocedure);
            TO_REGTYPE = 3493: to_regtype(TEXT) -> REGTYPE, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToRegtype);
            TO_REGTYPEMOD = 6317: to_regtypemod(TEXT) -> INT4, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToRegtypemod);
            TO_REGCLASS = 3495: to_regclass(TEXT) -> REGCLASS, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToRegclass);
            TO_REGOPER = 3492: to_regoper(TEXT) -> REGOPER, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToObject(Oid::REGOPER));
            TO_REGOPERATOR = 3476: to_regoperator(TEXT) -> REGOPERATOR, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToObject(Oid::REGOPERATOR));
            TO_REGCOLLATION = 4195: to_regcollation(TEXT) -> REGCOLLATION, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToObject(Oid::REGCOLLATION));
            TO_REGDATABASE = 6487: to_regdatabase(TEXT) -> REGDATABASE, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToObject(Oid::REGDATABASE));
            TO_REGROLE = 4093: to_regrole(TEXT) -> REGROLE, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToRegrole);
            TO_REGNAMESPACE = 4086: to_regnamespace(TEXT) -> REGNAMESPACE, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToRegnamespace);
            AVG_INT8 = 2100: avg(INT8) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            AVG_INT4 = 2101: avg(INT4) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            AVG_INT2 = 2102: avg(INT2) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            INT2_ACCUM = 1834: int2_accum(INTERNAL, INT2) -> INTERNAL, null CalledOnNullInput, Immutable, Always, transition(integer_statistic);
            INT4_ACCUM = 1835: int4_accum(INTERNAL, INT4) -> INTERNAL, null CalledOnNullInput, Immutable, Always, transition(integer_statistic);
            INT8_ACCUM = 1836: int8_accum(INTERNAL, INT8) -> INTERNAL, null CalledOnNullInput, Immutable, Always, transition(integer_statistic);
            NUMERIC_POLY_COMBINE = 3338: numeric_poly_combine(INTERNAL, INTERNAL) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            NUMERIC_POLY_SERIALIZE = 3339: numeric_poly_serialize(INTERNAL) -> BYTEA, null Strict, Immutable, Always, support;
            NUMERIC_POLY_DESERIALIZE = 3340: numeric_poly_deserialize(BYTEA, INTERNAL) -> INTERNAL, null Strict, Immutable, Always, support;
            INT2_ACCUM_INV = 3567: int2_accum_inv(INTERNAL, INT2) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            INT4_ACCUM_INV = 3568: int4_accum_inv(INTERNAL, INT4) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            INT8_ACCUM_INV = 3569: int8_accum_inv(INTERNAL, INT8) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            NUMERIC_POLY_VAR_POP = 3390: numeric_poly_var_pop(INTERNAL) -> NUMERIC, null CalledOnNullInput, Immutable, Always, final_function(numeric_var_pop);
            NUMERIC_POLY_VAR_SAMP = 3391: numeric_poly_var_samp(INTERNAL) -> NUMERIC, null CalledOnNullInput, Immutable, Always, final_function(numeric_var_samp);
            NUMERIC_POLY_STDDEV_POP = 3392: numeric_poly_stddev_pop(INTERNAL) -> NUMERIC, null CalledOnNullInput, Immutable, Always, final_function(numeric_stddev_pop);
            NUMERIC_POLY_STDDEV_SAMP = 3393: numeric_poly_stddev_samp(INTERNAL) -> NUMERIC, null CalledOnNullInput, Immutable, Always, final_function(numeric_stddev_samp);
            VAR_POP_INT8 = 2718: var_pop(INT8) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VAR_POP_INT4 = 2719: var_pop(INT4) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VAR_POP_INT2 = 2720: var_pop(INT2) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VAR_SAMP_INT8 = 2641: var_samp(INT8) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VAR_SAMP_INT4 = 2642: var_samp(INT4) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VAR_SAMP_INT2 = 2643: var_samp(INT2) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VARIANCE_INT8 = 2148: variance(INT8) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VARIANCE_INT4 = 2149: variance(INT4) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VARIANCE_INT2 = 2150: variance(INT2) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_POP_INT8 = 2724: stddev_pop(INT8) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_POP_INT4 = 2725: stddev_pop(INT4) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_POP_INT2 = 2726: stddev_pop(INT2) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_SAMP_INT8 = 2712: stddev_samp(INT8) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_SAMP_INT4 = 2713: stddev_samp(INT4) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_SAMP_INT2 = 2714: stddev_samp(INT2) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_INT8 = 2154: stddev(INT8) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_INT4 = 2155: stddev(INT4) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_INT2 = 2156: stddev(INT2) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VARIANCE_NUMERIC = 2153: variance(NUMERIC) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_NUMERIC = 2159: stddev(NUMERIC) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VAR_SAMP_NUMERIC = 2646: var_samp(NUMERIC) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_SAMP_NUMERIC = 2717: stddev_samp(NUMERIC) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VAR_POP_NUMERIC = 2723: var_pop(NUMERIC) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_POP_NUMERIC = 2729: stddev_pop(NUMERIC) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            AVG_NUMERIC = 2103: avg(NUMERIC) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            AVG_FLOAT4 = 2104: avg(FLOAT4) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            AVG_FLOAT8 = 2105: avg(FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            AVG_INTERVAL = 2106: avg(INTERVAL) -> INTERVAL, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            ARRAY_AGG_ARRAY = 4053: array_agg(ANYARRAY) -> ANYARRAY, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            ARRAY_AGG = 2335: array_agg(ANYNONARRAY) -> ANYARRAY, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            ORDERED_SET_TRANSITION = 3970: ordered_set_transition(INTERNAL, ANY) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            ORDERED_SET_TRANSITION_MULTI = 3971: ordered_set_transition_multi(INTERNAL, ANY) -> INTERNAL, variadic ANY, null CalledOnNullInput, Immutable, Always, support;
            PERCENTILE_DISC = 3972: percentile_disc(FLOAT8, ANYELEMENT) -> ANYELEMENT, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            PERCENTILE_DISC_FINAL = 3973: percentile_disc_final(INTERNAL, FLOAT8, ANYELEMENT) -> ANYELEMENT, null CalledOnNullInput, Immutable, Always, support;
            PERCENTILE_CONT_FLOAT8 = 3974: percentile_cont(FLOAT8, FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            PERCENTILE_CONT_FLOAT8_FINAL = 3975: percentile_cont_float8_final(INTERNAL, FLOAT8) -> FLOAT8, null CalledOnNullInput, Immutable, Always, support;
            PERCENTILE_CONT_INTERVAL = 3976: percentile_cont(FLOAT8, INTERVAL) -> INTERVAL, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            PERCENTILE_CONT_INTERVAL_FINAL = 3977: percentile_cont_interval_final(INTERNAL, FLOAT8) -> INTERVAL, null CalledOnNullInput, Immutable, Always, support;
            PERCENTILE_DISC_MULTI = 3978: percentile_disc(FLOAT8_ARRAY, ANYELEMENT) -> ANYARRAY, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            PERCENTILE_DISC_MULTI_FINAL = 3979: percentile_disc_multi_final(INTERNAL, FLOAT8_ARRAY, ANYELEMENT) -> ANYARRAY, null CalledOnNullInput, Immutable, Always, support;
            PERCENTILE_CONT_FLOAT8_MULTI = 3980: percentile_cont(FLOAT8_ARRAY, FLOAT8) -> FLOAT8_ARRAY, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            PERCENTILE_CONT_FLOAT8_MULTI_FINAL = 3981: percentile_cont_float8_multi_final(INTERNAL, FLOAT8_ARRAY) -> FLOAT8_ARRAY, null CalledOnNullInput, Immutable, Always, support;
            PERCENTILE_CONT_INTERVAL_MULTI = 3982: percentile_cont(FLOAT8_ARRAY, INTERVAL) -> INTERVAL_ARRAY, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            PERCENTILE_CONT_INTERVAL_MULTI_FINAL = 3983: percentile_cont_interval_multi_final(INTERNAL, FLOAT8_ARRAY) -> INTERVAL_ARRAY, null CalledOnNullInput, Immutable, Always, support;
            MODE = 3984: mode(ANYELEMENT) -> ANYELEMENT, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            MODE_FINAL = 3985: mode_final(INTERNAL, ANYELEMENT) -> ANYELEMENT, null CalledOnNullInput, Immutable, Always, support;
            HYPOTHETICAL_RANK = 3986: rank(ANY) -> INT8, kind Aggregate, variadic ANY, null CalledOnNullInput, Immutable, Always, aggregate;
            RANK_FINAL = 3987: rank_final(INTERNAL, ANY) -> INT8, variadic ANY, null CalledOnNullInput, Immutable, Always, support;
            HYPOTHETICAL_PERCENT_RANK = 3988: percent_rank(ANY) -> FLOAT8, kind Aggregate, variadic ANY, null CalledOnNullInput, Immutable, Always, aggregate;
            PERCENT_RANK_FINAL = 3989: percent_rank_final(INTERNAL, ANY) -> FLOAT8, variadic ANY, null CalledOnNullInput, Immutable, Always, support;
            HYPOTHETICAL_CUME_DIST = 3990: cume_dist(ANY) -> FLOAT8, kind Aggregate, variadic ANY, null CalledOnNullInput, Immutable, Always, aggregate;
            CUME_DIST_FINAL = 3991: cume_dist_final(INTERNAL, ANY) -> FLOAT8, variadic ANY, null CalledOnNullInput, Immutable, Always, support;
            HYPOTHETICAL_DENSE_RANK = 3992: dense_rank(ANY) -> INT8, kind Aggregate, variadic ANY, null CalledOnNullInput, Immutable, Always, aggregate;
            DENSE_RANK_FINAL = 3993: dense_rank_final(INTERNAL, ANY) -> INT8, variadic ANY, null CalledOnNullInput, Immutable, Always, support;
            STRING_AGG = 3538: string_agg(TEXT, TEXT) -> TEXT, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STRING_AGG_BYTEA = 3545: string_agg(BYTEA, BYTEA) -> BYTEA, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            PG_GET_KEYWORDS = 1686: pg_get_keywords() -> RECORD, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Keywords);
            PG_AVAILABLE_EXTENSIONS = 3082: pg_available_extensions() -> RECORD, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::AvailableExtensions);
            GENERATE_SUBSCRIPTS = 1192: generate_subscripts(ANYARRAY, INT4) -> INT4, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::GenerateSubscripts(Oid::ANYARRAY));
            GENERATE_SUBSCRIPTS_REVERSE = 1191: generate_subscripts(ANYARRAY, INT4, BOOL) -> INT4, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::GenerateSubscripts(Oid::ANYARRAY));
            INFORMATION_EXPAND_ARRAY = 13458: _pg_expandarray(ANYARRAY) -> RECORD, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ExpandArray(Oid::ANYARRAY));
            UNNEST = 2331: unnest(ANYARRAY) -> ANYELEMENT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Unnest(Oid::ANYARRAY));
            CURRENT_SCHEMAS = 1403: current_schemas(BOOL) -> NAME_ARRAY, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CurrentSchemas);
            RECORD_SEND = 2403: record_send(RECORD) -> BYTEA, null Strict, Stable, Propagate, scalar(record_send);
            RECORD_IMAGE_EQ = 3181: record_image_eq(RECORD, RECORD) -> BOOL, null Strict, Immutable, Propagate, scalar(record_image), operator 3188 "*=";
            RECORD_IMAGE_NE = 3182: record_image_ne(RECORD, RECORD) -> BOOL, null Strict, Immutable, Propagate, scalar(record_image), operator 3189 "*<>";
            RECORD_IMAGE_LT = 3183: record_image_lt(RECORD, RECORD) -> BOOL, null Strict, Immutable, Propagate, scalar(record_image), operator 3190 "*<";
            RECORD_IMAGE_GT = 3184: record_image_gt(RECORD, RECORD) -> BOOL, null Strict, Immutable, Propagate, scalar(record_image), operator 3191 "*>";
            RECORD_IMAGE_LE = 3185: record_image_le(RECORD, RECORD) -> BOOL, null Strict, Immutable, Propagate, scalar(record_image), operator 3192 "*<=";
            RECORD_IMAGE_GE = 3186: record_image_ge(RECORD, RECORD) -> BOOL, null Strict, Immutable, Propagate, scalar(record_image), operator 3193 "*>=";
            ARRAY_TO_JSON = 3153: array_to_json(ANYARRAY) -> JSON, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToJson(None));
            ARRAY_TO_JSON_PRETTY = 3154: array_to_json(ANYARRAY, BOOL) -> JSON, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToJson(None));
            ROW_TO_JSON = 3155: row_to_json(RECORD) -> JSON, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToJson(None));
            ROW_TO_JSON_PRETTY = 3156: row_to_json(RECORD, BOOL) -> JSON, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToJson(None));
            TO_JSON = 3176: to_json(ANYELEMENT) -> JSON, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ToJson(None));
            LTRIM_TEXT_TEXT = 875: ltrim(TEXT, TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(ltrim_text);
            RTRIM_TEXT_TEXT = 876: rtrim(TEXT, TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(rtrim_text);
            LTRIM_TEXT = 881: ltrim(TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(ltrim_text);
            RTRIM_TEXT = 882: rtrim(TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(rtrim_text);
            BTRIM_TEXT_TEXT = 884: btrim(TEXT, TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(btrim_text);
            BTRIM_TEXT = 885: btrim(TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(btrim_text);
            STARTS_WITH = 3696: starts_with(TEXT, TEXT) -> BOOL, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::StartsWith);
            REPLACE = 2087: replace(TEXT, TEXT, TEXT) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Replace);
            SERIES_TIMESTAMP = 938: generate_series(TIMESTAMP, TIMESTAMP, INTERVAL) -> TIMESTAMP, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TimestampSeries { zoned: false });
            SERIES_TIMESTAMPTZ = 939: generate_series(TIMESTAMPTZ, TIMESTAMPTZ, INTERVAL) -> TIMESTAMPTZ, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TimestampSeries { zoned: true });
            SERIES_TIMESTAMPTZ_ZONE = 6274: generate_series(TIMESTAMPTZ, TIMESTAMPTZ, INTERVAL, TEXT) -> TIMESTAMPTZ, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TimestampSeries { zoned: true });
            GENERATE_SERIES_NUMERIC_STEP = 3259: generate_series(NUMERIC, NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::NumericSeries);
            GENERATE_SERIES_NUMERIC = 3260: generate_series(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::NumericSeries);
            GENERATE_SERIES_STEP = 1066: generate_series(INT4, INT4, INT4) -> INT4, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::GenerateSeries);
            GENERATE_SERIES = 1067: generate_series(INT4, INT4) -> INT4, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::GenerateSeries);
            GENERATE_SERIES_BIGINT_STEP = 1068: generate_series(INT8, INT8, INT8) -> INT8, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::GenerateSeries);
            GENERATE_SERIES_BIGINT = 1069: generate_series(INT8, INT8) -> INT8, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::GenerateSeries);
            PG_PARTITION_TREE = 3423: pg_partition_tree(REGCLASS) -> RECORD, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::PartitionTree);
            PG_SIZE_PRETTY_NUMERIC = 3166: pg_size_pretty(NUMERIC) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SizePretty);
            PG_OPERATOR_IS_VISIBLE = 2082: pg_operator_is_visible(OID) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CatalogVisible(Oid(2617)));
            PG_OPCLASS_IS_VISIBLE = 2083: pg_opclass_is_visible(OID) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CatalogVisible(Oid(2616)));
            PG_OPFAMILY_IS_VISIBLE = 3829: pg_opfamily_is_visible(OID) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CatalogVisible(Oid(2753)));
            PG_CONVERSION_IS_VISIBLE = 2093: pg_conversion_is_visible(OID) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CatalogVisible(Oid(2607)));
            PG_STATISTICS_OBJ_IS_VISIBLE = 3403: pg_statistics_obj_is_visible(OID) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CatalogVisible(Oid(3381)));
            PG_TS_PARSER_IS_VISIBLE = 3756: pg_ts_parser_is_visible(OID) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CatalogVisible(Oid(3601)));
            PG_TS_DICT_IS_VISIBLE = 3757: pg_ts_dict_is_visible(OID) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CatalogVisible(Oid(3600)));
            PG_TS_TEMPLATE_IS_VISIBLE = 3768: pg_ts_template_is_visible(OID) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CatalogVisible(Oid(3764)));
            PG_TS_CONFIG_IS_VISIBLE = 3758: pg_ts_config_is_visible(OID) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CatalogVisible(Oid(3602)));
            PG_COLLATION_IS_VISIBLE = 3815: pg_collation_is_visible(OID) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CatalogVisible(Oid(3456)));
            SHOBJ_DESCRIPTION = 1993: shobj_description(OID, NAME) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SharedDescription);
            GETDATABASEENCODING = 1039: getdatabaseencoding() -> NAME, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::DatabaseEncoding);
            PG_CHAR_TO_ENCODING = 1264: pg_char_to_encoding(NAME) -> INT4, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::EncodingId);
            PG_TABLESPACE_LOCATION = 3778: pg_tablespace_location(OID) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TablespaceLocation);
            PG_TABLESPACE_SIZE_OID = 2322: pg_tablespace_size(OID) -> INT8, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::TablespaceSize);
            PG_TABLESPACE_SIZE_NAME = 2323: pg_tablespace_size(NAME) -> INT8, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::TablespaceSizeByName);
            PG_DATABASE_SIZE_NAME = 2168: pg_database_size(NAME) -> INT8, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::DatabaseSize);
            PG_DATABASE_SIZE_OID = 2324: pg_database_size(OID) -> INT8, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::DatabaseSizeByOid);
            HAS_COLUMN_PRIVILEGE_NAME_TEXT_TEXT_TEXT = 3012: has_column_privilege(NAME, TEXT, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ColumnPrivilege);
            HAS_COLUMN_PRIVILEGE_NAME_TEXT_INT2_TEXT = 3013: has_column_privilege(NAME, TEXT, INT2, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ColumnPrivilege);
            HAS_COLUMN_PRIVILEGE_NAME_OID_TEXT_TEXT = 3014: has_column_privilege(NAME, OID, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ColumnPrivilege);
            HAS_COLUMN_PRIVILEGE_NAME_OID_INT2_TEXT = 3015: has_column_privilege(NAME, OID, INT2, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ColumnPrivilege);
            HAS_COLUMN_PRIVILEGE_OID_TEXT_TEXT_TEXT = 3016: has_column_privilege(OID, TEXT, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ColumnPrivilege);
            HAS_COLUMN_PRIVILEGE_OID_TEXT_INT2_TEXT = 3017: has_column_privilege(OID, TEXT, INT2, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ColumnPrivilege);
            HAS_COLUMN_PRIVILEGE_OID_OID_TEXT_TEXT = 3018: has_column_privilege(OID, OID, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ColumnPrivilege);
            HAS_COLUMN_PRIVILEGE_OID_OID_INT2_TEXT = 3019: has_column_privilege(OID, OID, INT2, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ColumnPrivilege);
            HAS_COLUMN_PRIVILEGE_TEXT_TEXT_TEXT = 3020: has_column_privilege(TEXT, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ColumnPrivilege);
            HAS_COLUMN_PRIVILEGE_TEXT_INT2_TEXT = 3021: has_column_privilege(TEXT, INT2, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ColumnPrivilege);
            HAS_COLUMN_PRIVILEGE_OID_TEXT_TEXT = 3022: has_column_privilege(OID, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ColumnPrivilege);
            HAS_COLUMN_PRIVILEGE_OID_INT2_TEXT = 3023: has_column_privilege(OID, INT2, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ColumnPrivilege);
            HAS_ANY_COLUMN_PRIVILEGE_NAME_TEXT_TEXT = 3024: has_any_column_privilege(NAME, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::AnyColumnPrivilege);
            HAS_ANY_COLUMN_PRIVILEGE_NAME_OID_TEXT = 3025: has_any_column_privilege(NAME, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::AnyColumnPrivilege);
            HAS_ANY_COLUMN_PRIVILEGE_OID_TEXT_TEXT = 3026: has_any_column_privilege(OID, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::AnyColumnPrivilege);
            HAS_ANY_COLUMN_PRIVILEGE_OID_OID_TEXT = 3027: has_any_column_privilege(OID, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::AnyColumnPrivilege);
            HAS_ANY_COLUMN_PRIVILEGE_TEXT_TEXT = 3028: has_any_column_privilege(TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::AnyColumnPrivilege);
            HAS_ANY_COLUMN_PRIVILEGE_OID_TEXT = 3029: has_any_column_privilege(OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::AnyColumnPrivilege);
            PG_GET_ACL = 6385: pg_get_acl(OID, OID, INT4) -> ACLITEM_ARRAY, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ObjectAcl);
            HAS_TABLE_PRIVILEGE_NAME_TEXT_TEXT = 1922: has_table_privilege(NAME, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TablePrivilege);
            HAS_TABLE_PRIVILEGE_NAME_OID_TEXT = 1923: has_table_privilege(NAME, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TablePrivilege);
            HAS_TABLE_PRIVILEGE_OID_TEXT_TEXT = 1924: has_table_privilege(OID, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TablePrivilege);
            HAS_TABLE_PRIVILEGE_OID_OID_TEXT = 1925: has_table_privilege(OID, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TablePrivilege);
            HAS_TABLE_PRIVILEGE_TEXT_TEXT = 1926: has_table_privilege(TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TablePrivilege);
            HAS_TABLE_PRIVILEGE_OID_TEXT = 1927: has_table_privilege(OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TablePrivilege);
            LO_OPEN_OID_INT4 = 952: lo_open(OID, INT4) -> INT4, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::LoOpen);
            LO_CLOSE_INT4 = 953: lo_close(INT4) -> INT4, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::LoClose);
            LOREAD_INT4_INT4 = 954: loread(INT4, INT4) -> BYTEA, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::LoRead);
            LOWRITE_INT4_BYTEA = 955: lowrite(INT4, BYTEA) -> INT4, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::LoWrite);
            LO_TRUNCATE_INT4_INT4 = 1004: lo_truncate(INT4, INT4) -> INT4, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::LoTruncate);
            LO_GET_OID = 3458: lo_get(OID) -> BYTEA, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::LoGet);
            LO_GET_OID_INT8_INT4 = 3459: lo_get(OID, INT8, INT4) -> BYTEA, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::LoGet);
            LO_PUT_OID_INT8_BYTEA = 3460: lo_put(OID, INT8, BYTEA) -> VOID, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::LoPut);
            LO_IMPORT_TEXT = 764: lo_import(TEXT) -> OID, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::LoImport);
            LO_IMPORT_TEXT_OID = 767: lo_import(TEXT, OID) -> OID, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::LoImport);
            LO_EXPORT_OID_TEXT = 765: lo_export(OID, TEXT) -> INT4, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::LoExport);
            MAKEACLITEM = 1365: makeaclitem(OID, OID, TEXT, BOOL) -> ACLITEM, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::MakeAclItem);
            PG_INPUT_IS_VALID = 6210: pg_input_is_valid(TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::InputIsValid);
            PG_INPUT_ERROR_INFO = 6211: pg_input_error_info(TEXT, TEXT) -> RECORD, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::InputErrorInfo);
            LO_CREATE = 715: lo_create(OID) -> OID, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::LoCreate);
            LO_UNLINK = 964: lo_unlink(OID) -> INT4, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::LoUnlink);
            HAS_LARGEOBJECT_PRIVILEGE_NAME_OID_TEXT = 6348: has_largeobject_privilege(NAME, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::LargeObjectPrivilege);
            HAS_LARGEOBJECT_PRIVILEGE_OID_TEXT = 6349: has_largeobject_privilege(OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::LargeObjectPrivilege);
            HAS_LARGEOBJECT_PRIVILEGE_OID_OID_TEXT = 6350: has_largeobject_privilege(OID, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::LargeObjectPrivilege);
            HAS_LANGUAGE_PRIVILEGE_NAME_TEXT_TEXT = 2262: has_language_privilege(NAME, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::LanguagePrivilege);
            HAS_LANGUAGE_PRIVILEGE_NAME_OID_TEXT = 2263: has_language_privilege(NAME, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::LanguagePrivilege);
            HAS_LANGUAGE_PRIVILEGE_OID_TEXT_TEXT = 2264: has_language_privilege(OID, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::LanguagePrivilege);
            HAS_LANGUAGE_PRIVILEGE_OID_OID_TEXT = 2265: has_language_privilege(OID, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::LanguagePrivilege);
            HAS_LANGUAGE_PRIVILEGE_TEXT_TEXT = 2266: has_language_privilege(TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::LanguagePrivilege);
            HAS_LANGUAGE_PRIVILEGE_OID_TEXT = 2267: has_language_privilege(OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::LanguagePrivilege);
            HAS_SEQUENCE_PRIVILEGE_NAME_TEXT_TEXT = 2181: has_sequence_privilege(NAME, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SequencePrivilege);
            HAS_SEQUENCE_PRIVILEGE_NAME_OID_TEXT = 2182: has_sequence_privilege(NAME, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SequencePrivilege);
            HAS_SEQUENCE_PRIVILEGE_OID_TEXT_TEXT = 2183: has_sequence_privilege(OID, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SequencePrivilege);
            HAS_SEQUENCE_PRIVILEGE_OID_OID_TEXT = 2184: has_sequence_privilege(OID, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SequencePrivilege);
            HAS_SEQUENCE_PRIVILEGE_TEXT_TEXT = 2185: has_sequence_privilege(TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SequencePrivilege);
            HAS_SEQUENCE_PRIVILEGE_OID_TEXT = 2186: has_sequence_privilege(OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SequencePrivilege);
            PG_GET_SEQUENCE_DATA = 6427: pg_get_sequence_data(REGCLASS) -> RECORD, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::SequenceData);
            PG_CURRENT_WAL_LSN = 2849: pg_current_wal_lsn() -> PG_LSN, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::CurrentWalLsn);
            PG_SEQUENCE_PARAMETERS = 3078: pg_sequence_parameters(OID) -> RECORD, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SequenceParameters);
            PG_SEQUENCE_LAST_VALUE = 4032: pg_sequence_last_value(REGCLASS) -> INT8, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::SequenceLastValue);
            HAS_DATABASE_PRIVILEGE_NAME_TEXT_TEXT = 2250: has_database_privilege(NAME, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::DatabasePrivilege);
            HAS_DATABASE_PRIVILEGE_NAME_OID_TEXT = 2251: has_database_privilege(NAME, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::DatabasePrivilege);
            HAS_DATABASE_PRIVILEGE_OID_TEXT_TEXT = 2252: has_database_privilege(OID, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::DatabasePrivilege);
            HAS_DATABASE_PRIVILEGE_OID_OID_TEXT = 2253: has_database_privilege(OID, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::DatabasePrivilege);
            HAS_DATABASE_PRIVILEGE_TEXT_TEXT = 2254: has_database_privilege(TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::DatabasePrivilege);
            HAS_DATABASE_PRIVILEGE_OID_TEXT = 2255: has_database_privilege(OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::DatabasePrivilege);
            HAS_SCHEMA_PRIVILEGE_NAME_TEXT_TEXT = 2268: has_schema_privilege(NAME, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SchemaPrivilege);
            HAS_SCHEMA_PRIVILEGE_NAME_OID_TEXT = 2269: has_schema_privilege(NAME, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SchemaPrivilege);
            HAS_SCHEMA_PRIVILEGE_OID_TEXT_TEXT = 2270: has_schema_privilege(OID, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SchemaPrivilege);
            HAS_SCHEMA_PRIVILEGE_OID_OID_TEXT = 2271: has_schema_privilege(OID, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SchemaPrivilege);
            HAS_SCHEMA_PRIVILEGE_TEXT_TEXT = 2272: has_schema_privilege(TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SchemaPrivilege);
            HAS_SCHEMA_PRIVILEGE_OID_TEXT = 2273: has_schema_privilege(OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SchemaPrivilege);
            HAS_FUNCTION_PRIVILEGE_NAME_TEXT_TEXT = 2256: has_function_privilege(NAME, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::FunctionPrivilege);
            HAS_FUNCTION_PRIVILEGE_NAME_OID_TEXT = 2257: has_function_privilege(NAME, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::FunctionPrivilege);
            HAS_FUNCTION_PRIVILEGE_OID_TEXT_TEXT = 2258: has_function_privilege(OID, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::FunctionPrivilege);
            HAS_FUNCTION_PRIVILEGE_OID_OID_TEXT = 2259: has_function_privilege(OID, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::FunctionPrivilege);
            HAS_FUNCTION_PRIVILEGE_TEXT_TEXT = 2260: has_function_privilege(TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::FunctionPrivilege);
            HAS_FUNCTION_PRIVILEGE_OID_TEXT = 2261: has_function_privilege(OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::FunctionPrivilege);
            HAS_TYPE_PRIVILEGE_NAME_TEXT_TEXT = 3138: has_type_privilege(NAME, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TypePrivilege);
            HAS_TYPE_PRIVILEGE_NAME_OID_TEXT = 3139: has_type_privilege(NAME, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TypePrivilege);
            HAS_TYPE_PRIVILEGE_OID_TEXT_TEXT = 3140: has_type_privilege(OID, TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TypePrivilege);
            HAS_TYPE_PRIVILEGE_OID_OID_TEXT = 3141: has_type_privilege(OID, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TypePrivilege);
            HAS_TYPE_PRIVILEGE_TEXT_TEXT = 3142: has_type_privilege(TEXT, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TypePrivilege);
            HAS_TYPE_PRIVILEGE_OID_TEXT = 3143: has_type_privilege(OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TypePrivilege);
            PG_HAS_ROLE_NAME_NAME_TEXT = 2705: pg_has_role(NAME, NAME, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::HasRole);
            PG_HAS_ROLE_NAME_OID_TEXT = 2706: pg_has_role(NAME, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::HasRole);
            PG_HAS_ROLE_OID_NAME_TEXT = 2707: pg_has_role(OID, NAME, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::HasRole);
            PG_HAS_ROLE_OID_OID_TEXT = 2708: pg_has_role(OID, OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::HasRole);
            PG_HAS_ROLE_NAME_TEXT = 2709: pg_has_role(NAME, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::HasRole);
            PG_HAS_ROLE_OID_TEXT = 2710: pg_has_role(OID, TEXT) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::HasRole);
            ARRAY_REMOVE = 3167: array_remove(ANYCOMPATIBLEARRAY, ANYCOMPATIBLE) -> ANYCOMPATIBLEARRAY, null CalledOnNullInput, Immutable, Always, scalar(array), implementation Implementation::ArrayRemove;
            CONCAT_WS = 3059: concat_ws(TEXT, ANY) -> TEXT, variadic ANY, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ConcatWs);
            FORMAT_TEXT_ANY = 3539: format(TEXT, ANY) -> TEXT, variadic ANY, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Format);
            FORMAT_TEXT = 3540: format(TEXT) -> TEXT, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Format);
            QUOTE_NULLABLE_TEXT = 1289: quote_nullable(TEXT) -> TEXT, null CalledOnNullInput, Immutable, Never, scalar(session), implementation Implementation::Session(SessionFunction::QuoteNullable);
            QUOTE_NULLABLE_ANYELEMENT = 1290: quote_nullable(ANYELEMENT) -> TEXT, null CalledOnNullInput, Stable, Never, scalar(session), implementation Implementation::Session(SessionFunction::QuoteNullableAny);
            QUOTE_LITERAL_ANYELEMENT = 1285: quote_literal(ANYELEMENT) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::QuoteLiteralAny);
            QUOTE_LITERAL_TEXT = 1283: quote_literal(TEXT) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::QuoteLiteral);
            PG_SHOW_ALL_SETTINGS = 2084: pg_show_all_settings() -> RECORD, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ShowAllSettings);
            PG_TIMEZONE_NAMES = 2856: pg_timezone_names() -> RECORD, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TimeZoneNames);
            PG_OPTIONS_TO_TABLE = 2289: pg_options_to_table(TEXT_ARRAY) -> RECORD, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::OptionsToTable);
            PG_GET_FUNCTIONDEF = 2098: pg_get_functiondef(OID) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::FunctionDefinition);
            PG_PARTITION_ANCESTORS = 3425: pg_partition_ancestors(REGCLASS) -> REGCLASS, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::PartitionAncestors);
            PG_GET_PARTKEYDEF = 3352: pg_get_partkeydef(OID) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::PartitionKey);
            PG_GET_PARTITION_CONSTRAINTDEF = 3408: pg_get_partition_constraintdef(OID) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::PartitionConstraint);
            PG_RELATION_IS_UPDATABLE = 3842: pg_relation_is_updatable(REGCLASS, BOOL) -> INT4, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::RelationIsUpdatable);
            PG_COLUMN_IS_UPDATABLE = 3843: pg_column_is_updatable(REGCLASS, INT2, BOOL) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ColumnIsUpdatable);
            SATISFIES_HASH_PARTITION = 5028: satisfies_hash_partition(OID, INT4, INT4, ANY) -> BOOL, variadic ANY, null CalledOnNullInput, Immutable, Never, scalar(session), implementation Implementation::Session(SessionFunction::HashPartition { variadic: false });
            PG_PARTITION_ROOT = 3424: pg_partition_root(REGCLASS) -> REGCLASS, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::PartitionRoot);
            PG_RELATION_IS_PUBLISHABLE = 6121: pg_relation_is_publishable(REGCLASS) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Publishable);
            ARRAY_TO_STRING_NULL = 384: array_to_string(ANYARRAY, TEXT, TEXT) -> TEXT, null CalledOnNullInput, Stable, Always, scalar(array), implementation Implementation::ArrayToString;
            ARRAY_REPLACE = 3168: array_replace(ANYCOMPATIBLEARRAY, ANYCOMPATIBLE, ANYCOMPATIBLE) -> ANYCOMPATIBLEARRAY, null CalledOnNullInput, Immutable, Always, scalar(array), implementation Implementation::ArrayReplace;
            ARRAY_TO_STRING = 395: array_to_string(ANYARRAY, TEXT) -> TEXT, null Strict, Stable, Propagate, scalar(array), implementation Implementation::ArrayToString;
            ARRAY_DIMS = 747: array_dims(ANYARRAY) -> TEXT, null Strict, Immutable, Always, scalar(array_shape);
            ARRAY_NDIMS = 748: array_ndims(ANYARRAY) -> INT4, null Strict, Immutable, Always, scalar(array_shape);
            ARRAY_LOWER = 2091: array_lower(ANYARRAY, INT4) -> INT4, null Strict, Immutable, Always, scalar(array_shape);
            ARRAY_SHUFFLE = 6215: array_shuffle(ANYARRAY) -> ANYARRAY, null Strict, Volatile, Propagate, scalar(array_reorder);
            ARRAY_SAMPLE = 6216: array_sample(ANYARRAY, INT4) -> ANYARRAY, null Strict, Volatile, Propagate, scalar(array_reorder);
            ARRAY_SORT = 6388: array_sort(ANYARRAY) -> ANYARRAY, null Strict, Immutable, Propagate, scalar(array_sort);
            ARRAY_SORT_ORDER = 6389: array_sort(ANYARRAY, BOOL) -> ANYARRAY, null Strict, Immutable, Propagate, scalar(array_sort);
            ARRAY_SORT_ORDER_NULLS = 6390: array_sort(ANYARRAY, BOOL, BOOL) -> ANYARRAY, null Strict, Immutable, Propagate, scalar(array_sort);
            ARRAY_REVERSE = 6381: array_reverse(ANYARRAY) -> ANYARRAY, null Strict, Immutable, Propagate, scalar(array_reorder);
            TRIM_ARRAY = 6172: trim_array(ANYARRAY, INT4) -> ANYARRAY, null Strict, Immutable, Propagate, scalar(array_reorder);
            ARRAY_FILL = 1193: array_fill(ANYELEMENT, INT4_ARRAY) -> ANYARRAY, null CalledOnNullInput, Immutable, Always, scalar(array_fill);
            ARRAY_FILL_LOWER = 1286: array_fill(ANYELEMENT, INT4_ARRAY, INT4_ARRAY) -> ANYARRAY, null CalledOnNullInput, Immutable, Always, scalar(array_fill);
            ARRAY_LENGTH = 2176: array_length(ANYARRAY, INT4) -> INT4, null Strict, Immutable, Always, scalar(array), implementation Implementation::ArrayLength;
            PG_FUNCTION_IS_VISIBLE = 2081: pg_function_is_visible(OID) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::FunctionVisible);
            PG_GET_FUNCTION_ARGUMENTS = 2162: pg_get_function_arguments(OID) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::FunctionArguments);
            PG_GET_FUNCTION_IDENTITY_ARGUMENTS = 2232: pg_get_function_identity_arguments(OID) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::FunctionIdentityArguments);
            PG_GET_FUNCTION_RESULT = 2165: pg_get_function_result(OID) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::FunctionResult);
            PG_GET_RULEDEF_OID = 1573: pg_get_ruledef(OID) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::RuleDefinition);
            PG_GET_RULEDEF_OID_BOOL = 2504: pg_get_ruledef(OID, BOOL) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::RuleDefinition);
            OBJ_DESCRIPTION_OID_NAME = 1215: obj_description(OID, NAME) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ObjectDescription);
            OBJ_DESCRIPTION_OID = 1348: obj_description(OID) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ObjectDescription);
            COL_DESCRIPTION = 1216: col_description(OID, INT4) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ColumnDescription);
            PG_READ_BINARY_FILE = 3828: pg_read_binary_file(TEXT) -> BYTEA, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::ReadBinaryFile);
            PG_RELATION_SIZE = 2325: pg_relation_size(REGCLASS) -> INT8, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::RelationSize);
            PG_FORK_SIZE = 2332: pg_relation_size(REGCLASS, TEXT) -> INT8, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::RelationSize);
            PG_TABLE_SIZE = 2997: pg_table_size(REGCLASS) -> INT8, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::TableSize);
            PG_RELATION_FILENODE = 2999: pg_relation_filenode(REGCLASS) -> OID, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::RelationFilenode);
            PG_FILENODE_RELATION = 3454: pg_filenode_relation(OID, OID) -> REGCLASS, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::FilenodeRelation);
            PG_SIZE_PRETTY_INT8 = 2288: pg_size_pretty(INT8) -> TEXT, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SizePretty);
            PG_ENCODING_TO_CHAR = 1597: pg_encoding_to_char(INT4) -> NAME, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::EncodingName);
            ARRAY_UPPER = 2092: array_upper(ANYARRAY, INT4) -> INT4, null Strict, Immutable, Always, scalar(array), implementation Implementation::ArrayUpper;
            PG_GET_STATISTICSOBJDEF = 3415: pg_get_statisticsobjdef(OID) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::StatisticsDefinition);
            PG_GET_STATISTICSOBJDEF_EXPRESSIONS = 6173: pg_get_statisticsobjdef_expressions(OID) -> TEXT_ARRAY, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::StatisticsExpressions);
            PG_GET_STATISTICSOBJDEF_COLUMNS = 6174: pg_get_statisticsobjdef_columns(OID) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::StatisticsColumns);
            VERSION = 89: version() -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Version);
            CURRENT_CATALOG = 16380: current_catalog() -> NAME, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Database);
            CURRENT_ROLE = 16379: current_role() -> NAME, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::User);
            USER = 16378: user() -> NAME, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::User);
            CURRENT_DATE = 16377: current_date() -> DATE, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CurrentDate);
            CURRENT_TIME = 16376: current_time() -> TIME_WITH_TIME_ZONE, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CurrentTime(true));
            LOCAL_TIME = 16375: localtime() -> TIME, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CurrentTime(false));
            CURRENT_TIME_PRECISION = 16374: current_time(INT4) -> TIME_WITH_TIME_ZONE, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CurrentTime(true));
            LOCAL_TIME_PRECISION = 16373: localtime(INT4) -> TIME, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CurrentTime(false));
            SYSTEM_USER = 6311: system_user() -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SystemUser);
            XMLCONCAT2 = 2900: xmlconcat2(XML, XML) -> XML, null CalledOnNullInput, Immutable, Always, scalar(xmlconcat2);
            XML_IS_DOCUMENT = 16370: xml_is_document(XML) -> BOOL, null Strict, Immutable, Propagate, scalar(xml_is_document);
            PG_COLLATION_FOR = 3162: pg_collation_for(ANY) -> TEXT, null CalledOnNullInput, Stable, Always, scalar(pg_collation_for);
            CURRENT_USER = 745: current_user() -> NAME, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::User);
            SESSION_USER = 746: session_user() -> NAME, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::SessionUser);
            CURRENT_DATABASE = 861: current_database() -> NAME, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::Database);
            PG_BASETYPE = 6315: pg_basetype(REGTYPE) -> REGTYPE, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::BaseType);
            FORMAT_TYPE = 1081: format_type(OID, INT4) -> TEXT, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::FormatType);
            PG_GET_USERBYID = 1642: pg_get_userbyid(OID) -> NAME, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::UserById);
            PG_TABLE_IS_VISIBLE = 2079: pg_table_is_visible(OID) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TableVisible);
            PG_TYPE_IS_VISIBLE = 2080: pg_type_is_visible(OID) -> BOOL, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TypeVisible);
            PG_GET_INDEXDEF_OID = 1643: pg_get_indexdef(OID) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::IndexDef);
            PG_GET_INDEXDEF_OID_INT4_BOOL = 2507: pg_get_indexdef(OID, INT4, BOOL) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::IndexDef);
            PG_GET_TRIGGERDEF_OID = 1662: pg_get_triggerdef(OID) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TriggerDef);
            PG_GET_TRIGGERDEF_OID_BOOL = 2730: pg_get_triggerdef(OID, BOOL) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::TriggerDef);
            PG_DESCRIBE_OBJECT = 3537: pg_describe_object(OID, OID, INT4) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::DescribeObject);
            PG_GET_CONSTRAINTDEF_OID = 1387: pg_get_constraintdef(OID) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ConstraintDef);
            PG_GET_CONSTRAINTDEF_OID_BOOL = 2508: pg_get_constraintdef(OID, BOOL) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ConstraintDef);
            PG_GET_EXPR_PG_NODE_TREE_OID = 1716: pg_get_expr(PG_NODE_TREE, OID) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ExpressionDef);
            PG_GET_EXPR_PG_NODE_TREE_OID_BOOL = 2509: pg_get_expr(PG_NODE_TREE, OID, BOOL) -> TEXT, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::ExpressionDef);
            PG_CURRENT_XACT_ID_IF_ASSIGNED = 5060: pg_current_xact_id_if_assigned() -> XID8, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::AssignedXactId(TransactionIdFormat::Xid8));
            TXID_CURRENT_IF_ASSIGNED = 3348: txid_current_if_assigned() -> INT8, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::AssignedXactId(TransactionIdFormat::Bigint));
            PG_XACT_STATUS = 5066: pg_xact_status(XID8) -> TEXT, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::XactStatus(TransactionIdFormat::Xid8));
            TXID_STATUS = 3360: txid_status(INT8) -> TEXT, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::XactStatus(TransactionIdFormat::Bigint));
            PG_CURRENT_XACT_ID = 5059: pg_current_xact_id() -> XID8, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::CurrentXactId(TransactionIdFormat::Xid8));
            XID = 5071: xid(XID8) -> XID, null Strict, Immutable, Propagate, scalar(convert);
            TIMESTAMP_DATE_TIME = 2025: timestamp(DATE, TIME) -> TIMESTAMP, null Strict, Immutable, Propagate, scalar(combine_datetime);
            TIMESTAMPTZ_DATE_TIME = 1176: timestamptz(DATE, TIME) -> TIMESTAMPTZ, null Strict, Stable, Propagate, scalar(combine_datetime);
            TIMESTAMPTZ_DATE_TIMETZ = 1359: timestamptz(DATE, TIME_WITH_TIME_ZONE) -> TIMESTAMPTZ, null Strict, Immutable, Propagate, scalar(combine_datetime);
            TIMESTAMP_DATE = 2024: timestamp(DATE) -> TIMESTAMP, null Strict, Immutable, Propagate, scalar(convert);
            TIMESTAMPTZ_DATE = 1174: timestamptz(DATE) -> TIMESTAMPTZ, null Strict, Stable, Propagate, scalar(convert);
            DATE_TIMESTAMP = 2029: date(TIMESTAMP) -> DATE, null Strict, Immutable, Propagate, scalar(convert);
            TIMESTAMPTZ_TIMESTAMP = 2028: timestamptz(TIMESTAMP) -> TIMESTAMPTZ, null Strict, Stable, Propagate, scalar(convert);
            DATE_TIMESTAMPTZ = 1178: date(TIMESTAMPTZ) -> DATE, null Strict, Stable, Propagate, scalar(convert);
            TIMESTAMP_TIMESTAMPTZ = 2027: timestamp(TIMESTAMPTZ) -> TIMESTAMP, null Strict, Stable, Propagate, scalar(convert);
            REGCLASS = 1079: regclass(TEXT) -> REGCLASS, null Strict, Stable, Propagate, scalar(convert);
            NEXTVAL = 1574: nextval(REGCLASS) -> INT8, null Strict, Volatile, Propagate, scalar(next_value), implementation Implementation::NextValue;
            CURRVAL = 1575: currval(REGCLASS) -> INT8, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::CurrentValue);
            SETVAL_REGCLASS_INT8 = 1576: setval(REGCLASS, INT8) -> INT8, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::SetValue);
            SETVAL_REGCLASS_INT8_BOOL = 1765: setval(REGCLASS, INT8, BOOL) -> INT8, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::SetValue);
            LASTVAL = 2559: lastval() -> INT8, null Strict, Volatile, Always, scalar(session), implementation Implementation::Session(SessionFunction::LastValue);
            PG_GET_SERIAL_SEQUENCE = 1665: pg_get_serial_sequence(TEXT, TEXT) -> TEXT, null Strict, Stable, Always, scalar(serial_sequence), implementation Implementation::SerialSequence;
            QUOTE_IDENT = 1282: quote_ident(TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(quote_ident);

            // Minimum and maximum aggregates and state functions
            ENUM_EQ = 3508: enum_eq(ANYENUM, ANYENUM) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 3516 Eq;
            ENUM_NE = 3509: enum_ne(ANYENUM, ANYENUM) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 3517 Ne;
            ENUM_LT = 3510: enum_lt(ANYENUM, ANYENUM) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 3518 Lt;
            ENUM_GT = 3511: enum_gt(ANYENUM, ANYENUM) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 3519 Gt;
            ENUM_LE = 3512: enum_le(ANYENUM, ANYENUM) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 3520 Le;
            ENUM_GE = 3513: enum_ge(ANYENUM, ANYENUM) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 3521 Ge;
            ENUM_RANGE_BOUNDS = 3530: enum_range(ANYENUM, ANYENUM) -> ANYARRAY, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::EnumRange(Oid::ANYENUM));
            ENUM_RANGE_ALL = 3531: enum_range(ANYENUM) -> ANYARRAY, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::EnumRange(Oid::ANYENUM));
            ENUM_FIRST = 3528: enum_first(ANYENUM) -> ANYENUM, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::EnumEndpoint { ty: Oid::ANYENUM, last: false });
            ENUM_LAST = 3529: enum_last(ANYENUM) -> ANYENUM, null CalledOnNullInput, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::EnumEndpoint { ty: Oid::ANYENUM, last: true });
            MIN_ANYENUM = 3527: min(ANYENUM) -> ANYENUM, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            ENUM_SMALLER = 3524: enum_smaller(ANYENUM, ANYENUM) -> ANYENUM, null Strict, Immutable, Propagate, support;
            MIN_INT2 = 2133: min(INT2) -> INT2, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            INT2SMALLER = 771: int2smaller(INT2, INT2) -> INT2, null Strict, Immutable, Propagate, support;
            MIN_ANYARRAY = 2051: min(ANYARRAY) -> ANYARRAY, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            MIN_INT4 = 2132: min(INT4) -> INT4, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BIT_AND_INT2 = 2236: bit_and(INT2) -> INT2, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BIT_OR_INT2 = 2237: bit_or(INT2) -> INT2, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BIT_XOR_INT2 = 6164: bit_xor(INT2) -> INT2, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BIT_AND_INT4 = 2238: bit_and(INT4) -> INT4, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BIT_OR_INT4 = 2239: bit_or(INT4) -> INT4, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BIT_XOR_INT4 = 6165: bit_xor(INT4) -> INT4, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BIT_AND_INT8 = 2240: bit_and(INT8) -> INT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BIT_OR_INT8 = 2241: bit_or(INT8) -> INT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BIT_XOR_INT8 = 6166: bit_xor(INT8) -> INT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BIT_AND_BIT = 2242: bit_and(BIT) -> BIT, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BIT_OR_BIT = 2243: bit_or(BIT) -> BIT, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BIT_XOR_BIT = 6167: bit_xor(BIT) -> BIT, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            MAX_RECORD = 6373: max(RECORD) -> RECORD, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            MIN_RECORD = 6374: min(RECORD) -> RECORD, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            RECORD_LARGER = 6375: record_larger(RECORD, RECORD) -> RECORD, null Strict, Immutable, Propagate, support;
            RECORD_SMALLER = 6376: record_smaller(RECORD, RECORD) -> RECORD, null Strict, Immutable, Propagate, support;
            ARRAY_SMALLER = 516: array_smaller(ANYARRAY, ANYARRAY) -> ANYARRAY, null Strict, Immutable, Propagate, support;
            INT4SMALLER = 769: int4smaller(INT4, INT4) -> INT4, null Strict, Immutable, Propagate, support;
            MIN_INT8 = 2131: min(INT8) -> INT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            INT8SMALLER = 1237: int8smaller(INT8, INT8) -> INT8, null Strict, Immutable, Propagate, support;
            MIN_FLOAT4 = 2135: min(FLOAT4) -> FLOAT4, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            FLOAT4SMALLER = 211: float4smaller(FLOAT4, FLOAT4) -> FLOAT4, null Strict, Immutable, Propagate, support;
            MIN_FLOAT8 = 2136: min(FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            FLOAT8SMALLER = 224: float8smaller(FLOAT8, FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, support;
            MIN_NUMERIC = 2146: min(NUMERIC) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            NUMERIC_SMALLER = 1766: numeric_smaller(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, support;
            MIN_TEXT = 2145: min(TEXT) -> TEXT, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            TEXT_SMALLER = 459: text_smaller(TEXT, TEXT) -> TEXT, null Strict, Immutable, Propagate, support;
            MIN_BPCHAR = 2245: min(BPCHAR) -> BPCHAR, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BPCHAR_SMALLER = 1064: bpchar_smaller(BPCHAR, BPCHAR) -> BPCHAR, null Strict, Immutable, Propagate, support;
            MIN_OID = 2134: min(OID) -> OID, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            OIDSMALLER = 1966: oidsmaller(OID, OID) -> OID, null Strict, Immutable, Propagate, support;
            MIN_DATE = 2138: min(DATE) -> DATE, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            DATE_SMALLER = 1139: date_smaller(DATE, DATE) -> DATE, null Strict, Immutable, Propagate, support;
            MIN_TIMESTAMP = 2142: min(TIMESTAMP) -> TIMESTAMP, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            TIMESTAMP_SMALLER = 2035: timestamp_smaller(TIMESTAMP, TIMESTAMP) -> TIMESTAMP, null Strict, Immutable, Propagate, support;
            MIN_TIMESTAMPTZ = 2143: min(TIMESTAMPTZ) -> TIMESTAMPTZ, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            TIMESTAMPTZ_SMALLER = 1195: timestamptz_smaller(TIMESTAMPTZ, TIMESTAMPTZ) -> TIMESTAMPTZ, null Strict, Immutable, Propagate, support;
            MIN_MONEY = 2141: min(MONEY) -> MONEY, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            CASHSMALLER = 899: cashsmaller(MONEY, MONEY) -> MONEY, null Strict, Immutable, Propagate, scalar(cash);
            MIN_PG_LSN = 4190: min(PG_LSN) -> PG_LSN, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            PG_LSN_SMALLER = 4188: pg_lsn_smaller(PG_LSN, PG_LSN) -> PG_LSN, null Strict, Immutable, Propagate, support;
            MIN_XID8 = 5100: min(XID8) -> XID8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            MIN_OID8 = 6458: min(OID8) -> OID8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            XID8_SMALLER = 5098: xid8_smaller(XID8, XID8) -> XID8, null Strict, Immutable, Propagate, support;
            OID8_SMALLER = 6456: oid8smaller(OID8, OID8) -> OID8, null Strict, Immutable, Propagate, support;
            MIN_BYTEA = 6396: min(BYTEA) -> BYTEA, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BYTEA_SMALLER = 6394: bytea_smaller(BYTEA, BYTEA) -> BYTEA, null Strict, Immutable, Propagate, support;
            MAX_ANYENUM = 3526: max(ANYENUM) -> ANYENUM, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            ENUM_LARGER = 3525: enum_larger(ANYENUM, ANYENUM) -> ANYENUM, null Strict, Immutable, Propagate, support;
            MAX_INT2 = 2117: max(INT2) -> INT2, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            INT2LARGER = 770: int2larger(INT2, INT2) -> INT2, null Strict, Immutable, Propagate, support;
            MAX_ANYARRAY = 2050: max(ANYARRAY) -> ANYARRAY, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            MAX_INT4 = 2116: max(INT4) -> INT4, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            ARRAY_LARGER = 515: array_larger(ANYARRAY, ANYARRAY) -> ANYARRAY, null Strict, Immutable, Propagate, support;
            INT4LARGER = 768: int4larger(INT4, INT4) -> INT4, null Strict, Immutable, Propagate, support;
            MAX_INT8 = 2115: max(INT8) -> INT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            INT8LARGER = 1236: int8larger(INT8, INT8) -> INT8, null Strict, Immutable, Propagate, support;
            MAX_FLOAT4 = 2119: max(FLOAT4) -> FLOAT4, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            FLOAT4LARGER = 209: float4larger(FLOAT4, FLOAT4) -> FLOAT4, null Strict, Immutable, Propagate, support;
            MAX_FLOAT8 = 2120: max(FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            FLOAT8LARGER = 223: float8larger(FLOAT8, FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, support;
            MAX_NUMERIC = 2130: max(NUMERIC) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            NUMERIC_LARGER = 1767: numeric_larger(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, support;
            MAX_TEXT = 2129: max(TEXT) -> TEXT, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            TEXT_LARGER = 458: text_larger(TEXT, TEXT) -> TEXT, null Strict, Immutable, Propagate, support;
            MAX_BPCHAR = 2244: max(BPCHAR) -> BPCHAR, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BPCHAR_LARGER = 1063: bpchar_larger(BPCHAR, BPCHAR) -> BPCHAR, null Strict, Immutable, Propagate, support;
            MAX_OID = 2118: max(OID) -> OID, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            OIDLARGER = 1965: oidlarger(OID, OID) -> OID, null Strict, Immutable, Propagate, support;
            MAX_DATE = 2122: max(DATE) -> DATE, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            DATE_LARGER = 1138: date_larger(DATE, DATE) -> DATE, null Strict, Immutable, Propagate, support;
            MAX_TIMESTAMP = 2126: max(TIMESTAMP) -> TIMESTAMP, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            TIMESTAMP_LARGER = 2036: timestamp_larger(TIMESTAMP, TIMESTAMP) -> TIMESTAMP, null Strict, Immutable, Propagate, support;
            MAX_TIMESTAMPTZ = 2127: max(TIMESTAMPTZ) -> TIMESTAMPTZ, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            TIMESTAMPTZ_LARGER = 1196: timestamptz_larger(TIMESTAMPTZ, TIMESTAMPTZ) -> TIMESTAMPTZ, null Strict, Immutable, Propagate, support;
            MAX_MONEY = 2125: max(MONEY) -> MONEY, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            CASHLARGER = 898: cashlarger(MONEY, MONEY) -> MONEY, null Strict, Immutable, Propagate, scalar(cash);
            MAX_PG_LSN = 4189: max(PG_LSN) -> PG_LSN, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            PG_LSN_LARGER = 4187: pg_lsn_larger(PG_LSN, PG_LSN) -> PG_LSN, null Strict, Immutable, Propagate, support;
            MAX_XID8 = 5099: max(XID8) -> XID8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            MAX_OID8 = 6457: max(OID8) -> OID8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            XID8_LARGER = 5097: xid8_larger(XID8, XID8) -> XID8, null Strict, Immutable, Propagate, support;
            OID8_LARGER = 6455: oid8larger(OID8, OID8) -> OID8, null Strict, Immutable, Propagate, support;
            MAX_BYTEA = 6395: max(BYTEA) -> BYTEA, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            BYTEA_LARGER = 6393: bytea_larger(BYTEA, BYTEA) -> BYTEA, null Strict, Immutable, Propagate, support;

            // Aggregate support procedures
            ARRAY_AGG_ARRAY_TRANSFN = 4051: array_agg_array_transfn(INTERNAL, ANYARRAY) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            ARRAY_AGG_TRANSFN = 2333: array_agg_transfn(INTERNAL, ANYNONARRAY) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            ARRAY_AGG_ARRAY_FINALFN = 4052: array_agg_array_finalfn(INTERNAL, ANYARRAY) -> ANYARRAY, null CalledOnNullInput, Immutable, Always, support;
            ARRAY_AGG_FINALFN = 2334: array_agg_finalfn(INTERNAL, ANYNONARRAY) -> ANYARRAY, null CalledOnNullInput, Immutable, Always, support;
            ARRAY_AGG_ARRAY_COMBINE = 6296: array_agg_array_combine(INTERNAL, INTERNAL) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            ARRAY_AGG_COMBINE = 6293: array_agg_combine(INTERNAL, INTERNAL) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            ARRAY_AGG_ARRAY_SERIALIZE = 6297: array_agg_array_serialize(INTERNAL) -> BYTEA, null Strict, Immutable, Always, support;
            ARRAY_AGG_SERIALIZE = 6294: array_agg_serialize(INTERNAL) -> BYTEA, null Strict, Immutable, Always, support;
            ARRAY_AGG_ARRAY_DESERIALIZE = 6298: array_agg_array_deserialize(BYTEA, INTERNAL) -> INTERNAL, null Strict, Immutable, Always, support;
            ARRAY_AGG_DESERIALIZE = 6295: array_agg_deserialize(BYTEA, INTERNAL) -> INTERNAL, null Strict, Immutable, Always, support;
            STRING_AGG_TRANSFN = 3535: string_agg_transfn(INTERNAL, TEXT, TEXT) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            BYTEA_STRING_AGG_TRANSFN = 3543: bytea_string_agg_transfn(INTERNAL, BYTEA, BYTEA) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            STRING_AGG_FINALFN = 3536: string_agg_finalfn(INTERNAL) -> TEXT, null CalledOnNullInput, Immutable, Always, support;
            BYTEA_STRING_AGG_FINALFN = 3544: bytea_string_agg_finalfn(INTERNAL) -> BYTEA, null CalledOnNullInput, Immutable, Always, support;
            STRING_AGG_COMBINE = 6299: string_agg_combine(INTERNAL, INTERNAL) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            STRING_AGG_SERIALIZE = 6300: string_agg_serialize(INTERNAL) -> BYTEA, null Strict, Immutable, Always, support;
            STRING_AGG_DESERIALIZE = 6301: string_agg_deserialize(BYTEA, INTERNAL) -> INTERNAL, null Strict, Immutable, Always, support;

            // Operators on arrays, bit strings, and regular expressions
            NAMEREGEXEQ = 79: nameregexeq(NAME, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(regex), implementation Implementation::Regex { insensitive: false, negate: false }, operator 639 "~";
            NAMEREGEXNE = 1252: nameregexne(NAME, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(regex), implementation Implementation::Regex { insensitive: false, negate: true }, operator 640 "!~";
            NAMELIKE = 858: namelike(NAME, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(text_like), operator 1207 "~~";
            NAMENLIKE = 859: namenlike(NAME, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(text_like), operator 1208 "!~~";
            NAMEICLIKE = 1635: nameiclike(NAME, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(text_like), operator 1625 "~~*";
            NAMEICNLIKE = 1636: nameicnlike(NAME, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(text_like), operator 1626 "!~~*";
            BPCHARLIKE = 1631: bpcharlike(BPCHAR, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(text_like), operator 1211 "~~";
            BPCHARNLIKE = 1632: bpcharnlike(BPCHAR, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(text_like), operator 1212 "!~~";
            BPCHARICLIKE = 1660: bpchariclike(BPCHAR, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(text_like), operator 1629 "~~*";
            BPCHARICNLIKE = 1661: bpcharicnlike(BPCHAR, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(text_like), operator 1630 "!~~*";
            BYTEALIKE = 2005: bytealike(BYTEA, BYTEA) -> BOOL, null Strict, Immutable, Propagate, scalar(text_like), operator 2016 "~~";
            BYTEANLIKE = 2006: byteanlike(BYTEA, BYTEA) -> BOOL, null Strict, Immutable, Propagate, scalar(text_like), operator 2017 "!~~";
            LIKE_ESCAPE_TEXT = 1637: like_escape(TEXT, TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(like_escape);
            LIKE_ESCAPE_BYTEA = 2009: like_escape(BYTEA, BYTEA) -> BYTEA, null Strict, Immutable, Propagate, scalar(like_escape);
            TEXTLIKE = 850: textlike(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(text_like), operator 1209 "~~";
            TEXTNLIKE = 851: textnlike(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(text_like), operator 1210 "!~~";
            TEXTICLIKE = 1633: texticlike(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(text_like), operator 1627 "~~*";
            TEXTICNLIKE = 1634: texticnlike(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(text_like), operator 1628 "!~~*";
            TEXTREGEXEQ = 1254: textregexeq(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(regex), implementation Implementation::Regex { insensitive: false, negate: false }, operator 641 "~";
            TEXTREGEXNE = 1256: textregexne(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(regex), implementation Implementation::Regex { insensitive: false, negate: true }, operator 642 "!~";
            BPCHARREGEXEQ = 1658: bpcharregexeq(BPCHAR, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(regex), implementation Implementation::Regex { insensitive: false, negate: false }, operator 1055 "~";
            BPCHARREGEXNE = 1659: bpcharregexne(BPCHAR, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(regex), implementation Implementation::Regex { insensitive: false, negate: true }, operator 1056 "!~";
            NAMEICREGEXEQ = 1240: nameicregexeq(NAME, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(regex), implementation Implementation::Regex { insensitive: true, negate: false }, operator 1226 "~*";
            NAMEICREGEXNE = 1241: nameicregexne(NAME, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(regex), implementation Implementation::Regex { insensitive: true, negate: true }, operator 1227 "!~*";
            TEXTICREGEXEQ = 1238: texticregexeq(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(regex), implementation Implementation::Regex { insensitive: true, negate: false }, operator 1228 "~*";
            TEXTICREGEXNE = 1239: texticregexne(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(regex), implementation Implementation::Regex { insensitive: true, negate: true }, operator 1229 "!~*";
            BPCHARICREGEXEQ = 1656: bpcharicregexeq(BPCHAR, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(regex), implementation Implementation::Regex { insensitive: true, negate: false }, operator 1234 "~*";
            BPCHARICREGEXNE = 1657: bpcharicregexne(BPCHAR, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(regex), implementation Implementation::Regex { insensitive: true, negate: true }, operator 1235 "!~*";
            INT2AND = 1892: int2and(INT2, INT2) -> INT2, null Strict, Immutable, Propagate, scalar(bit_and), operator 1874 "&";
            INT2OR = 1893: int2or(INT2, INT2) -> INT2, null Strict, Immutable, Propagate, scalar(bit_or), operator 1875 "|";
            INT2XOR = 1894: int2xor(INT2, INT2) -> INT2, null Strict, Immutable, Propagate, scalar(bit_xor), operator 1876 "#";
            INT2NOT = 1895: int2not(INT2) -> INT2, null Strict, Immutable, Propagate, scalar(bit_not), operator 1877 "~";
            INT2SHR = 1897: int2shr(INT2, INT4) -> INT2, null Strict, Immutable, Propagate, scalar(bit_shift_right), operator 1879 ">>";
            INT4AND = 1898: int4and(INT4, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(bit_and), operator 1880 "&";
            INT4OR = 1899: int4or(INT4, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(bit_or), operator 1881 "|";
            INT4XOR = 1900: int4xor(INT4, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(bit_xor), operator 1882 "#";
            INT4NOT = 1901: int4not(INT4) -> INT4, null Strict, Immutable, Propagate, scalar(bit_not), operator 1883 "~";
            INT4SHR = 1903: int4shr(INT4, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(bit_shift_right), operator 1885 ">>";
            INT8AND = 1904: int8and(INT8, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(bit_and), operator 1886 "&";
            INT8OR = 1905: int8or(INT8, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(bit_or), operator 1887 "|";
            INT8XOR = 1906: int8xor(INT8, INT8) -> INT8, null Strict, Immutable, Propagate, scalar(bit_xor), operator 1888 "#";
            INT8NOT = 1907: int8not(INT8) -> INT8, null Strict, Immutable, Propagate, scalar(bit_not), operator 1889 "~";
            INT8SHR = 1909: int8shr(INT8, INT4) -> INT8, null Strict, Immutable, Propagate, scalar(bit_shift_right), operator 1891 ">>";
            ARRAYOVERLAP = 2747: arrayoverlap(ANYARRAY, ANYARRAY) -> BOOL, null Strict, Immutable, Propagate, scalar(array), implementation Implementation::ArrayPredicate(ArrayPredicate::Overlap), operator 2750 "&&";
            ARRAYCONTAINS = 2748: arraycontains(ANYARRAY, ANYARRAY) -> BOOL, null Strict, Immutable, Propagate, scalar(array), implementation Implementation::ArrayPredicate(ArrayPredicate::Contains), operator 2751 "@>";
            ARRAYCONTAINED = 2749: arraycontained(ANYARRAY, ANYARRAY) -> BOOL, null Strict, Immutable, Propagate, scalar(array), implementation Implementation::ArrayPredicate(ArrayPredicate::ContainedBy), operator 2752 "<@";
            ARRAY_CAT = 383: array_cat(ANYCOMPATIBLEARRAY, ANYCOMPATIBLEARRAY) -> ANYCOMPATIBLEARRAY, null CalledOnNullInput, Immutable, Always, scalar(array), implementation Implementation::ArrayConcat, operator 375 "||";
            TEXTANYCAT = 2003: textanycat(TEXT, ANYNONARRAY) -> TEXT, null Strict, Stable, Propagate, scalar(concat_values), implementation Implementation::ConcatWithCast, operator 2779 "||";
            ANYTEXTCAT = 2004: anytextcat(ANYNONARRAY, TEXT) -> TEXT, null Strict, Stable, Propagate, scalar(concat_values), implementation Implementation::ConcatWithCast, operator 2780 "||";

            // Comparison operators
            DATE_LT_TIMESTAMP = 2338: date_lt_timestamp(DATE, TIMESTAMP) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 2345 Lt;
            DATE_LE_TIMESTAMP = 2339: date_le_timestamp(DATE, TIMESTAMP) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 2346 Le;
            DATE_EQ_TIMESTAMP = 2340: date_eq_timestamp(DATE, TIMESTAMP) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 2347 Eq;
            DATE_GT_TIMESTAMP = 2341: date_gt_timestamp(DATE, TIMESTAMP) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 2349 Gt;
            DATE_GE_TIMESTAMP = 2342: date_ge_timestamp(DATE, TIMESTAMP) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 2348 Ge;
            DATE_NE_TIMESTAMP = 2343: date_ne_timestamp(DATE, TIMESTAMP) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 2350 Ne;
            DATE_LT_TIMESTAMPTZ = 2351: date_lt_timestamptz(DATE, TIMESTAMPTZ) -> BOOL, null Strict, Stable, Propagate, scalar(lt), operator 2358 Lt;
            DATE_LE_TIMESTAMPTZ = 2352: date_le_timestamptz(DATE, TIMESTAMPTZ) -> BOOL, null Strict, Stable, Propagate, scalar(le), operator 2359 Le;
            DATE_EQ_TIMESTAMPTZ = 2353: date_eq_timestamptz(DATE, TIMESTAMPTZ) -> BOOL, null Strict, Stable, Propagate, scalar(eq), operator 2360 Eq;
            DATE_GT_TIMESTAMPTZ = 2354: date_gt_timestamptz(DATE, TIMESTAMPTZ) -> BOOL, null Strict, Stable, Propagate, scalar(gt), operator 2362 Gt;
            DATE_GE_TIMESTAMPTZ = 2355: date_ge_timestamptz(DATE, TIMESTAMPTZ) -> BOOL, null Strict, Stable, Propagate, scalar(ge), operator 2361 Ge;
            DATE_NE_TIMESTAMPTZ = 2356: date_ne_timestamptz(DATE, TIMESTAMPTZ) -> BOOL, null Strict, Stable, Propagate, scalar(ne), operator 2363 Ne;
            TIMESTAMP_LT_DATE = 2364: timestamp_lt_date(TIMESTAMP, DATE) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 2371 Lt;
            TIMESTAMP_LE_DATE = 2365: timestamp_le_date(TIMESTAMP, DATE) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 2372 Le;
            TIMESTAMP_EQ_DATE = 2366: timestamp_eq_date(TIMESTAMP, DATE) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 2373 Eq;
            TIMESTAMP_GT_DATE = 2367: timestamp_gt_date(TIMESTAMP, DATE) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 2375 Gt;
            TIMESTAMP_GE_DATE = 2368: timestamp_ge_date(TIMESTAMP, DATE) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 2374 Ge;
            TIMESTAMP_NE_DATE = 2369: timestamp_ne_date(TIMESTAMP, DATE) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 2376 Ne;
            TIMESTAMPTZ_LT_DATE = 2377: timestamptz_lt_date(TIMESTAMPTZ, DATE) -> BOOL, null Strict, Stable, Propagate, scalar(lt), operator 2384 Lt;
            TIMESTAMPTZ_LE_DATE = 2378: timestamptz_le_date(TIMESTAMPTZ, DATE) -> BOOL, null Strict, Stable, Propagate, scalar(le), operator 2385 Le;
            TIMESTAMPTZ_EQ_DATE = 2379: timestamptz_eq_date(TIMESTAMPTZ, DATE) -> BOOL, null Strict, Stable, Propagate, scalar(eq), operator 2386 Eq;
            TIMESTAMPTZ_GT_DATE = 2380: timestamptz_gt_date(TIMESTAMPTZ, DATE) -> BOOL, null Strict, Stable, Propagate, scalar(gt), operator 2388 Gt;
            TIMESTAMPTZ_GE_DATE = 2381: timestamptz_ge_date(TIMESTAMPTZ, DATE) -> BOOL, null Strict, Stable, Propagate, scalar(ge), operator 2387 Ge;
            TIMESTAMPTZ_NE_DATE = 2382: timestamptz_ne_date(TIMESTAMPTZ, DATE) -> BOOL, null Strict, Stable, Propagate, scalar(ne), operator 2389 Ne;
            TIMESTAMP_LT_TIMESTAMPTZ = 2520: timestamp_lt_timestamptz(TIMESTAMP, TIMESTAMPTZ) -> BOOL, null Strict, Stable, Propagate, scalar(lt), operator 2534 Lt;
            TIMESTAMP_LE_TIMESTAMPTZ = 2521: timestamp_le_timestamptz(TIMESTAMP, TIMESTAMPTZ) -> BOOL, null Strict, Stable, Propagate, scalar(le), operator 2535 Le;
            TIMESTAMP_EQ_TIMESTAMPTZ = 2522: timestamp_eq_timestamptz(TIMESTAMP, TIMESTAMPTZ) -> BOOL, null Strict, Stable, Propagate, scalar(eq), operator 2536 Eq;
            TIMESTAMP_GT_TIMESTAMPTZ = 2523: timestamp_gt_timestamptz(TIMESTAMP, TIMESTAMPTZ) -> BOOL, null Strict, Stable, Propagate, scalar(gt), operator 2538 Gt;
            TIMESTAMP_GE_TIMESTAMPTZ = 2524: timestamp_ge_timestamptz(TIMESTAMP, TIMESTAMPTZ) -> BOOL, null Strict, Stable, Propagate, scalar(ge), operator 2537 Ge;
            TIMESTAMP_NE_TIMESTAMPTZ = 2525: timestamp_ne_timestamptz(TIMESTAMP, TIMESTAMPTZ) -> BOOL, null Strict, Stable, Propagate, scalar(ne), operator 2539 Ne;
            TIMESTAMPTZ_LT_TIMESTAMP = 2527: timestamptz_lt_timestamp(TIMESTAMPTZ, TIMESTAMP) -> BOOL, null Strict, Stable, Propagate, scalar(lt), operator 2540 Lt;
            TIMESTAMPTZ_LE_TIMESTAMP = 2528: timestamptz_le_timestamp(TIMESTAMPTZ, TIMESTAMP) -> BOOL, null Strict, Stable, Propagate, scalar(le), operator 2541 Le;
            TIMESTAMPTZ_EQ_TIMESTAMP = 2529: timestamptz_eq_timestamp(TIMESTAMPTZ, TIMESTAMP) -> BOOL, null Strict, Stable, Propagate, scalar(eq), operator 2542 Eq;
            TIMESTAMPTZ_GT_TIMESTAMP = 2530: timestamptz_gt_timestamp(TIMESTAMPTZ, TIMESTAMP) -> BOOL, null Strict, Stable, Propagate, scalar(gt), operator 2544 Gt;
            TIMESTAMPTZ_GE_TIMESTAMP = 2531: timestamptz_ge_timestamp(TIMESTAMPTZ, TIMESTAMP) -> BOOL, null Strict, Stable, Propagate, scalar(ge), operator 2543 Ge;
            TIMESTAMPTZ_NE_TIMESTAMP = 2532: timestamptz_ne_timestamp(TIMESTAMPTZ, TIMESTAMP) -> BOOL, null Strict, Stable, Propagate, scalar(ne), operator 2545 Ne;
            DATE_EQ = 1086: date_eq(DATE, DATE) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1093 Eq;
            DATE_NE = 1091: date_ne(DATE, DATE) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1094 Ne;
            DATE_LT = 1087: date_lt(DATE, DATE) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1095 Lt;
            DATE_LE = 1088: date_le(DATE, DATE) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1096 Le;
            DATE_GT = 1089: date_gt(DATE, DATE) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1097 Gt;
            DATE_GE = 1090: date_ge(DATE, DATE) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1098 Ge;
            TIMESTAMPTZ_EQ = 1152: timestamptz_eq(TIMESTAMPTZ, TIMESTAMPTZ) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1320 Eq;
            TIMESTAMPTZ_NE = 1153: timestamptz_ne(TIMESTAMPTZ, TIMESTAMPTZ) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1321 Ne;
            TIMESTAMPTZ_LT = 1154: timestamptz_lt(TIMESTAMPTZ, TIMESTAMPTZ) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1322 Lt;
            TIMESTAMPTZ_LE = 1155: timestamptz_le(TIMESTAMPTZ, TIMESTAMPTZ) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1323 Le;
            TIMESTAMPTZ_GT = 1157: timestamptz_gt(TIMESTAMPTZ, TIMESTAMPTZ) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1324 Gt;
            TIMESTAMPTZ_GE = 1156: timestamptz_ge(TIMESTAMPTZ, TIMESTAMPTZ) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1325 Ge;
            TIMESTAMP_EQ = 2052: timestamp_eq(TIMESTAMP, TIMESTAMP) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 2060 Eq;
            TIMESTAMP_NE = 2053: timestamp_ne(TIMESTAMP, TIMESTAMP) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 2061 Ne;
            TIMESTAMP_LT = 2054: timestamp_lt(TIMESTAMP, TIMESTAMP) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 2062 Lt;
            TIMESTAMP_LE = 2055: timestamp_le(TIMESTAMP, TIMESTAMP) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 2063 Le;
            TIMESTAMP_GT = 2057: timestamp_gt(TIMESTAMP, TIMESTAMP) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 2064 Gt;
            TIMESTAMP_GE = 2056: timestamp_ge(TIMESTAMP, TIMESTAMP) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 2065 Ge;
            ARRAY_EQ = 744: array_eq(ANYARRAY, ANYARRAY) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1070 Eq;
            ARRAY_NE = 390: array_ne(ANYARRAY, ANYARRAY) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1071 Ne;
            CASH_EQ = 888: cash_eq(MONEY, MONEY) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 900 Eq;
            CASH_NE = 889: cash_ne(MONEY, MONEY) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 901 Ne;
            CASH_LT = 890: cash_lt(MONEY, MONEY) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 902 Lt;
            CASH_LE = 891: cash_le(MONEY, MONEY) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 904 Le;
            CASH_GT = 892: cash_gt(MONEY, MONEY) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 903 Gt;
            CASH_GE = 893: cash_ge(MONEY, MONEY) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 905 Ge;
            XIDEQ = 68: xideq(XID, XID) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 352 Eq;
            XIDNEQ = 3308: xidneq(XID, XID) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 3315 Ne;
            PG_LSN_EQ = 3233: pg_lsn_eq(PG_LSN, PG_LSN) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 3222 Eq;
            PG_LSN_NE = 3236: pg_lsn_ne(PG_LSN, PG_LSN) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 3223 Ne;
            PG_LSN_LT = 3231: pg_lsn_lt(PG_LSN, PG_LSN) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 3224 Lt;
            PG_LSN_LE = 3232: pg_lsn_le(PG_LSN, PG_LSN) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 3226 Le;
            PG_LSN_GT = 3235: pg_lsn_gt(PG_LSN, PG_LSN) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 3225 Gt;
            PG_LSN_GE = 3234: pg_lsn_ge(PG_LSN, PG_LSN) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 3227 Ge;
            XID8EQ = 5084: xid8eq(XID8, XID8) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 5068 Eq;
            OID8EQ = 6449: oid8eq(OID8, OID8) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 6443 Eq;
            XID8NE = 5085: xid8ne(XID8, XID8) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 5072 Ne;
            OID8NE = 6450: oid8ne(OID8, OID8) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 6444 Ne;
            XID8LT = 5034: xid8lt(XID8, XID8) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 5073 Lt;
            OID8LT = 6451: oid8lt(OID8, OID8) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 6445 Lt;
            XID8LE = 5036: xid8le(XID8, XID8) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 5075 Le;
            OID8LE = 6452: oid8le(OID8, OID8) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 6447 Le;
            XID8GT = 5035: xid8gt(XID8, XID8) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 5074 Gt;
            OID8GT = 6453: oid8gt(OID8, OID8) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 6446 Gt;
            XID8GE = 5037: xid8ge(XID8, XID8) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 5076 Ge;
            OID8GE = 6454: oid8ge(OID8, OID8) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 6448 Ge;

            // Aggregates and window functions
            COUNT_STAR = 2803: count() -> INT8, kind Aggregate, null CalledOnNullInput, Immutable, Never, aggregate;
            COUNT_ANY = 2147: count(ANY) -> INT8, kind Aggregate, null CalledOnNullInput, Immutable, Never, aggregate;
            SUM_INT2 = 2109: sum(INT2) -> INT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            SUM_INT4 = 2108: sum(INT4) -> INT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            SUM_INT8 = 2107: sum(INT8) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            SUM_FLOAT4 = 2110: sum(FLOAT4) -> FLOAT4, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            SUM_FLOAT8 = 2111: sum(FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            SUM_MONEY = 2112: sum(MONEY) -> MONEY, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            SUM_INTERVAL = 2113: sum(INTERVAL) -> INTERVAL, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            SUM_NUMERIC = 2114: sum(NUMERIC) -> NUMERIC, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            DENSE_RANK = 3102: dense_rank() -> INT8, kind Window, null CalledOnNullInput, Immutable, Never, window;
            PERCENT_RANK = 3103: percent_rank() -> FLOAT8, kind Window, null CalledOnNullInput, Immutable, Never, window;
            CUME_DIST = 3104: cume_dist() -> FLOAT8, kind Window, null CalledOnNullInput, Immutable, Never, window;
            NTILE = 3105: ntile(INT4) -> INT4, kind Window, null Strict, Immutable, Always, window;
            LAG_OFFSET = 3107: lag(ANYELEMENT, INT4) -> ANYELEMENT, kind Window, null Strict, Immutable, Always, window;
            LAG_DEFAULT = 3108: lag(ANYCOMPATIBLE, INT4, ANYCOMPATIBLE) -> ANYCOMPATIBLE, kind Window, null Strict, Immutable, Always, window;
            LEAD = 3109: lead(ANYELEMENT) -> ANYELEMENT, kind Window, null Strict, Immutable, Always, window;
            LEAD_OFFSET = 3110: lead(ANYELEMENT, INT4) -> ANYELEMENT, kind Window, null Strict, Immutable, Always, window;
            LEAD_DEFAULT = 3111: lead(ANYCOMPATIBLE, INT4, ANYCOMPATIBLE) -> ANYCOMPATIBLE, kind Window, null Strict, Immutable, Always, window;
            FIRST_VALUE = 3112: first_value(ANYELEMENT) -> ANYELEMENT, kind Window, null Strict, Immutable, Always, window;
            LAST_VALUE = 3113: last_value(ANYELEMENT) -> ANYELEMENT, kind Window, null Strict, Immutable, Always, window;
            NTH_VALUE = 3114: nth_value(ANYELEMENT, INT4) -> ANYELEMENT, kind Window, null Strict, Immutable, Always, window;
            LAG = 3106: lag(ANYELEMENT) -> ANYELEMENT, kind Window, null Strict, Immutable, Always, window;
            RANK = 3101: rank() -> INT8, kind Window, null CalledOnNullInput, Immutable, Never, window;
            ROW_NUMBER = 3100: row_number() -> INT8, kind Window, null CalledOnNullInput, Immutable, Never, window(row_number);

            // Scalar functions
            CONCAT = 3058: concat(ANY) -> TEXT, variadic ANY, null CalledOnNullInput, Stable, Never, scalar(concat_values);
            PG_MY_TEMP_SCHEMA = 2854: pg_my_temp_schema() -> OID, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::MyTempSchema);
            CURRENT_SCHEMA = 1402: current_schema() -> NAME, null Strict, Stable, Always, scalar(current_schema), implementation Implementation::Session(SessionFunction::CurrentSchema);
            PG_TYPEOF = 1619: pg_typeof(ANY) -> REGTYPE, null CalledOnNullInput, Stable, Never, scalar(pg_typeof);
            OCTET_LENGTH_BYTEA = 720: octet_length(BYTEA) -> INT4, null Strict, Immutable, Propagate, scalar(octets);
            INITCAP_TEXT = 872: initcap(TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(initcap);
            TO_BIN_INT4 = 6330: to_bin(INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(to_bin);
            TO_BIN_INT8 = 6331: to_bin(INT8) -> TEXT, null Strict, Immutable, Propagate, scalar(to_bin);
            TO_HEX_INT8 = 2090: to_hex(INT8) -> TEXT, null Strict, Immutable, Propagate, scalar(to_hex);
            TO_HEX_INT4 = 2089: to_hex(INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(to_hex);
            TO_OCT_INT4 = 6332: to_oct(INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(to_oct);
            TO_OCT_INT8 = 6333: to_oct(INT8) -> TEXT, null Strict, Immutable, Propagate, scalar(to_oct);
            TRANSLATE_TEXT_TEXT_TEXT = 878: translate(TEXT, TEXT, TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(translate);
            UNISTR_TEXT = 6198: unistr(TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(unistr);
            LOWER = 870: lower(TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(lower);
            UPPER = 871: upper(TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(upper);
            SUBSTR_TEXT_INT4_INT4 = 877: substr(TEXT, INT4, INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(substr_length);
            SUBSTR_TEXT_INT4 = 883: substr(TEXT, INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(substr_from);
            CHR = 1621: chr(INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(chr);
            UNICODE_VERSION = 4549: unicode_version() -> TEXT, null Strict, Immutable, Never, scalar(unicode_version);
            UNICODE_ASSIGNED = 6105: unicode_assigned(TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(unicode_assigned);
            NORMALIZE_TEXT = 16372: normalize(TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(normalize);
            NORMALIZE_TEXT_TEXT = 4350: normalize(TEXT, TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(normalize);
            IS_NORMALIZED_TEXT = 16371: is_normalized(TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(is_normalized);
            IS_NORMALIZED_TEXT_TEXT = 4351: is_normalized(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(is_normalized);
            OVERLAY_TEXT_TEXT_INT4_INT4 = 1404: overlay(TEXT, TEXT, INT4, INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(overlay);
            OVERLAY_TEXT_TEXT_INT4 = 1405: overlay(TEXT, TEXT, INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(overlay);
            POSITION_BYTEA_BYTEA = 2014: position(BYTEA, BYTEA) -> INT4, null Strict, Immutable, Always, scalar(bytea_position);
            POSITION_TEXT_TEXT = 849: position(TEXT, TEXT) -> INT4, null Strict, Immutable, Propagate, scalar(text_position);
            SIMILAR_TO_ESCAPE_TEXT = 1987: similar_to_escape(TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(similar_to_escape);
            SIMILAR_TO_ESCAPE_TEXT_TEXT = 1986: similar_to_escape(TEXT, TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(similar_to_escape);
            SUBSTRING_TEXT_TEXT = 2073: substring(TEXT, TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(regex_substring);
            SUBSTRING_TEXT_TEXT_TEXT = 2074: substring(TEXT, TEXT, TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(similar_substring);
            BTRIM_BYTEA_BYTEA = 2015: btrim(BYTEA, BYTEA) -> BYTEA, null Strict, Immutable, Propagate, scalar(btrim_bytes);
            LTRIM_BYTEA_BYTEA = 6195: ltrim(BYTEA, BYTEA) -> BYTEA, null Strict, Immutable, Propagate, scalar(ltrim_bytes);
            RTRIM_BYTEA_BYTEA = 6196: rtrim(BYTEA, BYTEA) -> BYTEA, null Strict, Immutable, Propagate, scalar(rtrim_bytes);
            OVERLAPS_TIMETZ = 1271: overlaps(TIME_WITH_TIME_ZONE, TIME_WITH_TIME_ZONE, TIME_WITH_TIME_ZONE, TIME_WITH_TIME_ZONE) -> BOOL, null CalledOnNullInput, Immutable, Always, scalar(overlaps);
            OVERLAPS_TIME = 1308: overlaps(TIME, TIME, TIME, TIME) -> BOOL, null CalledOnNullInput, Immutable, Always, scalar(overlaps);
            OVERLAPS_TIME_INTERVAL = 1309: overlaps(TIME, INTERVAL, TIME, INTERVAL) -> BOOL, null CalledOnNullInput, Immutable, Always, scalar(overlaps);
            OVERLAPS_TIME_END_DURATION = 1310: overlaps(TIME, TIME, TIME, INTERVAL) -> BOOL, null CalledOnNullInput, Immutable, Always, scalar(overlaps);
            OVERLAPS_TIME_DURATION_END = 1311: overlaps(TIME, INTERVAL, TIME, TIME) -> BOOL, null CalledOnNullInput, Immutable, Always, scalar(overlaps);
            OVERLAPS_TS = 2041: overlaps(TIMESTAMP, TIMESTAMP, TIMESTAMP, TIMESTAMP) -> BOOL, null CalledOnNullInput, Immutable, Always, scalar(overlaps);
            OVERLAPS_TS_INTERVAL = 2042: overlaps(TIMESTAMP, INTERVAL, TIMESTAMP, INTERVAL) -> BOOL, null CalledOnNullInput, Immutable, Always, scalar(overlaps);
            OVERLAPS_TS_END_DURATION = 2043: overlaps(TIMESTAMP, TIMESTAMP, TIMESTAMP, INTERVAL) -> BOOL, null CalledOnNullInput, Immutable, Always, scalar(overlaps);
            OVERLAPS_TS_DURATION_END = 2044: overlaps(TIMESTAMP, INTERVAL, TIMESTAMP, TIMESTAMP) -> BOOL, null CalledOnNullInput, Immutable, Always, scalar(overlaps);
            OVERLAPS_TSTZ = 1304: overlaps(TIMESTAMPTZ, TIMESTAMPTZ, TIMESTAMPTZ, TIMESTAMPTZ) -> BOOL, null CalledOnNullInput, Immutable, Always, scalar(overlaps);
            OVERLAPS_TSTZ_INTERVAL = 1305: overlaps(TIMESTAMPTZ, INTERVAL, TIMESTAMPTZ, INTERVAL) -> BOOL, null CalledOnNullInput, Stable, Always, scalar(overlaps);
            OVERLAPS_TSTZ_END_DURATION = 1306: overlaps(TIMESTAMPTZ, TIMESTAMPTZ, TIMESTAMPTZ, INTERVAL) -> BOOL, null CalledOnNullInput, Stable, Always, scalar(overlaps);
            OVERLAPS_TSTZ_DURATION_END = 1307: overlaps(TIMESTAMPTZ, INTERVAL, TIMESTAMPTZ, TIMESTAMPTZ) -> BOOL, null CalledOnNullInput, Stable, Always, scalar(overlaps);
            SUBSTRING_TEXT_INT4_INT4 = 936: substring(TEXT, INT4, INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(substr_length);
            SUBSTRING_TEXT_INT4 = 937: substring(TEXT, INT4) -> TEXT, null Strict, Immutable, Propagate, scalar(substr_from);
            REVERSE_TEXT = 3062: reverse(TEXT) -> TEXT, null Strict, Immutable, Propagate, scalar(reverse_text);
            REVERSE_BYTEA = 6382: reverse(BYTEA) -> BYTEA, null Strict, Immutable, Propagate, scalar(reverse_bytes);
            LENGTH_TEXT = 1317: length(TEXT) -> INT4, null Strict, Immutable, Propagate, scalar(length);
            LENGTH_BPCHAR = 1318: length(BPCHAR) -> INT4, null Strict, Immutable, Propagate, scalar(length);
            CHARACTER_LENGTH_BPCHAR = 1367: character_length(BPCHAR) -> INT4, null Strict, Immutable, Propagate, scalar(length);
            CHARACTER_LENGTH_TEXT = 1369: character_length(TEXT) -> INT4, null Strict, Immutable, Propagate, scalar(length);
            CHAR_LENGTH_BPCHAR = 1372: char_length(BPCHAR) -> INT4, null Strict, Immutable, Propagate, scalar(length);
            OCTET_LENGTH_TEXT = 1374: octet_length(TEXT) -> INT4, null Strict, Immutable, Propagate, scalar(octets);
            OCTET_LENGTH_BPCHAR = 1375: octet_length(BPCHAR) -> INT4, null Strict, Immutable, Propagate, scalar(octets);
            CHAR_LENGTH_TEXT = 1381: char_length(TEXT) -> INT4, null Strict, Immutable, Propagate, scalar(length);
            ROUND_FLOAT8 = 1342: round(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(round);
            TRUNC_FLOAT8 = 1343: trunc(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(trunc);
            DEXP = 233: dexp(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            DLOG1 = 234: dlog1(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            LN_FLOAT8 = 1341: ln(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            EXP_FLOAT8 = 1347: exp(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            ASIND = 2731: asind(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            ACOSD = 2732: acosd(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            ATAND = 2733: atand(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            ATAN2D = 2734: atan2d(FLOAT8, FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            SIND = 2735: sind(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            COSD = 2736: cosd(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            TAND = 2737: tand(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            COTD = 2738: cotd(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            SINH = 2462: sinh(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            COSH = 2463: cosh(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            TANH = 2464: tanh(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            ASINH = 2465: asinh(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            ACOSH = 2466: acosh(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            ATANH = 2467: atanh(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            ERF = 6219: erf(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            ERFC = 6220: erfc(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            GAMMA = 6383: gamma(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            LGAMMA = 6384: lgamma(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            PI = 1610: pi() -> FLOAT8, null Strict, Immutable, Propagate, scalar(float_math);
            SIN_FLOAT8 = 1604: sin(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(sine);
            COS_FLOAT8 = 1605: cos(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(cosine);
            INT2ABS = 1253: int2abs(INT2) -> INT2, null Strict, Immutable, Propagate, scalar(abs), operator 682 "@";
            INT4ABS = 1251: int4abs(INT4) -> INT4, null Strict, Immutable, Propagate, scalar(abs), operator 773 "@";
            INT8ABS = 1230: int8abs(INT8) -> INT8, null Strict, Immutable, Propagate, scalar(abs), operator 473 "@";
            FLOAT4ABS = 207: float4abs(FLOAT4) -> FLOAT4, null Strict, Immutable, Propagate, scalar(abs), operator 590 "@";
            FLOAT8ABS = 221: float8abs(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(abs), operator 595 "@";
            NUMERIC_ABS = 1704: numeric_abs(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(abs), operator 1763 "@";
            DSQRT = 230: dsqrt(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(square_root), operator 596 "|/";
            DCBRT = 231: dcbrt(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(cube_root), operator 597 "||/";
            CBRT_FLOAT8 = 1345: cbrt(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(cube_root);
            SQRT_FLOAT8 = 1344: sqrt(FLOAT8) -> FLOAT8, null Strict, Immutable, Propagate, scalar(square_root);
            WIDTH_BUCKET_ARRAY = 3218: width_bucket(ANYCOMPATIBLE, ANYCOMPATIBLEARRAY) -> INT4, null Strict, Immutable, Propagate, scalar(width_bucket_array);
            WIDTH_BUCKET_FLOAT8 = 320: width_bucket(FLOAT8, FLOAT8, FLOAT8, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(width_bucket);
            WIDTH_BUCKET_NUMERIC = 2170: width_bucket(NUMERIC, NUMERIC, NUMERIC, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(width_bucket);
            EXP_NUMERIC = 1732: exp(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(numeric_math);
            NUMERIC_EXP = 1733: numeric_exp(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(numeric_math);
            LN_NUMERIC = 1734: ln(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(numeric_math);
            NUMERIC_LN = 1735: numeric_ln(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(numeric_math);
            LOG_NUMERIC2 = 1736: log(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(numeric_math);
            NUMERIC_LOG = 1737: numeric_log(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(numeric_math);
            LOG_NUMERIC = 1741: log(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(numeric_math);
            LOG10_NUMERIC = 1481: log10(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(numeric_math);
            POW_NUMERIC = 1738: pow(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(numeric_math);
            POWER_NUMERIC = 2169: power(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(numeric_math);
            NUMERIC_POWER = 1739: numeric_power(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(numeric_math), operator 1038 "^";
            NUMERIC_INC = 1764: numeric_inc(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(numeric_math);
            NUMERIC_SCALE = 3281: scale(NUMERIC) -> INT4, null Strict, Immutable, Always, scalar(display_scale);
            NUMERIC_MIN_SCALE = 5042: min_scale(NUMERIC) -> INT4, null Strict, Immutable, Always, scalar(minimum_scale);
            NUMERIC_TRIM_SCALE = 5043: trim_scale(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(trim_scale);
            NUMERIC_DIV_TRUNC = 1973: div(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(div_trunc);
            MOD_NUMERIC = 1728: mod(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(modulo);
            NUMERIC_GCD = 5048: gcd(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(numeric_gcd);
            NUMERIC_LCM = 5049: lcm(NUMERIC, NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(numeric_lcm);
            NUMERIC_FACTORIAL = 1376: factorial(INT8) -> NUMERIC, null Strict, Immutable, Propagate, scalar(factorial);
            SIGN_NUMERIC = 1706: sign(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(sign);
            ROUND_NUMERIC_INT4 = 1707: round(NUMERIC, INT4) -> NUMERIC, null Strict, Immutable, Propagate, scalar(round_scale);
            ROUND_NUMERIC = 1708: round(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(round);
            TRUNC_NUMERIC_INT4 = 1709: trunc(NUMERIC, INT4) -> NUMERIC, null Strict, Immutable, Propagate, scalar(trunc_scale);
            TRUNC_NUMERIC = 1710: trunc(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(trunc);
            CEIL_NUMERIC = 1711: ceil(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(ceil);
            FLOOR_NUMERIC = 1712: floor(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(floor);
            SQRT_NUMERIC = 1730: sqrt(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(square_root);
            NUMERIC_SQRT = 1731: numeric_sqrt(NUMERIC) -> NUMERIC, null Strict, Immutable, Propagate, scalar(square_root);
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
            BITEQ = 1581: biteq(BIT, BIT) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1784 Eq;
            BITNE = 1582: bitne(BIT, BIT) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1785 Ne;
            BITGE = 1592: bitge(BIT, BIT) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1789 Ge;
            BITGT = 1593: bitgt(BIT, BIT) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1787 Gt;
            BITLE = 1594: bitle(BIT, BIT) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1788 Le;
            BITLT = 1595: bitlt(BIT, BIT) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1786 Lt;
            BITCMP = 1596: bitcmp(BIT, BIT) -> INT4, null Strict, Immutable, Propagate, scalar(bit_operation);
            VARBITEQ = 1666: varbiteq(VARBIT, VARBIT) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1804 Eq;
            VARBITNE = 1667: varbitne(VARBIT, VARBIT) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1805 Ne;
            VARBITGE = 1668: varbitge(VARBIT, VARBIT) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1809 Ge;
            VARBITGT = 1669: varbitgt(VARBIT, VARBIT) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1807 Gt;
            VARBITLE = 1670: varbitle(VARBIT, VARBIT) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1808 Le;
            VARBITLT = 1671: varbitlt(VARBIT, VARBIT) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1806 Lt;
            VARBITCMP = 1672: varbitcmp(VARBIT, VARBIT) -> INT4, null Strict, Immutable, Propagate, scalar(bit_operation);
            BITAND = 1673: bitand(BIT, BIT) -> BIT, null Strict, Immutable, Propagate, scalar(bit_operation), operator 1791 "&";
            BITOR = 1674: bitor(BIT, BIT) -> BIT, null Strict, Immutable, Propagate, scalar(bit_operation), operator 1792 "|";
            BITXOR = 1675: bitxor(BIT, BIT) -> BIT, null Strict, Immutable, Propagate, scalar(bit_operation), operator 1793 "#";
            BITNOT = 1676: bitnot(BIT) -> BIT, null Strict, Immutable, Propagate, scalar(bit_operation), operator 1794 "~";
            BITSHIFTLEFT = 1677: bitshiftleft(BIT, INT4) -> BIT, null Strict, Immutable, Propagate, scalar(bit_operation), operator 1795 "<<";
            BITSHIFTRIGHT = 1678: bitshiftright(BIT, INT4) -> BIT, null Strict, Immutable, Propagate, scalar(bit_operation), operator 1796 ">>";
            BITCAT = 1679: bitcat(VARBIT, VARBIT) -> VARBIT, null Strict, Immutable, Propagate, scalar(bit_operation), operator 1797 "||";
            BIT_SUBSTRING_LENGTH = 1680: substring(BIT, INT4, INT4) -> BIT, null Strict, Immutable, Propagate, scalar(bit_operation);
            BIT_STRING_LENGTH = 1681: length(BIT) -> INT4, null Strict, Immutable, Propagate, scalar(bit_operation);
            BIT_OCTET_LENGTH = 1682: octet_length(BIT) -> INT4, null Strict, Immutable, Propagate, scalar(bit_operation);
            BIT_POSITION = 1698: position(BIT, BIT) -> INT4, null Strict, Immutable, Propagate, scalar(bit_operation);
            BIT_SUBSTRING = 1699: substring(BIT, INT4) -> BIT, null Strict, Immutable, Propagate, scalar(bit_operation);
            BIT_LENGTH_BYTEA = 1810: bit_length(BYTEA) -> INT4, null Strict, Immutable, Propagate, scalar(bit_length);
            BIT_LENGTH_TEXT = 1811: bit_length(TEXT) -> INT4, null Strict, Immutable, Propagate, scalar(bit_length);
            BIT_LENGTH_BIT = 1812: bit_length(BIT) -> INT4, null Strict, Immutable, Propagate, scalar(bit_operation);
            BIT_OVERLAY_LENGTH = 3030: overlay(BIT, BIT, INT4, INT4) -> BIT, null Strict, Immutable, Propagate, scalar(bit_operation);
            BIT_OVERLAY = 3031: overlay(BIT, BIT, INT4) -> BIT, null Strict, Immutable, Propagate, scalar(bit_operation);
            BIT_GET = 3032: get_bit(BIT, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(bit_operation);
            BIT_SET = 3033: set_bit(BIT, INT4, INT4) -> BIT, null Strict, Immutable, Propagate, scalar(bit_operation);
            BIT_COUNT_BIT = 6162: bit_count(BIT) -> INT8, null Strict, Immutable, Propagate, scalar(bit_operation);
            BIT_FROM_INT4 = 1683: bit(INT4, INT4) -> BIT, null Strict, Immutable, Propagate, scalar(convert);
            BIT_FROM_INT8 = 2075: bit(INT8, INT4) -> BIT, null Strict, Immutable, Propagate, scalar(convert);
            INT4_FROM_BIT = 1684: int4(BIT) -> INT4, null Strict, Immutable, Propagate, scalar(convert);
            INT8_FROM_BIT = 2076: int8(BIT) -> INT8, null Strict, Immutable, Propagate, scalar(convert);
            BIT_TYPMOD = 1685: bit(BIT, INT4, BOOL) -> BIT, null Strict, Immutable, Propagate, scalar(convert);
            VARBIT_TYPMOD = 1687: varbit(VARBIT, INT4, BOOL) -> VARBIT, null Strict, Immutable, Propagate, scalar(convert);
            BPCHAR_TYPMOD = 668: bpchar(BPCHAR, INT4, BOOL) -> BPCHAR, null Strict, Immutable, Propagate, scalar(convert);
            VARCHAR_TYPMOD = 669: varchar(VARCHAR, INT4, BOOL) -> VARCHAR, null Strict, Immutable, Propagate, scalar(convert);
            NUMERIC_TYPMOD = 1703: numeric(NUMERIC, INT4) -> NUMERIC, null Strict, Immutable, Propagate, scalar(convert);

            // Aggregate support functions
            FLOAT8_VAR_POP = 2512: float8_var_pop(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_VAR_SAMP = 1831: float8_var_samp(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_STDDEV_POP = 2513: float8_stddev_pop(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_STDDEV_SAMP = 1832: float8_stddev_samp(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_REGR_ACCUM = 2806: float8_regr_accum(FLOAT8_ARRAY, FLOAT8, FLOAT8) -> FLOAT8_ARRAY, null Strict, Immutable, Never, scalar(statistics);
            FLOAT8_REGR_COMBINE = 3342: float8_regr_combine(FLOAT8_ARRAY, FLOAT8_ARRAY) -> FLOAT8_ARRAY, null Strict, Immutable, Never, scalar(statistics);
            FLOAT8_REGR_SXX = 2807: float8_regr_sxx(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_REGR_SYY = 2808: float8_regr_syy(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_REGR_SXY = 2809: float8_regr_sxy(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_REGR_AVGX = 2810: float8_regr_avgx(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_REGR_AVGY = 2811: float8_regr_avgy(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_REGR_R2 = 2812: float8_regr_r2(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_REGR_SLOPE = 2813: float8_regr_slope(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_REGR_INTERCEPT = 2814: float8_regr_intercept(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_COVAR_POP = 2815: float8_covar_pop(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_COVAR_SAMP = 2816: float8_covar_samp(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_CORR = 2817: float8_corr(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            VAR_POP_FLOAT4 = 2721: var_pop(FLOAT4) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VAR_POP_FLOAT8 = 2722: var_pop(FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VAR_SAMP_FLOAT4 = 2644: var_samp(FLOAT4) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VAR_SAMP_FLOAT8 = 2645: var_samp(FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VARIANCE_FLOAT4 = 2151: variance(FLOAT4) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            VARIANCE_FLOAT8 = 2152: variance(FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_POP_FLOAT4 = 2727: stddev_pop(FLOAT4) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_POP_FLOAT8 = 2728: stddev_pop(FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_SAMP_FLOAT4 = 2715: stddev_samp(FLOAT4) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_SAMP_FLOAT8 = 2716: stddev_samp(FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_FLOAT4 = 2157: stddev(FLOAT4) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            STDDEV_FLOAT8 = 2158: stddev(FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            REGR_COUNT = 2818: regr_count(FLOAT8, FLOAT8) -> INT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            REGR_SXX = 2819: regr_sxx(FLOAT8, FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            REGR_SYY = 2820: regr_syy(FLOAT8, FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            REGR_SXY = 2821: regr_sxy(FLOAT8, FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            REGR_AVGX = 2822: regr_avgx(FLOAT8, FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            REGR_AVGY = 2823: regr_avgy(FLOAT8, FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            REGR_R2 = 2824: regr_r2(FLOAT8, FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            REGR_SLOPE = 2825: regr_slope(FLOAT8, FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            REGR_INTERCEPT = 2826: regr_intercept(FLOAT8, FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            COVAR_POP = 2827: covar_pop(FLOAT8, FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            COVAR_SAMP = 2828: covar_samp(FLOAT8, FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            CORR = 2829: corr(FLOAT8, FLOAT8) -> FLOAT8, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            ANY_VALUE = 6291: any_value(ANYELEMENT) -> ANYELEMENT, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            ANY_VALUE_TRANSFN = 6292: any_value_transfn(ANYELEMENT, ANYELEMENT) -> ANYELEMENT, null Strict, Immutable, Never, scalar(statistics);
            INT8INC_FLOAT8_FLOAT8 = 2805: int8inc_float8_float8(INT8, FLOAT8, FLOAT8) -> INT8, null Strict, Immutable, Never, scalar(statistics);
            FLOAT4_ACCUM = 208: float4_accum(FLOAT8_ARRAY, FLOAT4) -> FLOAT8_ARRAY, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_ACCUM = 222: float8_accum(FLOAT8_ARRAY, FLOAT8) -> FLOAT8_ARRAY, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_COMBINE = 276: float8_combine(FLOAT8_ARRAY, FLOAT8_ARRAY) -> FLOAT8_ARRAY, null Strict, Immutable, Always, scalar(statistics);
            FLOAT8_AVG = 1830: float8_avg(FLOAT8_ARRAY) -> FLOAT8, null Strict, Immutable, Always, scalar(statistics);
            INT4_AVG_COMBINE = 3324: int4_avg_combine(INT8_ARRAY, INT8_ARRAY) -> INT8_ARRAY, null Strict, Immutable, Always, support;
            INT8_AVG = 1964: int8_avg(INT8_ARRAY) -> NUMERIC, null Strict, Immutable, Always, scalar(integer_state);
            NUMERIC_POLY_AVG = 3389: numeric_poly_avg(INTERNAL) -> NUMERIC, null CalledOnNullInput, Immutable, Always, support;
            NUMERIC_VAR_SAMP = 1838: numeric_var_samp(INTERNAL) -> NUMERIC, null CalledOnNullInput, Immutable, Always, final_function(numeric_var_samp);
            NUMERIC_STDDEV_SAMP = 1839: numeric_stddev_samp(INTERNAL) -> NUMERIC, null CalledOnNullInput, Immutable, Always, final_function(numeric_stddev_samp);
            NUMERIC_VAR_POP = 2514: numeric_var_pop(INTERNAL) -> NUMERIC, null CalledOnNullInput, Immutable, Always, final_function(numeric_var_pop);
            NUMERIC_STDDEV_POP = 2596: numeric_stddev_pop(INTERNAL) -> NUMERIC, null CalledOnNullInput, Immutable, Always, final_function(numeric_stddev_pop);
            NUMERIC_ACCUM = 1833: numeric_accum(INTERNAL, NUMERIC) -> INTERNAL, null CalledOnNullInput, Immutable, Always, transition(numeric_accum);
            NUMERIC_SERIALIZE = 3335: numeric_serialize(INTERNAL) -> BYTEA, null Strict, Immutable, Always, support;
            NUMERIC_DESERIALIZE = 3336: numeric_deserialize(BYTEA, INTERNAL) -> INTERNAL, null Strict, Immutable, Always, support;
            NUMERIC_COMBINE = 3341: numeric_combine(INTERNAL, INTERNAL) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            NUMERIC_AVG = 1837: numeric_avg(INTERNAL) -> NUMERIC, null CalledOnNullInput, Immutable, Always, final_function(numeric_avg);
            INTERVAL_AVG_ACCUM = 1843: interval_avg_accum(INTERNAL, INTERVAL) -> INTERNAL, null CalledOnNullInput, Immutable, Always, transition(interval_accum);
            INTERVAL_AVG_COMBINE = 3325: interval_avg_combine(INTERNAL, INTERNAL) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            INTERVAL_AVG_ACCUM_INV = 3549: interval_avg_accum_inv(INTERNAL, INTERVAL) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            INTERVAL_AVG_SERIALIZE = 6324: interval_avg_serialize(INTERNAL) -> BYTEA, null Strict, Immutable, Always, support;
            INTERVAL_AVG_DESERIALIZE = 6325: interval_avg_deserialize(BYTEA, INTERNAL) -> INTERNAL, null Strict, Immutable, Always, support;
            INTERVAL_SUM = 6326: interval_sum(INTERNAL) -> INTERVAL, null CalledOnNullInput, Immutable, Always, final_function(interval_sum);
            INTERVAL_AVG = 1844: interval_avg(INTERNAL) -> INTERVAL, null CalledOnNullInput, Immutable, Always, final_function(interval_average);
            INT8INC_SUPPORT = 6236: int8inc_support(INTERNAL) -> INTERNAL, null Strict, Immutable, Always, support;
            INT8INC = 1219: int8inc(INT8) -> INT8, null Strict, Immutable, Always, integer_transition(increment_rows);
            INT8INC_ANY = 2804: int8inc_any(INT8, ANY) -> INT8, null Strict, Immutable, Always, integer_transition(increment_non_null);
            INT8DEC = 3546: int8dec(INT8) -> INT8, null Strict, Immutable, Always, integer_transition(decrement_rows);
            INT8DEC_ANY = 3547: int8dec_any(INT8, ANY) -> INT8, null Strict, Immutable, Always, integer_transition(decrement_non_null);
            INT2_SUM = 1840: int2_sum(INT8, INT2) -> INT8, null CalledOnNullInput, Immutable, Always, integer_transition(integer_sum);
            INT4_SUM = 1841: int4_sum(INT8, INT4) -> INT8, null CalledOnNullInput, Immutable, Always, integer_transition(integer_sum);
            INT2_AVG_ACCUM = 1962: int2_avg_accum(INT8_ARRAY, INT2) -> INT8_ARRAY, null Strict, Immutable, Always, scalar(integer_state);
            INT4_AVG_ACCUM = 1963: int4_avg_accum(INT8_ARRAY, INT4) -> INT8_ARRAY, null Strict, Immutable, Always, scalar(integer_state);
            INT2_AVG_ACCUM_INV = 3570: int2_avg_accum_inv(INT8_ARRAY, INT2) -> INT8_ARRAY, null Strict, Immutable, Always, scalar(integer_state);
            INT4_AVG_ACCUM_INV = 3571: int4_avg_accum_inv(INT8_ARRAY, INT4) -> INT8_ARRAY, null Strict, Immutable, Always, scalar(integer_state);
            INT2INT4_SUM = 3572: int2int4_sum(INT8_ARRAY) -> INT8, null Strict, Immutable, Always, scalar(integer_state);
            INT8_AVG_ACCUM = 2746: int8_avg_accum(INTERNAL, INT8) -> INTERNAL, null CalledOnNullInput, Immutable, Always, transition(bigint_sum);
            INT8_AVG_ACCUM_INV = 3387: int8_avg_accum_inv(INTERNAL, INT8) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            INT8_AVG_COMBINE = 2785: int8_avg_combine(INTERNAL, INTERNAL) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            INT8_AVG_SERIALIZE = 2786: int8_avg_serialize(INTERNAL) -> BYTEA, null Strict, Immutable, Always, support;
            INT8_AVG_DESERIALIZE = 2787: int8_avg_deserialize(BYTEA, INTERNAL) -> INTERNAL, null Strict, Immutable, Always, support;
            NUMERIC_POLY_SUM = 3388: numeric_poly_sum(INTERNAL) -> NUMERIC, null CalledOnNullInput, Immutable, Always, final_function(numeric_poly_sum);
            NUMERIC_AVG_ACCUM = 2858: numeric_avg_accum(INTERNAL, NUMERIC) -> INTERNAL, null CalledOnNullInput, Immutable, Always, transition(numeric_avg_accum);
            NUMERIC_ACCUM_INV = 3548: numeric_accum_inv(INTERNAL, NUMERIC) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            NUMERIC_AVG_COMBINE = 3337: numeric_avg_combine(INTERNAL, INTERNAL) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            NUMERIC_AVG_SERIALIZE = 2740: numeric_avg_serialize(INTERNAL) -> BYTEA, null Strict, Immutable, Always, support;
            NUMERIC_AVG_DESERIALIZE = 2741: numeric_avg_deserialize(BYTEA, INTERNAL) -> INTERNAL, null Strict, Immutable, Always, support;
            NUMERIC_SUM = 3178: numeric_sum(INTERNAL) -> NUMERIC, null CalledOnNullInput, Immutable, Always, final_function(numeric_sum);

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
            NAMEEQTEXT = 240: nameeqtext(NAME, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 254 Eq;
            NAMELTTEXT = 241: namelttext(NAME, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 255 Lt;
            NAMELETEXT = 242: nameletext(NAME, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 256 Le;
            NAMEGETEXT = 243: namegetext(NAME, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 257 Ge;
            NAMEGTTEXT = 244: namegttext(NAME, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 258 Gt;
            NAMENETEXT = 245: namenetext(NAME, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 259 Ne;
            TEXTEQNAME = 247: texteqname(TEXT, NAME) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 260 Eq;
            TEXTLTNAME = 248: textltname(TEXT, NAME) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 261 Lt;
            TEXTLENAME = 249: textlename(TEXT, NAME) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 262 Le;
            TEXTGENAME = 250: textgename(TEXT, NAME) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 263 Ge;
            TEXTGTNAME = 251: textgtname(TEXT, NAME) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 264 Gt;
            TEXTNENAME = 252: textnename(TEXT, NAME) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 265 Ne;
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
            XID8CMP = 5096: xid8cmp(XID8, XID8) -> INT4, null Strict, Immutable, Propagate, scalar(integer_cmp);
            BTOID8CMP = 6463: btoid8cmp(OID8, OID8) -> INT4, null Strict, Immutable, Propagate, scalar(integer_cmp);
            OID8_FROM_OID = 6436: oid8(OID) -> OID8, null Strict, Immutable, Propagate, scalar(convert);
            BTINT4CMP = 351: btint4cmp(INT4, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(integer_cmp);
            BTINT8CMP = 842: btint8cmp(INT8, INT8) -> INT4, null Strict, Immutable, Propagate, scalar(integer_cmp);
            BTINT48CMP = 2188: btint48cmp(INT4, INT8) -> INT4, null Strict, Immutable, Propagate, scalar(integer_cmp);
            BTINT84CMP = 2189: btint84cmp(INT8, INT4) -> INT4, null Strict, Immutable, Propagate, scalar(integer_cmp);
            INT4EQ = 65: int4eq(INT4, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 96 Eq;
            INT4NE = 144: int4ne(INT4, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 518 Ne;
            INT4LT = 66: int4lt(INT4, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 97 Lt;
            INT4LE = 149: int4le(INT4, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 523 Le;
            INT4GT = 147: int4gt(INT4, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 521 Gt;
            INT4GE = 150: int4ge(INT4, INT4) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 525 Ge;
            TEXTEQ = 67: texteq(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 98 Eq;
            TEXTNE = 157: textne(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 531 Ne;
            TEXT_PATTERN_LT = 2160: text_pattern_lt(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 2314 "~<~";
            TEXT_PATTERN_LE = 2161: text_pattern_le(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 2315 "~<=~";
            TEXT_PATTERN_GE = 2163: text_pattern_ge(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 2317 "~>=~";
            TEXT_PATTERN_GT = 2164: text_pattern_gt(TEXT, TEXT) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 2318 "~>~";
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

            // Range constructors.
            INT4_RANGE_2 = 3840: int4range(INT4, INT4) -> INT4_RANGE, null CalledOnNullInput, Immutable, Never, scalar(range_op);
            INT4_RANGE_3 = 3841: int4range(INT4, INT4, TEXT) -> INT4_RANGE, null CalledOnNullInput, Immutable, Never, scalar(range_op);
            NUM_RANGE_2 = 3844: numrange(NUMERIC, NUMERIC) -> NUM_RANGE, null CalledOnNullInput, Immutable, Never, scalar(range_op);
            NUM_RANGE_3 = 3845: numrange(NUMERIC, NUMERIC, TEXT) -> NUM_RANGE, null CalledOnNullInput, Immutable, Never, scalar(range_op);
            TS_RANGE_2 = 3933: tsrange(TIMESTAMP, TIMESTAMP) -> TS_RANGE, null CalledOnNullInput, Immutable, Never, scalar(range_op);
            TS_RANGE_3 = 3934: tsrange(TIMESTAMP, TIMESTAMP, TEXT) -> TS_RANGE, null CalledOnNullInput, Immutable, Never, scalar(range_op);
            TSTZ_RANGE_2 = 3937: tstzrange(TIMESTAMPTZ, TIMESTAMPTZ) -> TSTZ_RANGE, null CalledOnNullInput, Immutable, Never, scalar(range_op);
            TSTZ_RANGE_3 = 3938: tstzrange(TIMESTAMPTZ, TIMESTAMPTZ, TEXT) -> TSTZ_RANGE, null CalledOnNullInput, Immutable, Never, scalar(range_op);
            DATE_RANGE_2 = 3941: daterange(DATE, DATE) -> DATE_RANGE, null CalledOnNullInput, Immutable, Never, scalar(range_op);
            DATE_RANGE_3 = 3942: daterange(DATE, DATE, TEXT) -> DATE_RANGE, null CalledOnNullInput, Immutable, Never, scalar(range_op);
            INT8_RANGE_2 = 3945: int8range(INT8, INT8) -> INT8_RANGE, null CalledOnNullInput, Immutable, Never, scalar(range_op);
            INT8_RANGE_3 = 3946: int8range(INT8, INT8, TEXT) -> INT8_RANGE, null CalledOnNullInput, Immutable, Never, scalar(range_op);

            CONSTRUCT_POINT = 1440: point(FLOAT8, FLOAT8) -> POINT, null Strict, Immutable, Propagate, scalar(construct_point);
            LSEG_CONSTRUCT = 993: lseg(POINT, POINT) -> LSEG, null Strict, Immutable, Propagate, scalar(construct_segment);

            // Additional overloads used during operator resolution
            ISCLOSED = 1430: isclosed(PATH) -> BOOL, null Strict, Immutable, Propagate, scalar(path_closure);
            LINE_EQ = 1492: line_eq(LINE, LINE) -> BOOL, null Strict, Immutable, Propagate, scalar(line_eq), operator 1616 Eq;
            LINE_CONSTRUCT_PP = 1493: line(POINT, POINT) -> LINE, null Strict, Immutable, Propagate, scalar(construct_line);
            ISOPEN = 1431: isopen(PATH) -> BOOL, null Strict, Immutable, Propagate, scalar(path_closure);
            PCLOSE = 1433: pclose(PATH) -> PATH, null Strict, Immutable, Propagate, scalar(path_closure);
            POPEN = 1434: popen(PATH) -> PATH, null Strict, Immutable, Propagate, scalar(path_closure);
            CIRCLE_EQ = 1462: circle_eq(CIRCLE, CIRCLE) -> BOOL, null Strict, Immutable, Propagate, scalar(circle_compare), operator 1500 Eq;
            CIRCLE_NE = 1463: circle_ne(CIRCLE, CIRCLE) -> BOOL, null Strict, Immutable, Propagate, scalar(circle_compare), operator 1501 Ne;
            CIRCLE_LT = 1464: circle_lt(CIRCLE, CIRCLE) -> BOOL, null Strict, Immutable, Propagate, scalar(circle_compare), operator 1502 Lt;
            CIRCLE_GT = 1465: circle_gt(CIRCLE, CIRCLE) -> BOOL, null Strict, Immutable, Propagate, scalar(circle_compare), operator 1503 Gt;
            CIRCLE_LE = 1466: circle_le(CIRCLE, CIRCLE) -> BOOL, null Strict, Immutable, Propagate, scalar(circle_compare), operator 1504 Le;
            CIRCLE_GE = 1467: circle_ge(CIRCLE, CIRCLE) -> BOOL, null Strict, Immutable, Propagate, scalar(circle_compare), operator 1505 Ge;
            CIRCLE_AREA = 1468: area(CIRCLE) -> FLOAT8, null Strict, Immutable, Propagate, scalar(circle_measure);
            CIRCLE_DIAMETER = 1469: diameter(CIRCLE) -> FLOAT8, null Strict, Immutable, Propagate, scalar(circle_measure);
            CIRCLE_RADIUS = 1470: radius(CIRCLE) -> FLOAT8, null Strict, Immutable, Propagate, scalar(circle_measure);
            CIRCLE_DISTANCE = 1471: circle_distance(CIRCLE, CIRCLE) -> FLOAT8, null Strict, Immutable, Propagate, scalar(circle_distance), operator 1520 "<->";
            CENTER_CIRCLE = 1543: center(CIRCLE) -> POINT, null Strict, Immutable, Propagate, scalar(circle_center);
            CIRCLE_CENTER = 1472: circle_center(CIRCLE) -> POINT, null Strict, Immutable, Propagate, scalar(circle_center);
            CIRCLE_OVERLAP = 1459: circle_overlap(CIRCLE, CIRCLE) -> BOOL, null Strict, Immutable, Propagate, scalar(circle_overlap), operator 1513 "&&";
            POINT_NE = 988: point_ne(POINT, POINT) -> BOOL, null Strict, Immutable, Propagate, scalar(point_ne), operator 713 Ne;
            PATH_N_LT = 982: path_n_lt(PATH, PATH) -> BOOL, null Strict, Immutable, Propagate, scalar(path_compare), operator 793 Lt;
            PATH_N_GT = 983: path_n_gt(PATH, PATH) -> BOOL, null Strict, Immutable, Propagate, scalar(path_compare), operator 794 Gt;
            PATH_N_EQ = 984: path_n_eq(PATH, PATH) -> BOOL, null Strict, Immutable, Propagate, scalar(path_compare), operator 792 Eq;
            PATH_N_LE = 985: path_n_le(PATH, PATH) -> BOOL, null Strict, Immutable, Propagate, scalar(path_compare), operator 795 Le;
            PATH_N_GE = 986: path_n_ge(PATH, PATH) -> BOOL, null Strict, Immutable, Propagate, scalar(path_compare), operator 796 Ge;
            PATH_INTER = 973: path_inter(PATH, PATH) -> BOOL, null Strict, Immutable, Propagate, scalar(path_inter), operator 798 "?#";
            PATH_INTERSECTION_POINT = 16381: path_intersection_point(PATH, PATH) -> POINT, null Strict, Immutable, Always, scalar(path_intersection_point);
            CASH_MUL_FLT4 = 846: cash_mul_flt4(MONEY, FLOAT4) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 843 "*";
            CASH_DIV_FLT4 = 847: cash_div_flt4(MONEY, FLOAT4) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 844 "/";
            FLT4_MUL_CASH = 848: flt4_mul_cash(FLOAT4, MONEY) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 845 "*";
            CASH_PL = 894: cash_pl(MONEY, MONEY) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 906 "+";
            CASH_MI = 895: cash_mi(MONEY, MONEY) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 907 "-";
            CASH_MUL_FLT8 = 896: cash_mul_flt8(MONEY, FLOAT8) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 908 "*";
            CASH_DIV_FLT8 = 897: cash_div_flt8(MONEY, FLOAT8) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 909 "/";
            CASH_MUL_INT4 = 864: cash_mul_int4(MONEY, INT4) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 912 "*";
            CASH_DIV_INT4 = 865: cash_div_int4(MONEY, INT4) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 913 "/";
            CASH_MUL_INT2 = 866: cash_mul_int2(MONEY, INT2) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 914 "*";
            CASH_DIV_INT2 = 867: cash_div_int2(MONEY, INT2) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 915 "/";
            FLT8_MUL_CASH = 919: flt8_mul_cash(FLOAT8, MONEY) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 916 "*";
            INT4_MUL_CASH = 862: int4_mul_cash(INT4, MONEY) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 917 "*";
            INT2_MUL_CASH = 863: int2_mul_cash(INT2, MONEY) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 918 "*";
            ACLCONTAINS = 1037: aclcontains(ACLITEM_ARRAY, ACLITEM) -> BOOL, null Strict, Immutable, Propagate, scalar(session), implementation Implementation::Session(SessionFunction::AclContains), operator 968 "@>";
            ACLEXPLODE = 1689: aclexplode(ACLITEM_ARRAY) -> RECORD, null Strict, Stable, Always, scalar(session), implementation Implementation::Session(SessionFunction::AclExplode);
            DATE_PL_INTERVAL = 2071: date_pl_interval(DATE, INTERVAL) -> TIMESTAMP, null Strict, Immutable, Always, scalar(date_pl_interval), operator 1076 "+";
            DATE_MI_INTERVAL = 2072: date_mi_interval(DATE, INTERVAL) -> TIMESTAMP, null Strict, Immutable, Always, scalar(date_mi_interval), operator 1077 "-";
            DATE_MI = 1140: date_mi(DATE, DATE) -> INT4, null Strict, Immutable, Always, scalar(date_difference), operator 1099 "-";
            DATE_PLI = 1141: date_pli(DATE, INT4) -> DATE, null Strict, Immutable, Always, scalar(date_pli), operator 1100 "+";
            DATE_MII = 1142: date_mii(DATE, INT4) -> DATE, null Strict, Immutable, Always, scalar(date_mii), operator 1101 "-";
            TIMESTAMPTZ_PL_INTERVAL = 1189: timestamptz_pl_interval(TIMESTAMPTZ, INTERVAL) -> TIMESTAMPTZ, null Strict, Stable, Always, scalar(timestamptz_pl_interval), operator 1327 "+";
            TIMESTAMPTZ_MI = 1188: timestamptz_mi(TIMESTAMPTZ, TIMESTAMPTZ) -> INTERVAL, null Strict, Immutable, Always, scalar(timestamp_difference), operator 1328 "-";
            TIMESTAMPTZ_MI_INTERVAL = 1190: timestamptz_mi_interval(TIMESTAMPTZ, INTERVAL) -> TIMESTAMPTZ, null Strict, Stable, Always, scalar(timestamptz_mi_interval), operator 1329 "-";
            INTERVAL_EQ = 1162: interval_eq(INTERVAL, INTERVAL) -> BOOL, null Strict, Immutable, Propagate, scalar(eq), operator 1330 Eq;
            INTERVAL_NE = 1163: interval_ne(INTERVAL, INTERVAL) -> BOOL, null Strict, Immutable, Propagate, scalar(ne), operator 1331 Ne;
            INTERVAL_LT = 1164: interval_lt(INTERVAL, INTERVAL) -> BOOL, null Strict, Immutable, Propagate, scalar(lt), operator 1332 Lt;
            INTERVAL_LE = 1165: interval_le(INTERVAL, INTERVAL) -> BOOL, null Strict, Immutable, Propagate, scalar(le), operator 1333 Le;
            INTERVAL_GE = 1166: interval_ge(INTERVAL, INTERVAL) -> BOOL, null Strict, Immutable, Propagate, scalar(ge), operator 1335 Ge;
            INTERVAL_GT = 1167: interval_gt(INTERVAL, INTERVAL) -> BOOL, null Strict, Immutable, Propagate, scalar(gt), operator 1334 Gt;
            INTERVAL_SCALE = 1200: interval(INTERVAL, INT4) -> INTERVAL, null Strict, Immutable, Propagate, scalar(convert);
            INTERVAL_CMP = 1315: interval_cmp(INTERVAL, INTERVAL) -> INT4, null Strict, Immutable, Propagate, scalar(interval_cmp);
            ISFINITE_INTERVAL = 1390: isfinite(INTERVAL) -> BOOL, null Strict, Immutable, Propagate, scalar(isfinite_interval);
            JUSTIFY_HOURS = 1175: justify_hours(INTERVAL) -> INTERVAL, null Strict, Immutable, Always, scalar(justify_hours);
            JUSTIFY_DAYS = 1295: justify_days(INTERVAL) -> INTERVAL, null Strict, Immutable, Always, scalar(justify_days);
            JUSTIFY_INTERVAL = 2711: justify_interval(INTERVAL) -> INTERVAL, null Strict, Immutable, Always, scalar(justify_interval);
            INTERVAL_UM = 1168: interval_um(INTERVAL) -> INTERVAL, null Strict, Immutable, Always, scalar(interval_um), operator 1336 "-";
            INTERVAL_PL = 1169: interval_pl(INTERVAL, INTERVAL) -> INTERVAL, null Strict, Immutable, Always, scalar(interval_pl), operator 1337 "+";
            INTERVAL_MI = 1170: interval_mi(INTERVAL, INTERVAL) -> INTERVAL, null Strict, Immutable, Always, scalar(interval_mi), operator 1338 "-";
            DATETIME_PL = 1272: datetime_pl(DATE, TIME) -> TIMESTAMP, null Strict, Immutable, Always, scalar(combine_datetime), operator 1360 "+";
            DATETIMETZ_PL = 1297: datetimetz_pl(DATE, TIME_WITH_TIME_ZONE) -> TIMESTAMPTZ, null Strict, Immutable, Always, scalar(combine_datetime), operator 1361 "+";
            TIMEDATE_PL = 1296: timedate_pl(TIME, DATE) -> TIMESTAMP, null Strict, Immutable, Always, scalar(combine_datetime), operator 1363 "+";
            TIMETZDATE_PL = 1298: timetzdate_pl(TIME_WITH_TIME_ZONE, DATE) -> TIMESTAMPTZ, null Strict, Immutable, Always, scalar(combine_datetime), operator 1366 "+";
            TIME_MI_TIME = 1690: time_mi_time(TIME, TIME) -> INTERVAL, null Strict, Immutable, Always, scalar(clock_difference), operator 1399 "-";
            INTERVAL_MUL = 1618: interval_mul(INTERVAL, FLOAT8) -> INTERVAL, null Strict, Immutable, Always, scalar(interval_mul), operator 1583 "*";
            MUL_D_INTERVAL = 1624: mul_d_interval(FLOAT8, INTERVAL) -> INTERVAL, null Strict, Immutable, Always, scalar(mul_d_interval), operator 1584 "*";
            INTERVAL_DIV = 1326: interval_div(INTERVAL, FLOAT8) -> INTERVAL, null Strict, Immutable, Always, scalar(interval_div), operator 1585 "/";
            TIME_PL_INTERVAL = 1747: time_pl_interval(TIME, INTERVAL) -> TIME, null Strict, Immutable, Always, scalar(clock_add), operator 1800 "+";
            TIME_MI_INTERVAL = 1748: time_mi_interval(TIME, INTERVAL) -> TIME, null Strict, Immutable, Always, scalar(clock_subtract), operator 1801 "-";
            TIMETZ_PL_INTERVAL = 1749: timetz_pl_interval(TIME_WITH_TIME_ZONE, INTERVAL) -> TIME_WITH_TIME_ZONE, null Strict, Immutable, Always, scalar(clock_add), operator 1802 "+";
            TIMETZ_MI_INTERVAL = 1750: timetz_mi_interval(TIME_WITH_TIME_ZONE, INTERVAL) -> TIME_WITH_TIME_ZONE, null Strict, Immutable, Always, scalar(clock_subtract), operator 1803 "-";
            INTERVAL_PL_TIME = 1848: interval_pl_time(INTERVAL, TIME) -> TIME, null Strict, Immutable, Always, scalar(clock_add), operator 1849 "+";
            TIMESTAMP_PL_INTERVAL = 2032: timestamp_pl_interval(TIMESTAMP, INTERVAL) -> TIMESTAMP, null Strict, Immutable, Always, scalar(timestamp_pl_interval), operator 2066 "+";
            TIMESTAMP_MI = 2031: timestamp_mi(TIMESTAMP, TIMESTAMP) -> INTERVAL, null Strict, Immutable, Always, scalar(timestamp_difference), operator 2067 "-";
            TIMESTAMP_MI_INTERVAL = 2033: timestamp_mi_interval(TIMESTAMP, INTERVAL) -> TIMESTAMP, null Strict, Immutable, Always, scalar(timestamp_mi_interval), operator 2068 "-";
            INTERVAL_PL_DATE = 2546: interval_pl_date(INTERVAL, DATE) -> TIMESTAMP, null Strict, Immutable, Always, scalar(interval_pl_date), operator 2551 "+";
            INTERVAL_PL_TIMETZ = 2547: interval_pl_timetz(INTERVAL, TIME_WITH_TIME_ZONE) -> TIME_WITH_TIME_ZONE, null Strict, Immutable, Always, scalar(clock_add), operator 2552 "+";
            INTERVAL_PL_TIMESTAMP = 2548: interval_pl_timestamp(INTERVAL, TIMESTAMP) -> TIMESTAMP, null Strict, Immutable, Always, scalar(interval_pl_timestamp), operator 2553 "+";
            INTERVAL_PL_TIMESTAMPTZ = 2549: interval_pl_timestamptz(INTERVAL, TIMESTAMPTZ) -> TIMESTAMPTZ, null Strict, Stable, Always, scalar(interval_pl_timestamptz), operator 2554 "+";
            INTEGER_PL_DATE = 2550: integer_pl_date(INT4, DATE) -> DATE, null Strict, Immutable, Always, scalar(integer_pl_date), operator 2555 "+";
            NUMERIC_PG_LSN = 6103: pg_lsn(NUMERIC) -> PG_LSN, null Strict, Immutable, Propagate, scalar(lsn_arithmetic);
            PG_LSN_MI = 3237: pg_lsn_mi(PG_LSN, PG_LSN) -> NUMERIC, null Strict, Immutable, Always, scalar(lsn_arithmetic), operator 3228 "-";
            JSONB_DELETE_TEXT = 3302: jsonb_delete(JSONB, TEXT) -> JSONB, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonbDeleteKey), operator 3285 "-";
            JSONB_DELETE_INT4 = 3303: jsonb_delete(JSONB, INT4) -> JSONB, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::JsonbDeleteIndex), operator 3286 "-";
            CASH_MUL_INT8 = 3344: cash_mul_int8(MONEY, INT8) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 3346 "*";
            CASH_DIV_INT8 = 3345: cash_div_int8(MONEY, INT8) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 3347 "/";
            INT8_MUL_CASH = 3399: int8_mul_cash(INT8, MONEY) -> MONEY, null Strict, Immutable, Always, scalar(cash), operator 3349 "*";
            JSONB_DELETE_TEXT_ARRAY = 3343: jsonb_delete(JSONB, TEXT_ARRAY) -> JSONB, variadic TEXT, null Strict, Immutable, Always, scalar(jsonb_delete_keys), operator 3398 "-";
            CASH_DIV_CASH = 3822: cash_div_cash(MONEY, MONEY) -> FLOAT8, null Strict, Immutable, Always, scalar(cash), operator 3825 "/";
            LOWER_RANGE = 3848: lower(ANY_RANGE) -> ANYELEMENT, null Strict, Immutable, Always, scalar(range_op);
            UPPER_RANGE = 3849: upper(ANY_RANGE) -> ANYELEMENT, null Strict, Immutable, Always, scalar(range_op);
            RANGE_EMPTY = 3850: isempty(ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op);
            RANGE_LOWER_INC = 3851: lower_inc(ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op);
            RANGE_UPPER_INC = 3852: upper_inc(ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op);
            RANGE_LOWER_INF = 3853: lower_inf(ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op);
            RANGE_UPPER_INF = 3854: upper_inf(ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op);
            MULTIRANGE_UNNEST = 1293: unnest(ANY_MULTIRANGE) -> ANY_RANGE, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::RangeRows);
            RANGE_MINUS_MULTI = 6496: range_minus_multi(ANY_RANGE, ANY_RANGE) -> ANY_RANGE, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::RangeRows);
            MULTIRANGE_MINUS_MULTI = 6495: multirange_minus_multi(ANY_MULTIRANGE, ANY_MULTIRANGE) -> ANY_MULTIRANGE, null Strict, Immutable, Always, scalar(session), implementation Implementation::Session(SessionFunction::RangeRows);
            RANGE_AGG = 4301: range_agg(ANY_RANGE) -> ANY_MULTIRANGE, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            MULTIRANGE_AGG = 6227: range_agg(ANY_MULTIRANGE) -> ANY_MULTIRANGE, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            RANGE_INTERSECT_AGG = 4450: range_intersect_agg(ANY_RANGE) -> ANY_RANGE, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            MULTIRANGE_INTERSECT_AGG = 4389: range_intersect_agg(ANY_MULTIRANGE) -> ANY_MULTIRANGE, kind Aggregate, null CalledOnNullInput, Immutable, Always, aggregate;
            RANGE_AGG_TRANSFN = 4299: range_agg_transfn(INTERNAL, ANY_RANGE) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            MULTIRANGE_AGG_TRANSFN = 6225: multirange_agg_transfn(INTERNAL, ANY_MULTIRANGE) -> INTERNAL, null CalledOnNullInput, Immutable, Always, support;
            RANGE_AGG_FINALFN = 4300: range_agg_finalfn(INTERNAL, ANY_RANGE) -> ANY_MULTIRANGE, null CalledOnNullInput, Immutable, Always, support;
            MULTIRANGE_AGG_FINALFN = 6226: multirange_agg_finalfn(INTERNAL, ANY_MULTIRANGE) -> ANY_MULTIRANGE, null CalledOnNullInput, Immutable, Always, support;
            RANGE_INTERSECT_AGG_TRANSFN = 4401: range_intersect_agg_transfn(ANY_RANGE, ANY_RANGE) -> ANY_RANGE, null Strict, Immutable, Always, support;
            MULTIRANGE_INTERSECT_AGG_TRANSFN = 4388: multirange_intersect_agg_transfn(ANY_MULTIRANGE, ANY_MULTIRANGE) -> ANY_MULTIRANGE, null Strict, Immutable, Always, support;
            RANGE_EQ = 3855: range_eq(ANY_RANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3882 Eq;
            RANGE_NE = 3856: range_ne(ANY_RANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3883 Ne;
            RANGE_OVERLAPS = 3857: range_overlaps(ANY_RANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3888 "&&";
            RANGE_CONTAINS_ELEM = 3858: range_contains_elem(ANY_RANGE, ANYELEMENT) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3889 "@>";
            RANGE_CONTAINS = 3859: range_contains(ANY_RANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3890 "@>";
            ELEM_CONTAINED_BY_RANGE = 3860: elem_contained_by_range(ANYELEMENT, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3891 "<@";
            RANGE_CONTAINED_BY = 3861: range_contained_by(ANY_RANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3892 "<@";
            RANGE_ADJACENT = 3862: range_adjacent(ANY_RANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3897 "-|-";
            RANGE_BEFORE = 3863: range_before(ANY_RANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3893 "<<";
            RANGE_AFTER = 3864: range_after(ANY_RANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3894 ">>";
            RANGE_OVERLEFT = 3865: range_overleft(ANY_RANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3895 "&<";
            RANGE_OVERRIGHT = 3866: range_overright(ANY_RANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3896 "&>";
            RANGE_UNION = 3867: range_union(ANY_RANGE, ANY_RANGE) -> ANY_RANGE, null Strict, Immutable, Propagate, scalar(range_op), operator 3898 "+";
            RANGE_INTERSECT = 3868: range_intersect(ANY_RANGE, ANY_RANGE) -> ANY_RANGE, null Strict, Immutable, Propagate, scalar(range_op), operator 3900 "*";
            RANGE_MINUS = 3869: range_minus(ANY_RANGE, ANY_RANGE) -> ANY_RANGE, null Strict, Immutable, Propagate, scalar(range_op), operator 3899 "-";
            RANGE_CMP = 3870: range_cmp(ANY_RANGE, ANY_RANGE) -> INT4, null Strict, Immutable, Propagate, scalar(range_op);
            RANGE_LT = 3871: range_lt(ANY_RANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3884 Lt;
            RANGE_LE = 3872: range_le(ANY_RANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3885 Le;
            RANGE_GE = 3873: range_ge(ANY_RANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3886 Ge;
            RANGE_GT = 3874: range_gt(ANY_RANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3887 Gt;
            RANGE_MERGE = 4057: range_merge(ANY_RANGE, ANY_RANGE) -> ANY_RANGE, null Strict, Immutable, Propagate, scalar(range_op);
            RANGE_MERGE_FROM_MULTIRANGE = 4228: range_merge(ANY_MULTIRANGE) -> ANY_RANGE, null Strict, Immutable, Propagate, scalar(range_op);
            LOWER_MULTIRANGE = 4235: lower(ANY_MULTIRANGE) -> ANYELEMENT, null Strict, Immutable, Always, scalar(range_op);
            UPPER_MULTIRANGE = 4236: upper(ANY_MULTIRANGE) -> ANYELEMENT, null Strict, Immutable, Always, scalar(range_op);
            MULTIRANGE_EMPTY = 4237: isempty(ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op);
            MULTIRANGE_LOWER_INC = 4238: lower_inc(ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op);
            MULTIRANGE_UPPER_INC = 4239: upper_inc(ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op);
            MULTIRANGE_LOWER_INF = 4240: lower_inf(ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op);
            MULTIRANGE_UPPER_INF = 4241: upper_inf(ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op);
            MULTIRANGE_EQ = 4244: multirange_eq(ANY_MULTIRANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2860 Eq;
            MULTIRANGE_NE = 4245: multirange_ne(ANY_MULTIRANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2861 Ne;
            RANGE_OVERLAPS_MULTIRANGE = 4246: range_overlaps_multirange(ANY_RANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2866 "&&";
            MULTIRANGE_OVERLAPS_RANGE = 4247: multirange_overlaps_range(ANY_MULTIRANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2867 "&&";
            MULTIRANGE_OVERLAPS_MULTIRANGE = 4248: multirange_overlaps_multirange(ANY_MULTIRANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2868 "&&";
            MULTIRANGE_CONTAINS_ELEM = 4249: multirange_contains_elem(ANY_MULTIRANGE, ANYELEMENT) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2869 "@>";
            MULTIRANGE_CONTAINS_RANGE = 4250: multirange_contains_range(ANY_MULTIRANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2870 "@>";
            MULTIRANGE_CONTAINS_MULTIRANGE = 4251: multirange_contains_multirange(ANY_MULTIRANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2871 "@>";
            ELEM_CONTAINED_BY_MULTIRANGE = 4252: elem_contained_by_multirange(ANYELEMENT, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2872 "<@";
            RANGE_CONTAINED_BY_MULTIRANGE = 4253: range_contained_by_multirange(ANY_RANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2873 "<@";
            MULTIRANGE_CONTAINED_BY_MULTIRANGE = 4254: multirange_contained_by_multirange(ANY_MULTIRANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2874 "<@";
            RANGE_ADJACENT_MULTIRANGE = 4255: range_adjacent_multirange(ANY_RANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 4179 "-|-";
            MULTIRANGE_ADJACENT_MULTIRANGE = 4256: multirange_adjacent_multirange(ANY_MULTIRANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 4198 "-|-";
            MULTIRANGE_ADJACENT_RANGE = 4257: multirange_adjacent_range(ANY_MULTIRANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 4180 "-|-";
            RANGE_BEFORE_MULTIRANGE = 4258: range_before_multirange(ANY_RANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 4395 "<<";
            MULTIRANGE_BEFORE_RANGE = 4259: multirange_before_range(ANY_MULTIRANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 4396 "<<";
            MULTIRANGE_BEFORE_MULTIRANGE = 4260: multirange_before_multirange(ANY_MULTIRANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 4397 "<<";
            RANGE_AFTER_MULTIRANGE = 4261: range_after_multirange(ANY_RANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 4398 ">>";
            MULTIRANGE_AFTER_RANGE = 4262: multirange_after_range(ANY_MULTIRANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 4399 ">>";
            MULTIRANGE_AFTER_MULTIRANGE = 4263: multirange_after_multirange(ANY_MULTIRANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 4400 ">>";
            RANGE_OVERLEFT_MULTIRANGE = 4264: range_overleft_multirange(ANY_RANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2875 "&<";
            MULTIRANGE_OVERLEFT_RANGE = 4265: multirange_overleft_range(ANY_MULTIRANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2876 "&<";
            MULTIRANGE_OVERLEFT_MULTIRANGE = 4266: multirange_overleft_multirange(ANY_MULTIRANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2877 "&<";
            RANGE_OVERRIGHT_MULTIRANGE = 4267: range_overright_multirange(ANY_RANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 3585 "&>";
            MULTIRANGE_OVERRIGHT_RANGE = 4268: multirange_overright_range(ANY_MULTIRANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 4035 "&>";
            MULTIRANGE_OVERRIGHT_MULTIRANGE = 4269: multirange_overright_multirange(ANY_MULTIRANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 4142 "&>";
            MULTIRANGE_UNION = 4270: multirange_union(ANY_MULTIRANGE, ANY_MULTIRANGE) -> ANY_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op), operator 4392 "+";
            MULTIRANGE_MINUS = 4271: multirange_minus(ANY_MULTIRANGE, ANY_MULTIRANGE) -> ANY_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op), operator 4393 "-";
            MULTIRANGE_INTERSECT = 4272: multirange_intersect(ANY_MULTIRANGE, ANY_MULTIRANGE) -> ANY_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op), operator 4394 "*";
            MULTIRANGE_CMP = 4273: multirange_cmp(ANY_MULTIRANGE, ANY_MULTIRANGE) -> INT4, null Strict, Immutable, Propagate, scalar(range_op);
            MULTIRANGE_LT = 4274: multirange_lt(ANY_MULTIRANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2862 Lt;
            MULTIRANGE_LE = 4275: multirange_le(ANY_MULTIRANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2863 Le;
            MULTIRANGE_GE = 4276: multirange_ge(ANY_MULTIRANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2864 Ge;
            MULTIRANGE_GT = 4277: multirange_gt(ANY_MULTIRANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 2865 Gt;
            INT4_MULTIRANGE_0 = 4280: int4multirange() -> INT4_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op);
            INT4_MULTIRANGE_1 = 4281: int4multirange(INT4_RANGE) -> INT4_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op);
            INT4_MULTIRANGE_2 = 4282: int4multirange(INT4_RANGE_ARRAY) -> INT4_MULTIRANGE, variadic INT4_RANGE, null Strict, Immutable, Propagate, scalar(range_op);
            NUM_MULTIRANGE_0 = 4283: nummultirange() -> NUM_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op);
            NUM_MULTIRANGE_1 = 4284: nummultirange(NUM_RANGE) -> NUM_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op);
            NUM_MULTIRANGE_2 = 4285: nummultirange(NUM_RANGE_ARRAY) -> NUM_MULTIRANGE, variadic NUM_RANGE, null Strict, Immutable, Propagate, scalar(range_op);
            TS_MULTIRANGE_0 = 4286: tsmultirange() -> TS_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op);
            TS_MULTIRANGE_1 = 4287: tsmultirange(TS_RANGE) -> TS_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op);
            TS_MULTIRANGE_2 = 4288: tsmultirange(TS_RANGE_ARRAY) -> TS_MULTIRANGE, variadic TS_RANGE, null Strict, Immutable, Propagate, scalar(range_op);
            TSTZ_MULTIRANGE_0 = 4289: tstzmultirange() -> TSTZ_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op);
            TSTZ_MULTIRANGE_1 = 4290: tstzmultirange(TSTZ_RANGE) -> TSTZ_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op);
            TSTZ_MULTIRANGE_2 = 4291: tstzmultirange(TSTZ_RANGE_ARRAY) -> TSTZ_MULTIRANGE, variadic TSTZ_RANGE, null Strict, Immutable, Propagate, scalar(range_op);
            DATE_MULTIRANGE_0 = 4292: datemultirange() -> DATE_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op);
            DATE_MULTIRANGE_1 = 4293: datemultirange(DATE_RANGE) -> DATE_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op);
            DATE_MULTIRANGE_2 = 4294: datemultirange(DATE_RANGE_ARRAY) -> DATE_MULTIRANGE, variadic DATE_RANGE, null Strict, Immutable, Propagate, scalar(range_op);
            INT8_MULTIRANGE_0 = 4295: int8multirange() -> INT8_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op);
            INT8_MULTIRANGE_1 = 4296: int8multirange(INT8_RANGE) -> INT8_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op);
            INT8_MULTIRANGE_2 = 4297: int8multirange(INT8_RANGE_ARRAY) -> INT8_MULTIRANGE, variadic INT8_RANGE, null Strict, Immutable, Propagate, scalar(range_op);
            MULTIRANGE_FROM_RANGE = 4298: multirange(ANY_RANGE) -> ANY_MULTIRANGE, null Strict, Immutable, Propagate, scalar(range_op);
            RANGE_CONTAINS_MULTIRANGE = 4541: range_contains_multirange(ANY_RANGE, ANY_MULTIRANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 4539 "@>";
            MULTIRANGE_CONTAINED_BY_RANGE = 4542: multirange_contained_by_range(ANY_MULTIRANGE, ANY_RANGE) -> BOOL, null Strict, Immutable, Propagate, scalar(range_op), operator 4540 "<@";
            PG_LSN_PLI = 5022: pg_lsn_pli(PG_LSN, NUMERIC) -> PG_LSN, null Strict, Immutable, Always, scalar(lsn_arithmetic), operator 5025 "+";
            NUMERIC_PL_PG_LSN = 5023: numeric_pl_pg_lsn(NUMERIC, PG_LSN) -> PG_LSN, null Strict, Immutable, Always, scalar(lsn_arithmetic), operator 5026 "+";
            PG_LSN_MII = 5024: pg_lsn_mii(PG_LSN, NUMERIC) -> PG_LSN, null Strict, Immutable, Always, scalar(lsn_arithmetic), operator 5027 "-";
        }
    };
}

builtin_procedures!(procedures);


/// JSON aggregate variants share a transition state, with independent
/// choices for SQL NULL suppression and duplicate object keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JsonAggregate {
    pub binary: bool,
    pub object: bool,
    pub strict: bool,
    pub unique: bool,
}

pub fn json_aggregate(oid: Oid) -> Option<JsonAggregate> {
    Some(match oid {
        JSON_AGG => JsonAggregate { binary: false, object: false, strict: false, unique: false },
        JSON_AGG_STRICT => JsonAggregate { binary: false, object: false, strict: true, unique: false },
        JSON_OBJECT_AGG => JsonAggregate { binary: false, object: true, strict: false, unique: false },
        JSON_OBJECT_AGG_STRICT => JsonAggregate { binary: false, object: true, strict: true, unique: false },
        JSON_OBJECT_AGG_UNIQUE => JsonAggregate { binary: false, object: true, strict: false, unique: true },
        JSON_OBJECT_AGG_UNIQUE_STRICT => JsonAggregate { binary: false, object: true, strict: true, unique: true },
        JSONB_AGG => JsonAggregate { binary: true, object: false, strict: false, unique: false },
        JSONB_AGG_STRICT => JsonAggregate { binary: true, object: false, strict: true, unique: false },
        JSONB_OBJECT_AGG => JsonAggregate { binary: true, object: true, strict: false, unique: false },
        JSONB_OBJECT_AGG_STRICT => JsonAggregate { binary: true, object: true, strict: true, unique: false },
        JSONB_OBJECT_AGG_UNIQUE => JsonAggregate { binary: true, object: true, strict: false, unique: true },
        JSONB_OBJECT_AGG_UNIQUE_STRICT => JsonAggregate { binary: true, object: true, strict: true, unique: true },
        _ => return None,
    })
}

/// Return the order selected by a minimum or maximum transition function.
pub const fn extremum(transition: Oid) -> Option<bool> {
    match transition {
        RECORD_SMALLER | ARRAY_SMALLER | ENUM_SMALLER | INT2SMALLER | INT4SMALLER | INT8SMALLER | FLOAT4SMALLER
        | FLOAT8SMALLER | NUMERIC_SMALLER | TEXT_SMALLER | BPCHAR_SMALLER
        | OIDSMALLER | DATE_SMALLER | TIMESTAMP_SMALLER | TIMESTAMPTZ_SMALLER
        | CASHSMALLER | PG_LSN_SMALLER | XID8_SMALLER | OID8_SMALLER | TIDSMALLER | BYTEA_SMALLER => Some(false),
        RECORD_LARGER | ARRAY_LARGER | ENUM_LARGER | INT2LARGER | INT4LARGER | INT8LARGER | FLOAT4LARGER
        | FLOAT8LARGER | NUMERIC_LARGER | TEXT_LARGER | BPCHAR_LARGER
        | OIDLARGER | DATE_LARGER | TIMESTAMP_LARGER | TIMESTAMPTZ_LARGER
        | CASHLARGER | PG_LSN_LARGER | XID8_LARGER | OID8_LARGER | TIDLARGER | BYTEA_LARGER => Some(true),
        _ => None,
    }
}


/// Direct arguments are evaluated once for the group. Ordered arguments
/// are evaluated once per accepted row and are stored as sort keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderedSet {
    PercentileDisc,
    PercentileCont,
    Mode,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
}

impl OrderedSet {
    pub fn hypothetical(self) -> bool {
        matches!(self, Self::Rank | Self::DenseRank | Self::PercentRank | Self::CumeDist)
    }
}

const ORDERED_FINALS: &[(Oid, Oid)] = &[
    (PERCENTILE_DISC, PERCENTILE_DISC_FINAL),
    (PERCENTILE_CONT_FLOAT8, PERCENTILE_CONT_FLOAT8_FINAL),
    (PERCENTILE_CONT_INTERVAL, PERCENTILE_CONT_INTERVAL_FINAL),
    (PERCENTILE_DISC_MULTI, PERCENTILE_DISC_MULTI_FINAL),
    (PERCENTILE_CONT_FLOAT8_MULTI, PERCENTILE_CONT_FLOAT8_MULTI_FINAL),
    (PERCENTILE_CONT_INTERVAL_MULTI, PERCENTILE_CONT_INTERVAL_MULTI_FINAL),
    (MODE, MODE_FINAL),
    (HYPOTHETICAL_RANK, RANK_FINAL),
    (HYPOTHETICAL_PERCENT_RANK, PERCENT_RANK_FINAL),
    (HYPOTHETICAL_CUME_DIST, CUME_DIST_FINAL),
    (HYPOTHETICAL_DENSE_RANK, DENSE_RANK_FINAL),
];

pub fn ordered_final(oid: Oid) -> Option<Oid> {
    ORDERED_FINALS.iter().find(|(agg, _)| *agg == oid).map(|(_, f)| *f)
}

/// The final function identifies the layout of the INTERNAL transition state.
pub fn ordered_kernel(final_fn: Oid) -> Option<Oid> {
    ORDERED_FINALS.iter().find(|(_, f)| *f == final_fn).map(|(agg, _)| *agg)
}

pub fn ordered_set(oid: Oid) -> Option<OrderedSet> {
    Some(match oid {
        PERCENTILE_DISC | PERCENTILE_DISC_MULTI => OrderedSet::PercentileDisc,
        PERCENTILE_CONT_FLOAT8 | PERCENTILE_CONT_INTERVAL
        | PERCENTILE_CONT_FLOAT8_MULTI | PERCENTILE_CONT_INTERVAL_MULTI => OrderedSet::PercentileCont,
        MODE => OrderedSet::Mode,
        HYPOTHETICAL_RANK => OrderedSet::Rank,
        HYPOTHETICAL_DENSE_RANK => OrderedSet::DenseRank,
        HYPOTHETICAL_PERCENT_RANK => OrderedSet::PercentRank,
        HYPOTHETICAL_CUME_DIST => OrderedSet::CumeDist,
        _ => return None,
    })
}
