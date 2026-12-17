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

//! Resolved calls and the contracts between binding, planning and execution.

use super::{builtins::{procedure, CASTS}, Comparison, Oid};

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum Coercion {
    Implicit,
    Assignment,
    Explicit,
}

/// Rebuilt from visible pg_aggregate and pg_proc entries during planning.
/// State layout and executable support are checked by sql-function.
#[derive(Debug)]
pub struct AggregateDefinition {
    pub transition: Oid,
    pub transition_strict: bool,
    pub final_function: Oid,
    pub state_type: Oid,
    pub result_type: Oid,
    /// pg_aggregate.agginitval, in the input format of state_type.
    pub initial_value: Option<String>,
}

/// A selected pg_cast edge. Zero castfunc denotes a binary coercion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Cast {
    pub oid: Oid,
    pub source: Oid,
    pub target: Oid,
    pub context: Coercion,
    pub function: Oid,
}

impl Cast {
    pub fn method(&self) -> &'static str {
        match (self.source, self.target) {
            (Oid::JSON, Oid::JSONB) | (Oid::JSONB, Oid::JSON) => "i",
            _ if self.function == Oid::INVALID => "b",
            _ => "f",
        }
    }
}

macro_rules! casts {
    ($($oid:literal: $from:ident => $to:ident, $context:ident, $proc:literal;)+) => {
        pub const CASTS: &[Cast] = &[$(Cast {
            oid: Oid($oid), source: Oid::$from, target: Oid::$to,
            context: Coercion::$context, function: Oid($proc),
        },)+];
    }
}

casts! {
    10000: INT8 => INT2, Assignment, 714;
    10214: JSON => JSONB, Assignment, 0;
    10215: JSONB => JSON, Assignment, 0;
    10001: INT8 => INT4, Assignment, 480;
    10002: INT8 => FLOAT4, Implicit, 652;
    10003: INT8 => FLOAT8, Implicit, 482;
    10004: INT8 => NUMERIC, Implicit, 1781;
    10005: INT2 => INT8, Implicit, 754;
    10006: INT2 => INT4, Implicit, 313;
    10007: INT2 => FLOAT4, Implicit, 236;
    10008: INT2 => FLOAT8, Implicit, 235;
    10009: INT2 => NUMERIC, Implicit, 1782;
    10010: INT4 => INT8, Implicit, 481;
    10011: INT4 => INT2, Assignment, 314;
    10012: INT4 => FLOAT4, Implicit, 318;
    10013: INT4 => FLOAT8, Implicit, 316;
    10014: INT4 => NUMERIC, Implicit, 1740;
    10015: FLOAT4 => INT8, Assignment, 653;
    10016: FLOAT4 => INT2, Assignment, 238;
    10017: FLOAT4 => INT4, Assignment, 319;
    10018: FLOAT4 => FLOAT8, Implicit, 311;
    10019: FLOAT4 => NUMERIC, Assignment, 1742;
    10020: FLOAT8 => INT8, Assignment, 483;
    10021: FLOAT8 => INT2, Assignment, 237;
    10022: FLOAT8 => INT4, Assignment, 317;
    10023: FLOAT8 => FLOAT4, Assignment, 312;
    10024: FLOAT8 => NUMERIC, Assignment, 1743;
    10025: NUMERIC => INT8, Assignment, 1779;
    10026: NUMERIC => INT2, Assignment, 1783;
    10027: NUMERIC => INT4, Assignment, 1744;
    10028: NUMERIC => FLOAT4, Implicit, 1745;
    10029: NUMERIC => FLOAT8, Implicit, 1746;
    10032: INT4 => MONEY, Assignment, 3811;
    10033: INT8 => MONEY, Assignment, 3812;
    10034: INT4 => BOOL, Explicit, 2557;
    10035: BOOL => INT4, Explicit, 2558;
    10036: XID8 => XID, Explicit, 5071;
    10037: INT8 => OID, Implicit, 1287;
    10038: INT2 => OID, Implicit, 313;
    10039: INT4 => OID, Implicit, 0;
    10040: OID => INT8, Assignment, 1288;
    10041: OID => INT4, Assignment, 0;
    10042: OID => REGPROC, Implicit, 0;
    10043: REGPROC => OID, Implicit, 0;
    10044: INT8 => REGPROC, Implicit, 1287;
    10045: INT2 => REGPROC, Implicit, 313;
    10046: INT4 => REGPROC, Implicit, 0;
    10047: REGPROC => INT8, Assignment, 1288;
    10048: REGPROC => INT4, Assignment, 0;
    10074: OID => REGCLASS, Implicit, 0;
    10075: REGCLASS => OID, Implicit, 0;
    10076: INT8 => REGCLASS, Implicit, 1287;
    10077: INT2 => REGCLASS, Implicit, 313;
    10078: INT4 => REGCLASS, Implicit, 0;
    10079: REGCLASS => INT8, Assignment, 1288;
    10080: REGCLASS => INT4, Assignment, 0;
    10118: OID => REGNAMESPACE, Implicit, 0;
    10119: REGNAMESPACE => OID, Implicit, 0;
    10120: INT8 => REGNAMESPACE, Implicit, 1287;
    10121: INT2 => REGNAMESPACE, Implicit, 313;
    10122: INT4 => REGNAMESPACE, Implicit, 0;
    10123: REGNAMESPACE => INT8, Assignment, 1288;
    10124: REGNAMESPACE => INT4, Assignment, 0;
    10088: OID => REGTYPE, Implicit, 0;
    10089: REGTYPE => OID, Implicit, 0;
    10090: INT8 => REGTYPE, Implicit, 1287;
    10091: INT2 => REGTYPE, Implicit, 313;
    10092: INT4 => REGTYPE, Implicit, 0;
    10093: REGTYPE => INT8, Assignment, 1288;
    10094: REGTYPE => INT4, Assignment, 0;
    10109: TEXT => REGCLASS, Implicit, 1079;
    10110: VARCHAR => REGCLASS, Implicit, 1079;
    10137: TEXT => BPCHAR, Implicit, 0;
    10138: TEXT => VARCHAR, Implicit, 0;
    10139: BPCHAR => TEXT, Implicit, 401;
    10140: BPCHAR => VARCHAR, Implicit, 401;
    10141: VARCHAR => TEXT, Implicit, 0;
    10142: VARCHAR => BPCHAR, Implicit, 0;
    10143: CHAR => TEXT, Implicit, 946;
    10144: CHAR => BPCHAR, Assignment, 860;
    10145: CHAR => VARCHAR, Assignment, 946;
    10146: NAME => TEXT, Implicit, 406;
    10147: NAME => BPCHAR, Assignment, 408;
    10148: NAME => VARCHAR, Assignment, 1401;
    10149: TEXT => CHAR, Assignment, 944;
    10150: BPCHAR => CHAR, Assignment, 944;
    10151: VARCHAR => CHAR, Assignment, 944;
    10152: TEXT => NAME, Implicit, 407;
    10153: BPCHAR => NAME, Implicit, 409;
    10154: VARCHAR => NAME, Implicit, 1400;
    10155: INT2 => BYTEA, Explicit, 6367;
    10156: INT4 => BYTEA, Explicit, 6368;
    10157: INT8 => BYTEA, Explicit, 6369;
    10158: BYTEA => INT2, Explicit, 6370;
    10159: BYTEA => INT4, Explicit, 6371;
    10160: BYTEA => INT8, Explicit, 6372;
    10163: CHAR => INT4, Explicit, 77;
    10164: INT4 => CHAR, Explicit, 78;
    10174: DATE => TIMESTAMP, Implicit, 2024;
    10175: DATE => TIMESTAMPTZ, Implicit, 1174;
    10176: TIMESTAMP => DATE, Assignment, 2029;
    10178: TIMESTAMP => TIMESTAMPTZ, Implicit, 2028;
    10179: TIMESTAMPTZ => DATE, Assignment, 1178;
    10181: TIMESTAMPTZ => TIMESTAMP, Assignment, 2027;
    10208: REGPROC => REGPROCEDURE, Implicit, 0;
    10209: REGPROCEDURE => REGPROC, Implicit, 0;
    10200: OID => REGPROCEDURE, Implicit, 0;
    10201: REGPROCEDURE => OID, Implicit, 0;
    10202: INT4 => REGPROCEDURE, Implicit, 0;
    10203: REGPROCEDURE => INT4, Assignment, 0;
    10204: OID => REGOPERATOR, Implicit, 0;
    10205: REGOPERATOR => OID, Implicit, 0;
    10206: INT4 => REGOPERATOR, Implicit, 0;
    10207: REGOPERATOR => INT4, Assignment, 0;
    10211: BOOL => TEXT, Assignment, 2971;
    10216: BOOL => VARCHAR, Assignment, 2971;
    10221: BOOL => BPCHAR, Assignment, 2971;
    10224: BPCHAR => BPCHAR, Implicit, 668;
    10225: VARCHAR => VARCHAR, Implicit, 669;
    10233: NUMERIC => NUMERIC, Implicit, 1703;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Arithmetic {
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
}

impl Arithmetic {
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Subtract => "-",
            Self::Multiply => "*",
            Self::Divide => "/",
            Self::Modulo => "%",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NullBehavior {
    Strict,
    CalledOnNullInput,
}

impl NullBehavior {
    pub fn is_strict(self) -> bool {
        self == Self::Strict
    }
}

/// Resolved at bind time, evaluated against the executing session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionFunction {
    ObjectName(Oid),
    ObjectId(Oid),
    ToRegclass,
    ToRegnamespace,
    ToRegrole,
    PartitionRoot,
    RelationIsUpdatable,
    ColumnIsUpdatable,
    PartitionKey,
    PartitionConstraint,
    GenerateSeries,
    AvailableExtensions,
    Unnest(Oid),
    ArrayPosition(Oid),
    JsonbArrayElements,
    JsonbEach,
    JsonbEachText,
    JsonbObjectKeys,
    CurrentSchemas,
    Block { oid: Oid, strict: bool, returns_set: bool },
    ToJson(Option<Oid>),
    ToJsonb(Option<Oid>),
    JsonKey(Oid),
    JsonBuildObject,
    JsonBuildArray,
    TrimBoth,
    TrimLeft,
    TrimRight,
    StartsWith,
    Strpos,
    SplitPart,
    StringToArray,
    Left,
    Right,
    Repeat,
    Lpad,
    Rpad,
    RegexpReplace,
    Replace,
    PartitionTree,
    PartitionAncestors,
    Publishable,
    StatisticsDefinition,
    StatisticsExpressions,
    StatisticsColumns,
    Version,
    Database,
    User,
    SessionUser,
    UserById,
    TableVisible,
    FunctionVisible,
    FunctionResult,
    FunctionArguments,
    RuleDefinition,
    ObjectDescription,
    ColumnDescription,
    TableSize,
    RelationFilenode,
    FilenodeRelation,
    SizePretty,
    EncodingName,
    TypeVisible,
    CatalogVisible(Oid),
    SharedDescription,
    DatabaseEncoding,
    EncodingId,
    TablespaceLocation,
    TablespaceSize,
    TablespaceSizeByName,
    DatabaseSize,
    DatabaseSizeByOid,
    DatabasePrivilege,
    SchemaPrivilege,
    FunctionPrivilege,
    TypePrivilege,
    TablePrivilege,
    ColumnPrivilege,
    AnyColumnPrivilege,
    ObjectAcl,
    SequencePrivilege,
    SequenceParameters,
    SequenceData,
    CurrentWalLsn,
    SequenceLastValue,
    HasRole,
    ConcatWs,
    TypeOutput(Oid),
    Format,
    FunctionDefinition,
    QuoteLiteral,
    QuoteLiteralAny,
    OptionsToTable,
    FormatType,
    IndexDef,
    ConstraintDef,
    TriggerDef,
    ExpressionDef,
    CurrentSchema,
    CurrentXactId,
    CurrentSnapshot,
    SnapshotXmin,
    SnapshotXmax,
    VisibleInSnapshot,
    CurrentValue,
    SetValue,
    LastValue,
    EnumInput(Oid),
    DomainInput(Oid),
    RecordInput(Oid),
    BackendPid,
    // For keyed advisory functions the flag selects shared mode.
    AdvisoryLock(bool),
    TryAdvisoryLock(bool),
    AdvisoryXactLock(bool),
    TryAdvisoryXactLock(bool),
    AdvisoryUnlock(bool),
    AdvisoryUnlockAll,
    CurrentSetting,
    SetConfig,
    BlockingPids,
    IsBlocked,
    MakeInterval,
    JsonbSet,
    JsonbDeleteKey,
}

impl Implementation {
    pub fn is_aggregate(self) -> bool {
        matches!(self, Self::ArrayAgg | Self::JsonbAgg | Self::JsonbObjectAgg | Self::StringAgg
            | Self::BoolAnd | Self::BoolOr | Self::Every)
    }

    pub fn strict(self) -> bool {
        if self.is_aggregate() { return false; }
        match self {
            Self::ArrayConcat | Self::ArrayPush { .. } | Self::TypeOf | Self::TypeOfValue(_) => false,
            Self::Session(function) => function.strict(),
            _ => true,
        }
    }

    pub fn volatility(self) -> Volatility {
        match self {
            Self::Session(function) => function.volatility(),
            Self::ConvertTo | Self::TimestampShift { zoned: true, .. } | Self::DateTruncZoned | Self::ExtractZoned | Self::JsonbAgg => Volatility::Stable,
            Self::ReferentialTrigger | Self::Sleep | Self::ClockTimestamp | Self::RandomUuid | Self::Random | Self::NextValue => Volatility::Volatile,
            Self::FormatInteger | Self::IntegerToMoney | Self::ConcatWithCast | Self::RelationOid | Self::SerialSequence | Self::ViewDefinition | Self::ArrayToString | Self::TypeOf | Self::TypeOfValue(_) => Volatility::Stable,
            _ => Volatility::Immutable,
        }
    }
}

impl SessionFunction {
    /// Number of fixed arguments before the variadic values.
    pub fn variadic_start(self) -> Option<usize> {
        match self {
            Self::Format | Self::ConcatWs => Some(1),
            _ => None,
        }
    }

    /// OUT columns of functions, independently of whether they return a set.
    pub fn output_fields(self) -> &'static [(&'static str, Oid)] {
        match self {
            Self::JsonbArrayElements => &[("value", Oid::JSONB)],
            Self::JsonbEach => &[("key", Oid::TEXT), ("value", Oid::JSONB)],
            Self::JsonbEachText => &[("key", Oid::TEXT), ("value", Oid::TEXT)],
            Self::OptionsToTable => &[("option_name", Oid::TEXT), ("option_value", Oid::TEXT)],
            Self::SequenceData => &[
                ("last_value", Oid::INT8), ("is_called", Oid::BOOL), ("page_lsn", Oid::PG_LSN),
            ],
            Self::SequenceParameters => &[
                ("start_value", Oid::INT8), ("minimum_value", Oid::INT8),
                ("maximum_value", Oid::INT8), ("increment", Oid::INT8),
                ("cycle_option", Oid::BOOL), ("cache_size", Oid::INT8), ("data_type", Oid::OID),
            ],
            Self::PartitionTree => &[
                ("relid", Oid::REGCLASS), ("parentrelid", Oid::REGCLASS),
                ("isleaf", Oid::BOOL), ("level", Oid::INT4),
            ],
            Self::PartitionAncestors => &[("relid", Oid::REGCLASS)],
            Self::AvailableExtensions => &[("name", Oid::NAME), ("default_version", Oid::TEXT),
                ("comment", Oid::TEXT)],
            _ => &[],
        }
    }

    pub fn returns_set(self) -> bool {
        matches!(self, Self::Block { returns_set: true, .. } | Self::OptionsToTable | Self::PartitionTree | Self::PartitionAncestors | Self::GenerateSeries | Self::Unnest(_) | Self::JsonbArrayElements | Self::JsonbEach | Self::JsonbEachText | Self::JsonbObjectKeys | Self::AvailableExtensions)
    }

    pub fn strict(self) -> bool {
        !matches!(self, Self::ArrayPosition(_) | Self::StringToArray | Self::JsonBuildObject | Self::JsonBuildArray | Self::RemoveTextElement | Self::ConcatWs | Self::Format | Self::SetConfig | Self::FormatType | Self::Block { strict: false, .. })
    }

    pub fn volatility(self) -> Volatility {
        match self {
            Self::SnapshotXmin | Self::SnapshotXmax | Self::VisibleInSnapshot | Self::GenerateSeries | Self::Unnest(_) | Self::ArrayPosition(_) | Self::JsonbArrayElements | Self::JsonbEach | Self::JsonbEachText | Self::JsonbObjectKeys | Self::TrimLeft | Self::TrimRight | Self::TrimBoth | Self::StartsWith | Self::Strpos | Self::SplitPart | Self::StringToArray | Self::Left | Self::Right | Self::Repeat | Self::Lpad | Self::Rpad | Self::RegexpReplace | Self::Replace | Self::PartitionRoot | Self::SizePretty | Self::MakeInterval | Self::JsonbSet | Self::JsonbDeleteKey => Volatility::Immutable,
            Self::AdvisoryLock(_) | Self::TryAdvisoryLock(_) | Self::AdvisoryXactLock(_)
            | Self::TryAdvisoryXactLock(_) | Self::AdvisoryUnlock(_) | Self::AdvisoryUnlockAll
            | Self::SequenceLastValue | Self::CurrentValue | Self::SetValue | Self::LastValue | Self::Block { .. } | Self::PartitionAncestors | Self::SetConfig | Self::BlockingPids | Self::IsBlocked | Self::TableSize => Volatility::Volatile,
            _ => Volatility::Stable,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArrayPredicate {
    Overlap,
    Contains,
    ContainedBy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Implementation {
    /// An ordinary OID-resolved call requiring no additional binding information.
    Builtin,
    ReferentialTrigger,
    ArrayConcat,
    ArrayPush { prepend: bool },
    Cardinality,
    ArrayPredicate(ArrayPredicate),
    JsonTypeOf,
    JsonArrayLength,
    ColumnSize,
    StoredColumnSize,
    ConvertTo,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
    Encode,
    Decode,
    GetByte,
    BitOr,
    ShiftLeft(Oid),
    Md5,
    HashText,
    HashTextExtended,
    JsonbConcat,
    JsonbExists,
    JsonbContains,
    JsonbContained,
    JsonbStripNulls,
    JsonField { subscript: Oid, text: bool, jsonb: bool },
    ArrayToString,
    ArrayUpper,
    ArrayLength,
    ArrayAgg,
    JsonbAgg,
    JsonbObjectAgg,
    StringAgg,
    NullIf(super::Comparison),
    Concat,
    ConcatWithCast,
    NextValue,
    SerialSequence,
    Sleep,
    ClockTimestamp,
    RandomUuid,
    Random,
    ViewDefinition,
    Regex { insensitive: bool, negate: bool },
    Session(SessionFunction),
    TypeOf,
    TypeOfValue(Oid),
    Identity,
    Negate,
    Compare(super::Comparison),
    Arithmetic(Arithmetic),
    DateTrunc,
    DateTruncZoned,
    TimezoneLocal,
    TimezoneUtc,
    Power,
    IntervalScale { reversed: bool, divide: bool },
    TimestampDifference,
    Extract,
    ExtractZoned,
    DateShift { subtract: bool, reversed: bool },
    TimestampShift { zoned: bool, subtract: bool, reversed: bool },
    Round,
    Trunc,
    Ceil,
    Floor,
    Sign,
    Abs,
    Length,
    Substring,
    Octets,
    QuoteIdent,
    Lower,
    Upper,
    Convert,
    BoolAnd,
    BoolOr,
    Every,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Volatility {
    #[default]
    Immutable,
    Stable,
    Volatile,
}

/// A result guarantee is independent of whether SQL NULL arguments cause
/// the function body to be skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultNullability {
    Never,
    Propagate,
    Always,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultCollation {
    FromArguments,
    Default,
}

/// PostgreSQL routine categories. Only expression-callable kinds have kernels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ProcedureKind {
    Function,
    Aggregate,
    Window,
    Procedure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Routine {
    pub name: &'static str,
    pub implementation: Implementation,
    pub kind: ProcedureKind,
    /// pg_proc.provariadic, or zero for a fixed-arity signature.
    pub variadic: Oid,
    /// Set by operator lookup, absent for a direct call to the same procedure.
    pub operator: Option<Oid>,
    pub oid: Oid,
    pub args: &'static [Oid],
    pub result: Oid,
    /// Declarations without a kernel still participate in overload resolution.
    pub executable: bool,
    pub null_behavior: NullBehavior,
    pub volatility: Volatility,
    pub nullability: ResultNullability,
    pub collation: ResultCollation,
    pub comparison: Option<Comparison>,
}

impl Routine {
    pub fn variadic_any(self) -> bool {
        self.args.last() == Some(&Oid::ANY) && matches!(self.implementation,
            Implementation::Session(SessionFunction::JsonBuildObject | SessionFunction::JsonBuildArray | SessionFunction::ConcatWs))
    }

    pub fn parameter(self, index: usize) -> Oid {
        if index >= self.args.len() && self.variadic_any() { Oid::ANY } else { self.args[index] }
    }
}

impl From<&'static super::Operator> for Routine {
    fn from(op: &'static super::Operator) -> Self {
        Self {
            operator: None,
            oid: op.proc_oid,
            name: op.function,
            args: &op.operands,
            result: Oid::BOOL,
            implementation: Implementation::Compare(op.operation),
        }
    }
}

/// SQL-callable declarations, including unimplemented overloads. Internal
/// support signatures are reached through pg_aggregate instead.
pub fn routine(oid: Oid) -> Option<Routine> {
    let signature = procedure::signature(oid)?;
    if signature.support_only {
        return None;
    }
}

routines! {
    1644: RI_FKey_check_ins() -> TRIGGER, ReferentialTrigger;
    1645: RI_FKey_check_upd() -> TRIGGER, ReferentialTrigger;
    1646: RI_FKey_cascade_del() -> TRIGGER, ReferentialTrigger;
    1647: RI_FKey_cascade_upd() -> TRIGGER, ReferentialTrigger;
    1648: RI_FKey_restrict_del() -> TRIGGER, ReferentialTrigger;
    1649: RI_FKey_restrict_upd() -> TRIGGER, ReferentialTrigger;
    1650: RI_FKey_setnull_del() -> TRIGGER, ReferentialTrigger;
    1651: RI_FKey_setnull_upd() -> TRIGGER, ReferentialTrigger;
    1652: RI_FKey_setdefault_del() -> TRIGGER, ReferentialTrigger;
    1653: RI_FKey_setdefault_upd() -> TRIGGER, ReferentialTrigger;
    1654: RI_FKey_noaction_del() -> TRIGGER, ReferentialTrigger;
    1655: RI_FKey_noaction_upd() -> TRIGGER, ReferentialTrigger;
    3811: money(INT4) -> MONEY, IntegerToMoney;
    3812: money(INT8) -> MONEY, IntegerToMoney;
    1773: to_char(INT4,TEXT) -> TEXT, FormatInteger;
    1774: to_char(INT8,TEXT) -> TEXT, FormatInteger;
    1640: pg_get_viewdef(TEXT) -> TEXT, ViewDefinition;
    1641: pg_get_viewdef(OID) -> TEXT, ViewDefinition;
    2505: pg_get_viewdef(TEXT,BOOL) -> TEXT, ViewDefinition;
    2506: pg_get_viewdef(OID,BOOL) -> TEXT, ViewDefinition;
    3159: pg_get_viewdef(OID,INT4) -> TEXT, ViewDefinition;
    2311: md5(TEXT) -> TEXT, Md5;
    2321: md5(BYTEA) -> TEXT, Md5;
    400: hashtext(TEXT) -> INT4, HashText;
    448: hashtextextended(TEXT,INT8) -> INT8, HashTextExtended;
    2626: pg_sleep(FLOAT8) -> VOID, Sleep;
    2649: clock_timestamp() -> TIMESTAMPTZ, ClockTimestamp;
    3432: gen_random_uuid() -> UUID, RandomUuid;
    1598: random() -> FLOAT8, Random;
    6339: random(INT4,INT4) -> INT4, Random;
    6340: random(INT8,INT8) -> INT8, Random;
    3495: to_regclass(TEXT) -> REGCLASS, Session(ToRegclass);
    4086: to_regnamespace(TEXT) -> REGNAMESPACE, Session(ToRegnamespace);
    3956: json_array_length(JSON) -> INT4, JsonArrayLength;
    3207: jsonb_array_length(JSONB) -> INT4, JsonArrayLength;
    3931: jsonb_object_keys(JSONB) -> TEXT, Session(JsonbObjectKeys);
    3208: jsonb_each(JSONB) -> RECORD, Session(JsonbEach);
    3932: jsonb_each_text(JSONB) -> RECORD, Session(JsonbEachText);
    3219: jsonb_array_elements(JSONB) -> JSONB, Session(JsonbArrayElements);
    2517: bool_and(BOOL) -> BOOL, BoolAnd;
    2518: bool_or(BOOL) -> BOOL, BoolOr;
    2519: every(BOOL) -> BOOL, Every;
    3270: jsonb_object_agg(ANY,ANY) -> JSONB, JsonbObjectAgg;
    3267: jsonb_agg(ANYELEMENT) -> JSONB, JsonbAgg;
    2335: array_agg(ANYNONARRAY) -> ANYARRAY, ArrayAgg;
    3538: string_agg(TEXT,TEXT) -> TEXT, StringAgg;
    3082: pg_available_extensions() -> RECORD, Session(AvailableExtensions);
    3277: array_position(ANYCOMPATIBLEARRAY,ANYCOMPATIBLE) -> INT4, Session(ArrayPosition(Oid::ANYCOMPATIBLEARRAY));
    3278: array_position(ANYCOMPATIBLEARRAY,ANYCOMPATIBLE,INT4) -> INT4, Session(ArrayPosition(Oid::ANYCOMPATIBLEARRAY));
    2331: unnest(ANYARRAY) -> ANYELEMENT, Session(Unnest(Oid::ANYARRAY));
    1403: current_schemas(BOOL) -> NAME_ARRAY, Session(CurrentSchemas);
    3968: json_typeof(JSON) -> TEXT, JsonTypeOf;
    3210: jsonb_typeof(JSONB) -> TEXT, JsonTypeOf;
    1269: pg_column_size(ANY) -> INT4, ColumnSize;
    3305: jsonb_set(JSONB,TEXT_ARRAY,JSONB,BOOL) -> JSONB, Session(JsonbSet);
    3262: jsonb_strip_nulls(JSONB) -> JSONB, JsonbStripNulls;
    3271: jsonb_build_array(ANY) -> JSONB, Session(JsonBuildArray);
    3272: jsonb_build_array() -> JSONB, Session(JsonBuildArray);
    3273: jsonb_build_object(ANY) -> JSONB, Session(JsonBuildObject);
    3274: jsonb_build_object() -> JSONB, Session(JsonBuildObject);
    3176: to_json(ANYELEMENT) -> JSON, Session(ToJson(None));
    3787: to_jsonb(ANYELEMENT) -> JSONB, Session(ToJsonb(None));
    875: ltrim(TEXT,TEXT) -> TEXT, Session(TrimLeft);
    876: rtrim(TEXT,TEXT) -> TEXT, Session(TrimRight);
    881: ltrim(TEXT) -> TEXT, Session(TrimLeft);
    882: rtrim(TEXT) -> TEXT, Session(TrimRight);
    884: btrim(TEXT,TEXT) -> TEXT, Session(TrimBoth);
    885: btrim(TEXT) -> TEXT, Session(TrimBoth);
    1622: repeat(TEXT,INT4) -> TEXT, Session(Repeat);
    873: lpad(TEXT,INT4,TEXT) -> TEXT, Session(Lpad);
    874: rpad(TEXT,INT4,TEXT) -> TEXT, Session(Rpad);
    879: lpad(TEXT,INT4) -> TEXT, Session(Lpad);
    880: rpad(TEXT,INT4) -> TEXT, Session(Rpad);
    3060: left(TEXT,INT4) -> TEXT, Session(Left);
    3061: right(TEXT,INT4) -> TEXT, Session(Right);
    2284: regexp_replace(TEXT,TEXT,TEXT) -> TEXT, Session(RegexpReplace);
    2285: regexp_replace(TEXT,TEXT,TEXT,TEXT) -> TEXT, Session(RegexpReplace);
    1346: pow(FLOAT8,FLOAT8) -> FLOAT8, Power;
    1368: power(FLOAT8,FLOAT8) -> FLOAT8, Power;
    3464: make_interval(INT4,INT4,INT4,INT4,INT4,INT4,FLOAT8) -> INTERVAL, Session(MakeInterval);
    868: strpos(TEXT,TEXT) -> INT4, Session(Strpos);
    394: string_to_array(TEXT,TEXT) -> TEXT_ARRAY, Session(StringToArray);
    376: string_to_array(TEXT,TEXT,TEXT) -> TEXT_ARRAY, Session(StringToArray);
    2088: split_part(TEXT,TEXT,INT4) -> TEXT, Session(SplitPart);
    3696: starts_with(TEXT,TEXT) -> BOOL, Session(StartsWith);
    1717: convert_to(TEXT,NAME) -> BYTEA, ConvertTo;
    3419: sha224(BYTEA) -> BYTEA, Sha224;
    3420: sha256(BYTEA) -> BYTEA, Sha256;
    3421: sha384(BYTEA) -> BYTEA, Sha384;
    3422: sha512(BYTEA) -> BYTEA, Sha512;
    721: get_byte(BYTEA,INT4) -> INT4, GetByte;
    1947: decode(TEXT,TEXT) -> BYTEA, Decode;
    1946: encode(BYTEA,TEXT) -> TEXT, Encode;
    2087: replace(TEXT,TEXT,TEXT) -> TEXT, Session(Replace);
    1067: generate_series(INT4,INT4) -> INT4, Session(GenerateSeries);
    3423: pg_partition_tree(REGCLASS) -> RECORD, Session(PartitionTree);
    3166: pg_size_pretty(NUMERIC) -> TEXT, Session(SizePretty);
    2082: pg_operator_is_visible(OID) -> BOOL, Session(CatalogVisible(Oid(2617)));
    2083: pg_opclass_is_visible(OID) -> BOOL, Session(CatalogVisible(Oid(2616)));
    3829: pg_opfamily_is_visible(OID) -> BOOL, Session(CatalogVisible(Oid(2753)));
    2093: pg_conversion_is_visible(OID) -> BOOL, Session(CatalogVisible(Oid(2607)));
    3403: pg_statistics_obj_is_visible(OID) -> BOOL, Session(CatalogVisible(Oid(3381)));
    3756: pg_ts_parser_is_visible(OID) -> BOOL, Session(CatalogVisible(Oid(3601)));
    3757: pg_ts_dict_is_visible(OID) -> BOOL, Session(CatalogVisible(Oid(3600)));
    3768: pg_ts_template_is_visible(OID) -> BOOL, Session(CatalogVisible(Oid(3764)));
    3758: pg_ts_config_is_visible(OID) -> BOOL, Session(CatalogVisible(Oid(3602)));
    3815: pg_collation_is_visible(OID) -> BOOL, Session(CatalogVisible(Oid(3456)));
    1993: shobj_description(OID,NAME) -> TEXT, Session(SharedDescription);
    1039: getdatabaseencoding() -> NAME, Session(DatabaseEncoding);
    1264: pg_char_to_encoding(NAME) -> INT4, Session(EncodingId);
    3778: pg_tablespace_location(OID) -> TEXT, Session(TablespaceLocation);
    2322: pg_tablespace_size(OID) -> INT8, Session(TablespaceSize);
    2168: pg_database_size(NAME) -> INT8, Session(DatabaseSize);
    2181: has_sequence_privilege(NAME,TEXT,TEXT) -> BOOL, Session(SequencePrivilege);
    2182: has_sequence_privilege(NAME,OID,TEXT) -> BOOL, Session(SequencePrivilege);
    2183: has_sequence_privilege(OID,TEXT,TEXT) -> BOOL, Session(SequencePrivilege);
    2184: has_sequence_privilege(OID,OID,TEXT) -> BOOL, Session(SequencePrivilege);
    2185: has_sequence_privilege(TEXT,TEXT) -> BOOL, Session(SequencePrivilege);
    2186: has_sequence_privilege(OID,TEXT) -> BOOL, Session(SequencePrivilege);
    3078: pg_sequence_parameters(OID) -> RECORD, Session(SequenceParameters);
    4032: pg_sequence_last_value(REGCLASS) -> INT8, Session(SequenceLastValue);
    2254: has_database_privilege(TEXT,TEXT) -> BOOL, Session(DatabasePrivilege);
    2709: pg_has_role(NAME,TEXT) -> BOOL, Session(HasRole);
    3167: array_remove(TEXT_ARRAY,TEXT) -> TEXT_ARRAY, Session(RemoveTextElement);
    3059: concat_ws(TEXT,ANY) -> TEXT, Session(ConcatWs);
    3539: format(TEXT,TEXT) -> TEXT, Session(Format);
    8101: format(TEXT,TEXT,TEXT) -> TEXT, Session(Format);
    8102: format(TEXT,TEXT,REGCLASS) -> TEXT, Session(Format);
    1283: quote_literal(TEXT) -> TEXT, Session(QuoteLiteral);
    2289: pg_options_to_table(TEXT_ARRAY) -> RECORD, Session(OptionsToTable);
    2098: pg_get_functiondef(OID) -> TEXT, Session(FunctionDefinition);
    3425: pg_partition_ancestors(REGCLASS) -> REGCLASS, Session(PartitionAncestors);
    3352: pg_get_partkeydef(OID) -> TEXT, Session(PartitionKey);
    3408: pg_get_partition_constraintdef(OID) -> TEXT, Session(PartitionConstraint);
    3424: pg_partition_root(REGCLASS) -> REGCLASS, Session(PartitionRoot);
    6121: pg_relation_is_publishable(REGCLASS) -> BOOL, Session(Publishable);
    395: array_to_string(ANYARRAY,TEXT) -> TEXT, ArrayToString;
    3179: cardinality(ANYARRAY) -> INT4, Cardinality;
    2176: array_length(ANYARRAY,INT4) -> INT4, ArrayLength;
    2081: pg_function_is_visible(OID) -> BOOL, Session(FunctionVisible);
    2162: pg_get_function_arguments(OID) -> TEXT, Session(FunctionArguments);
    2165: pg_get_function_result(OID) -> TEXT, Session(FunctionResult);
    1573: pg_get_ruledef(OID) -> TEXT, Session(RuleDefinition);
    2504: pg_get_ruledef(OID,BOOL) -> TEXT, Session(RuleDefinition);
    2020: date_trunc(TEXT,TIMESTAMP) -> TIMESTAMP, DateTrunc;
    1217: date_trunc(TEXT,TIMESTAMPTZ) -> TIMESTAMPTZ, DateTruncZoned;
    1159: timezone(TEXT,TIMESTAMPTZ) -> TIMESTAMP, TimezoneLocal;
    2069: timezone(TEXT,TIMESTAMP) -> TIMESTAMPTZ, TimezoneUtc;
    6199: extract(TEXT,DATE) -> NUMERIC, Extract;
    6202: extract(TEXT,TIMESTAMP) -> NUMERIC, Extract;
    6203: extract(TEXT,TIMESTAMPTZ) -> NUMERIC, ExtractZoned;
    6204: extract(TEXT,INTERVAL) -> NUMERIC, Extract;
    1215: obj_description(OID,NAME) -> TEXT, Session(ObjectDescription);
    1348: obj_description(OID) -> TEXT, Session(ObjectDescription);
    1216: col_description(OID,INT4) -> TEXT, Session(ColumnDescription);
    2997: pg_table_size(REGCLASS) -> INT8, Session(TableSize);
    2999: pg_relation_filenode(REGCLASS) -> OID, Session(RelationFilenode);
    3454: pg_filenode_relation(OID, OID) -> REGCLASS, Session(FilenodeRelation);
    2288: pg_size_pretty(INT8) -> TEXT, Session(SizePretty);
    1597: pg_encoding_to_char(INT4) -> NAME, Session(EncodingName);
    2092: array_upper(ANYARRAY,INT4) -> INT4, ArrayUpper;
    6174: pg_get_statisticsobjdef_columns(OID) -> TEXT, Session(StatisticsColumns);
    89: version() -> TEXT, Session(Version);
    745: current_user() -> NAME, Session(User);
    746: session_user() -> NAME, Session(SessionUser);
    861: current_database() -> NAME, Session(Database);
    1081: format_type(OID,INT4) -> TEXT, Session(FormatType);
    1642: pg_get_userbyid(OID) -> NAME, Session(UserById);
    2079: pg_table_is_visible(OID) -> BOOL, Session(TableVisible);
    2080: pg_type_is_visible(OID) -> BOOL, Session(TypeVisible);
    1643: pg_get_indexdef(OID) -> TEXT, Session(IndexDef);
    2507: pg_get_indexdef(OID,INT4,BOOL) -> TEXT, Session(IndexDef);
    1662: pg_get_triggerdef(OID) -> TEXT, Session(TriggerDef);
    2730: pg_get_triggerdef(OID,BOOL) -> TEXT, Session(TriggerDef);
    1387: pg_get_constraintdef(OID) -> TEXT, Session(ConstraintDef);
    2508: pg_get_constraintdef(OID,BOOL) -> TEXT, Session(ConstraintDef);
    1716: pg_get_expr(PG_NODE_TREE,OID) -> TEXT, Session(ExpressionDef);
    2509: pg_get_expr(PG_NODE_TREE,OID,BOOL) -> TEXT, Session(ExpressionDef);
    1402: current_schema() -> NAME, Session(CurrentSchema);
    5059: pg_current_xact_id() -> XID8, Session(CurrentXactId);
    5061: pg_current_snapshot() -> PG_SNAPSHOT, Session(CurrentSnapshot);
    5062: pg_snapshot_xmin(PG_SNAPSHOT) -> XID8, Session(SnapshotXmin);
    5063: pg_snapshot_xmax(PG_SNAPSHOT) -> XID8, Session(SnapshotXmax);
    5065: pg_visible_in_snapshot(XID8,PG_SNAPSHOT) -> BOOL, Session(VisibleInSnapshot);
    5071: xid(XID8) -> XID, Convert;
    2880: pg_advisory_lock(INT8) -> VOID, Session(AdvisoryLock(false));
    2881: pg_advisory_lock_shared(INT8) -> VOID, Session(AdvisoryLock(true));
    2882: pg_try_advisory_lock(INT8) -> BOOL, Session(TryAdvisoryLock(false));
    2883: pg_try_advisory_lock_shared(INT8) -> BOOL, Session(TryAdvisoryLock(true));
    2884: pg_advisory_unlock(INT8) -> BOOL, Session(AdvisoryUnlock(false));
    2885: pg_advisory_unlock_shared(INT8) -> BOOL, Session(AdvisoryUnlock(true));
    2886: pg_advisory_lock(INT4,INT4) -> VOID, Session(AdvisoryLock(false));
    2887: pg_advisory_lock_shared(INT4,INT4) -> VOID, Session(AdvisoryLock(true));
    2888: pg_try_advisory_lock(INT4,INT4) -> BOOL, Session(TryAdvisoryLock(false));
    2889: pg_try_advisory_lock_shared(INT4,INT4) -> BOOL, Session(TryAdvisoryLock(true));
    2890: pg_advisory_unlock(INT4,INT4) -> BOOL, Session(AdvisoryUnlock(false));
    2891: pg_advisory_unlock_shared(INT4,INT4) -> BOOL, Session(AdvisoryUnlock(true));
    2892: pg_advisory_unlock_all() -> VOID, Session(AdvisoryUnlockAll);
    3089: pg_advisory_xact_lock(INT8) -> VOID, Session(AdvisoryXactLock(false));
    3090: pg_advisory_xact_lock_shared(INT8) -> VOID, Session(AdvisoryXactLock(true));
    3091: pg_try_advisory_xact_lock(INT8) -> BOOL, Session(TryAdvisoryXactLock(false));
    3092: pg_try_advisory_xact_lock_shared(INT8) -> BOOL, Session(TryAdvisoryXactLock(true));
    3093: pg_advisory_xact_lock(INT4,INT4) -> VOID, Session(AdvisoryXactLock(false));
    3094: pg_advisory_xact_lock_shared(INT4,INT4) -> VOID, Session(AdvisoryXactLock(true));
    3095: pg_try_advisory_xact_lock(INT4,INT4) -> BOOL, Session(TryAdvisoryXactLock(false));
    3096: pg_try_advisory_xact_lock_shared(INT4,INT4) -> BOOL, Session(TryAdvisoryXactLock(true));
    2026: pg_backend_pid() -> INT4, Session(BackendPid);
    2077: current_setting(TEXT) -> TEXT, Session(CurrentSetting);
    3294: current_setting(TEXT,BOOL) -> TEXT, Session(CurrentSetting);
    2078: set_config(TEXT,TEXT,BOOL) -> TEXT, Session(SetConfig);
    2561: pg_blocking_pids(INT4) -> INT4_ARRAY, Session(BlockingPids);
    3378: pg_isolation_test_session_is_blocked(INT4,INT4_ARRAY) -> BOOL, Session(IsBlocked);
    1619: pg_typeof(ANY) -> REGTYPE, TypeOf;
    714: int2(INT8) -> INT2, Convert;
    480: int4(INT8) -> INT4, Convert;
    652: float4(INT8) -> FLOAT4, Convert;
    482: float8(INT8) -> FLOAT8, Convert;
    1781: numeric(INT8) -> NUMERIC, Convert;
    754: int8(INT2) -> INT8, Convert;
    313: int4(INT2) -> INT4, Convert;
    236: float4(INT2) -> FLOAT4, Convert;
    235: float8(INT2) -> FLOAT8, Convert;
    1782: numeric(INT2) -> NUMERIC, Convert;
    481: int8(INT4) -> INT8, Convert;
    314: int2(INT4) -> INT2, Convert;
    318: float4(INT4) -> FLOAT4, Convert;
    316: float8(INT4) -> FLOAT8, Convert;
    1740: numeric(INT4) -> NUMERIC, Convert;
    653: int8(FLOAT4) -> INT8, Convert;
    238: int2(FLOAT4) -> INT2, Convert;
    319: int4(FLOAT4) -> INT4, Convert;
    311: float8(FLOAT4) -> FLOAT8, Convert;
    1742: numeric(FLOAT4) -> NUMERIC, Convert;
    483: int8(FLOAT8) -> INT8, Convert;
    237: int2(FLOAT8) -> INT2, Convert;
    317: int4(FLOAT8) -> INT4, Convert;
    312: float4(FLOAT8) -> FLOAT4, Convert;
    1743: numeric(FLOAT8) -> NUMERIC, Convert;
    1779: int8(NUMERIC) -> INT8, Convert;
    1783: int2(NUMERIC) -> INT2, Convert;
    1744: int4(NUMERIC) -> INT4, Convert;
    1745: float4(NUMERIC) -> FLOAT4, Convert;
    1746: float8(NUMERIC) -> FLOAT8, Convert;
    2557: bool(INT4) -> BOOL, Convert;
    2558: int4(BOOL) -> INT4, Convert;
    1079: regclass(TEXT) -> REGCLASS, RelationOid;
    1574: nextval(REGCLASS) -> INT8, NextValue;
    1575: currval(REGCLASS) -> INT8, Session(CurrentValue);
    1576: setval(REGCLASS, INT8) -> INT8, Session(SetValue);
    1765: setval(REGCLASS, INT8, BOOL) -> INT8, Session(SetValue);
    2559: lastval() -> INT8, Session(LastValue);
    1665: pg_get_serial_sequence(TEXT,TEXT) -> TEXT, SerialSequence;
    1287: oid(INT8) -> OID, Convert;
    1288: int8(OID) -> INT8, Convert;
    401: text(BPCHAR) -> TEXT, Convert;
    946: text(CHAR) -> TEXT, Convert;
    860: bpchar(CHAR) -> BPCHAR, Convert;
    406: text(NAME) -> TEXT, Convert;
    408: bpchar(NAME) -> BPCHAR, Convert;
    1401: varchar(NAME) -> VARCHAR, Convert;
    944: char(TEXT) -> CHAR, Convert;
    407: name(TEXT) -> NAME, Convert;
    409: name(BPCHAR) -> NAME, Convert;
    1400: name(VARCHAR) -> NAME, Convert;
    6367: bytea(INT2) -> BYTEA, Convert;
    6368: bytea(INT4) -> BYTEA, Convert;
    6369: bytea(INT8) -> BYTEA, Convert;
    6370: int2(BYTEA) -> INT2, Convert;
    6371: int4(BYTEA) -> INT4, Convert;
    6372: int8(BYTEA) -> INT8, Convert;
    77: int4(CHAR) -> INT4, Convert;
    78: char(INT4) -> CHAR, Convert;
    2971: text(BOOL) -> TEXT, Convert;
    668: bpchar(BPCHAR, INT4, BOOL) -> BPCHAR, Convert;
    669: varchar(VARCHAR, INT4, BOOL) -> VARCHAR, Convert;
    1703: numeric(NUMERIC, INT4) -> NUMERIC, Convert;
    720: octet_length(BYTEA) -> INT4, Octets;
    1282: quote_ident(TEXT) -> TEXT, QuoteIdent;
    870: lower(TEXT) -> TEXT, Lower;
    871: upper(TEXT) -> TEXT, Upper;
    877: substr(TEXT,INT4,INT4) -> TEXT, Substring;
    883: substr(TEXT,INT4) -> TEXT, Substring;
    936: substring(TEXT,INT4,INT4) -> TEXT, Substring;
    937: substring(TEXT,INT4) -> TEXT, Substring;
    1317: length(TEXT) -> INT4, Length;
    1318: length(BPCHAR) -> INT4, Length;
    1372: char_length(BPCHAR) -> INT4, Length;
    1374: octet_length(TEXT) -> INT4, Octets;
    1375: octet_length(BPCHAR) -> INT4, Octets;
    1381: char_length(TEXT) -> INT4, Length;
    1342: round(FLOAT8) -> FLOAT8, Round;
    1343: trunc(FLOAT8) -> FLOAT8, Trunc;
    1706: sign(NUMERIC) -> NUMERIC, Sign;
    1707: round(NUMERIC, INT4) -> NUMERIC, Round;
    1708: round(NUMERIC) -> NUMERIC, Round;
    1709: trunc(NUMERIC, INT4) -> NUMERIC, Trunc;
    1710: trunc(NUMERIC) -> NUMERIC, Trunc;
    1711: ceil(NUMERIC) -> NUMERIC, Ceil;
    1712: floor(NUMERIC) -> NUMERIC, Floor;
    2167: ceiling(NUMERIC) -> NUMERIC, Ceil;
    2308: ceil(FLOAT8) -> FLOAT8, Ceil;
    2309: floor(FLOAT8) -> FLOAT8, Floor;
    2310: sign(FLOAT8) -> FLOAT8, Sign;
    2320: ceiling(FLOAT8) -> FLOAT8, Ceil;
    1394: abs(FLOAT4) -> FLOAT4, Abs;
    1395: abs(FLOAT8) -> FLOAT8, Abs;
    1396: abs(INT8) -> INT8, Abs;
    1397: abs(INT4) -> INT4, Abs;
    1398: abs(INT2) -> INT2, Abs;
    1705: abs(NUMERIC) -> NUMERIC, Abs;
    2010: length(BYTEA) -> INT4, Length;
}

macro_rules! arithmetic {
    ($($oid:literal: $op:ident($l:ident, $r:ident) -> $ret:ident, $proc:literal, $name:ident;)+) => {
        pub const ARITHMETIC: &[(Oid, Arithmetic, Routine)] = &[$((
            Oid($oid), Arithmetic::$op, Routine {
                operator: None, oid: Oid($proc), name: stringify!($name), args: &[Oid::$l, Oid::$r],
                result: Oid::$ret, implementation: Implementation::Arithmetic(Arithmetic::$op),
            },
        ),)+];
    }
}

arithmetic! {
    439: Modulo(INT8, INT8) -> INT8, 945, int8mod;
    514: Multiply(INT4, INT4) -> INT4, 141, int4mul;
    526: Multiply(INT2, INT2) -> INT2, 152, int2mul;
    527: Divide(INT2, INT2) -> INT2, 153, int2div;
    528: Divide(INT4, INT4) -> INT4, 154, int4div;
    529: Modulo(INT2, INT2) -> INT2, 155, int2mod;
    530: Modulo(INT4, INT4) -> INT4, 156, int4mod;
    544: Multiply(INT2, INT4) -> INT4, 170, int24mul;
    545: Multiply(INT4, INT2) -> INT4, 171, int42mul;
    546: Divide(INT2, INT4) -> INT4, 172, int24div;
    547: Divide(INT4, INT2) -> INT4, 173, int42div;
    550: Add(INT2, INT2) -> INT2, 176, int2pl;
    551: Add(INT4, INT4) -> INT4, 177, int4pl;
    552: Add(INT2, INT4) -> INT4, 178, int24pl;
    553: Add(INT4, INT2) -> INT4, 179, int42pl;
    554: Subtract(INT2, INT2) -> INT2, 180, int2mi;
    555: Subtract(INT4, INT4) -> INT4, 181, int4mi;
    556: Subtract(INT2, INT4) -> INT4, 182, int24mi;
    557: Subtract(INT4, INT2) -> INT4, 183, int42mi;
    684: Add(INT8, INT8) -> INT8, 463, int8pl;
    685: Subtract(INT8, INT8) -> INT8, 464, int8mi;
    686: Multiply(INT8, INT8) -> INT8, 465, int8mul;
    687: Divide(INT8, INT8) -> INT8, 466, int8div;
    688: Add(INT8, INT4) -> INT8, 1274, int84pl;
    689: Subtract(INT8, INT4) -> INT8, 1275, int84mi;
    690: Multiply(INT8, INT4) -> INT8, 1276, int84mul;
    691: Divide(INT8, INT4) -> INT8, 1277, int84div;
    692: Add(INT4, INT8) -> INT8, 1278, int48pl;
    693: Subtract(INT4, INT8) -> INT8, 1279, int48mi;
    694: Multiply(INT4, INT8) -> INT8, 1280, int48mul;
    695: Divide(INT4, INT8) -> INT8, 1281, int48div;
    818: Add(INT8, INT2) -> INT8, 837, int82pl;
    819: Subtract(INT8, INT2) -> INT8, 838, int82mi;
    820: Multiply(INT8, INT2) -> INT8, 839, int82mul;
    821: Divide(INT8, INT2) -> INT8, 840, int82div;
    822: Add(INT2, INT8) -> INT8, 841, int28pl;
    823: Subtract(INT2, INT8) -> INT8, 942, int28mi;
    824: Multiply(INT2, INT8) -> INT8, 943, int28mul;
    825: Divide(INT2, INT8) -> INT8, 948, int28div;
    586: Add(FLOAT4, FLOAT4) -> FLOAT4, 204, float4pl;
    587: Subtract(FLOAT4, FLOAT4) -> FLOAT4, 205, float4mi;
    588: Divide(FLOAT4, FLOAT4) -> FLOAT4, 203, float4div;
    589: Multiply(FLOAT4, FLOAT4) -> FLOAT4, 202, float4mul;
    591: Add(FLOAT8, FLOAT8) -> FLOAT8, 218, float8pl;
    592: Subtract(FLOAT8, FLOAT8) -> FLOAT8, 219, float8mi;
    593: Divide(FLOAT8, FLOAT8) -> FLOAT8, 217, float8div;
    594: Multiply(FLOAT8, FLOAT8) -> FLOAT8, 216, float8mul;
    1116: Add(FLOAT4, FLOAT8) -> FLOAT8, 281, float48pl;
    1117: Subtract(FLOAT4, FLOAT8) -> FLOAT8, 282, float48mi;
    1118: Divide(FLOAT4, FLOAT8) -> FLOAT8, 280, float48div;
    1119: Multiply(FLOAT4, FLOAT8) -> FLOAT8, 279, float48mul;
    1126: Add(FLOAT8, FLOAT4) -> FLOAT8, 285, float84pl;
    1127: Subtract(FLOAT8, FLOAT4) -> FLOAT8, 286, float84mi;
    1128: Divide(FLOAT8, FLOAT4) -> FLOAT8, 284, float84div;
    1129: Multiply(FLOAT8, FLOAT4) -> FLOAT8, 283, float84mul;
    1758: Add(NUMERIC, NUMERIC) -> NUMERIC, 1724, numeric_add;
    1759: Subtract(NUMERIC, NUMERIC) -> NUMERIC, 1725, numeric_sub;
    1760: Multiply(NUMERIC, NUMERIC) -> NUMERIC, 1726, numeric_mul;
    1761: Divide(NUMERIC, NUMERIC) -> NUMERIC, 1727, numeric_div;
    1762: Modulo(NUMERIC, NUMERIC) -> NUMERIC, 1729, numeric_mod;
}

macro_rules! unary {
    ($($ty:ident: $neg:literal, $neg_fn:literal, $neg_name:ident, $pos:literal, $pos_fn:literal, $pos_name:ident;)+) => {
        pub const UNARY: &[(Oid, &str, Routine)] = &[$(
            (Oid($neg), "-", Routine { operator: None, oid: Oid($neg_fn), name: stringify!($neg_name),
                args: &[Oid::$ty], result: Oid::$ty, implementation: Implementation::Negate}),
            (Oid($pos), "+", Routine { operator: None, oid: Oid($pos_fn), name: stringify!($pos_name),
                args: &[Oid::$ty], result: Oid::$ty, implementation: Implementation::Identity}),
        )+];
    }
}

unary! {
    INT2: 559, 213, int2um, 1917, 1911, int2up;
    INT4: 558, 212, int4um, 1918, 1912, int4up;
    INT8: 484, 462, int8um, 1916, 1910, int8up;
    FLOAT4: 584, 206, float4um, 1919, 1913, float4up;
    FLOAT8: 585, 220, float8um, 1920, 1914, float8up;
    NUMERIC: 1751, 1771, numeric_uminus, 1921, 1915, numeric_uplus;
}

const fn timestamp_shift(oid: u32, name: &'static str, args: &'static [Oid; 2], subtract: bool) -> Routine {
    let reversed = matches!(args[0], Oid::INTERVAL);
    let time = args[reversed as usize];
    let result = if matches!(time, Oid::DATE) { Oid::TIMESTAMP } else { time };
    Routine {
        oid: Oid(oid), operator: None, name, args, result,
        implementation: Implementation::TimestampShift {
            zoned: matches!(result, Oid::TIMESTAMPTZ), subtract, reversed,
        },
    }
}

const INTEGER_BITS: &[(Oid, &str, Routine)] = &[
    (Oid(1875), "|", Routine {
        operator: None, oid: Oid(1893), name: "int2or",
        args: &[Oid::INT2, Oid::INT2], result: Oid::INT2,
        implementation: Implementation::BitOr,
    }),
    (Oid(1878), "<<", Routine {
        operator: None, oid: Oid(1896), name: "int2shl",
        args: &[Oid::INT2, Oid::INT4], result: Oid::INT2,
        implementation: Implementation::ShiftLeft(Oid::INT2),
    }),
    (Oid(1881), "|", Routine {
        operator: None, oid: Oid(1899), name: "int4or",
        args: &[Oid::INT4, Oid::INT4], result: Oid::INT4,
        implementation: Implementation::BitOr,
    }),
    (Oid(1884), "<<", Routine {
        operator: None, oid: Oid(1902), name: "int4shl",
        args: &[Oid::INT4, Oid::INT4], result: Oid::INT4,
        implementation: Implementation::ShiftLeft(Oid::INT4),
    }),
    (Oid(1887), "|", Routine {
        operator: None, oid: Oid(1905), name: "int8or",
        args: &[Oid::INT8, Oid::INT8], result: Oid::INT8,
        implementation: Implementation::BitOr,
    }),
    (Oid(1890), "<<", Routine {
        operator: None, oid: Oid(1908), name: "int8shl",
        args: &[Oid::INT8, Oid::INT4], result: Oid::INT8,
        implementation: Implementation::ShiftLeft(Oid::INT8),
    }),
];

const TIME_SHIFTS: &[(Oid, &str, Routine)] = &[
    (Oid(1583), "*", Routine {
        oid: Oid(1618), operator: None, name: "interval_mul", args: &[Oid::INTERVAL, Oid::FLOAT8],
        result: Oid::INTERVAL, implementation: Implementation::IntervalScale { reversed: false, divide: false },
    }),
    (Oid(1584), "*", Routine {
        oid: Oid(1624), operator: None, name: "mul_d_interval", args: &[Oid::FLOAT8, Oid::INTERVAL],
        result: Oid::INTERVAL, implementation: Implementation::IntervalScale { reversed: true, divide: false },
    }),
    (Oid(1585), "/", Routine {
        oid: Oid(1326), operator: None, name: "interval_div", args: &[Oid::INTERVAL, Oid::FLOAT8],
        result: Oid::INTERVAL, implementation: Implementation::IntervalScale { reversed: false, divide: true },
    }),
    (Oid(1100), "+", Routine {
        oid: Oid(1141), operator: None, name: "date_pli", args: &[Oid::DATE, Oid::INT4],
        result: Oid::DATE, implementation: Implementation::DateShift { subtract: false, reversed: false },
    }),
    (Oid(1101), "-", Routine {
        oid: Oid(1142), operator: None, name: "date_mii", args: &[Oid::DATE, Oid::INT4],
        result: Oid::DATE, implementation: Implementation::DateShift { subtract: true, reversed: false },
    }),
    (Oid(2555), "+", Routine {
        oid: Oid(2550), operator: None, name: "integer_pl_date", args: &[Oid::INT4, Oid::DATE],
        result: Oid::DATE, implementation: Implementation::DateShift { subtract: false, reversed: true },
    }),
    (Oid(2067), "-", Routine {
        oid: Oid(2031), operator: None, name: "timestamp_mi", args: &[Oid::TIMESTAMP, Oid::TIMESTAMP],
        result: Oid::INTERVAL, implementation: Implementation::TimestampDifference,
    }),
    (Oid(1328), "-", Routine {
        oid: Oid(1188), operator: None, name: "timestamptz_mi", args: &[Oid::TIMESTAMPTZ, Oid::TIMESTAMPTZ],
        result: Oid::INTERVAL, implementation: Implementation::TimestampDifference,
    }),
    (Oid(1076), "+", timestamp_shift(2071, "date_pl_interval", &[Oid::DATE, Oid::INTERVAL], false)),
    (Oid(1077), "-", timestamp_shift(2072, "date_mi_interval", &[Oid::DATE, Oid::INTERVAL], true)),
    (Oid(2551), "+", timestamp_shift(2546, "interval_pl_date", &[Oid::INTERVAL, Oid::DATE], false)),
    (Oid(2066), "+", timestamp_shift(2032, "timestamp_pl_interval", &[Oid::TIMESTAMP, Oid::INTERVAL], false)),
    (Oid(2068), "-", timestamp_shift(2033, "timestamp_mi_interval", &[Oid::TIMESTAMP, Oid::INTERVAL], true)),
    (Oid(2553), "+", timestamp_shift(2548, "interval_pl_timestamp", &[Oid::INTERVAL, Oid::TIMESTAMP], false)),
    (Oid(1327), "+", timestamp_shift(1189, "timestamptz_pl_interval", &[Oid::TIMESTAMPTZ, Oid::INTERVAL], false)),
    (Oid(1329), "-", timestamp_shift(1190, "timestamptz_mi_interval", &[Oid::TIMESTAMPTZ, Oid::INTERVAL], true)),
    (Oid(2554), "+", timestamp_shift(2549, "interval_pl_timestamptz", &[Oid::INTERVAL, Oid::TIMESTAMPTZ], false)),
];

macro_rules! json_fields {
    ($($oid:literal: $symbol:literal, $ty:ident, $subscript:ident, $result:ident, $proc:literal, $name:ident;)+) => {
        const JSON_FIELDS: &[(Oid, &str, Routine)] = &[$(
            (Oid($oid), $symbol, Routine {
                operator: None, oid: Oid($proc), name: stringify!($name),
                args: &[Oid::$ty, Oid::$subscript], result: Oid::$result,
                implementation: Implementation::JsonField {
                    subscript: Oid::$subscript, text: matches!(Oid::$result, Oid::TEXT),
                    jsonb: matches!(Oid::$ty, Oid::JSONB),
                },
            }),
        )+];
    }
}

json_fields! {
    3213: "#>",  JSONB, TEXT_ARRAY, JSONB, 3217, jsonb_extract_path;
    3206: "#>>", JSONB, TEXT_ARRAY, TEXT,  3940, jsonb_extract_path_text;
    3962: "->",  JSON,  TEXT, JSON,  3947, json_object_field;
    3963: "->>", JSON,  TEXT, TEXT,  3948, json_object_field_text;
    3964: "->",  JSON,  INT4, JSON,  3949, json_array_element;
    3965: "->>", JSON,  INT4, TEXT,  3950, json_array_element_text;
    3211: "->",  JSONB, TEXT, JSONB, 3478, jsonb_object_field;
    3477: "->>", JSONB, TEXT, TEXT,  3214, jsonb_object_field_text;
    3212: "->",  JSONB, INT4, JSONB, 3215, jsonb_array_element;
    3481: "->>", JSONB, INT4, TEXT,  3216, jsonb_array_element_text;
}

macro_rules! regex_operators {
    ($($oid:literal: $symbol:literal, $ty:ident, $proc:literal, $name:ident, $icase:literal, $negate:literal;)+) => {
        pub const REGEX: &[(Oid, &str, Routine)] = &[$(
            (Oid($oid), $symbol, Routine {
                operator: None, oid: Oid($proc), name: stringify!($name),
                args: &[Oid::$ty, Oid::TEXT], result: Oid::BOOL,
                implementation: Implementation::Regex { insensitive: $icase, negate: $negate },
            }),
        )+];
    }
}

regex_operators! {
    639: "~", NAME, 79, nameregexeq, false, false;
    640: "!~", NAME, 1252, nameregexne, false, true;
    641: "~", TEXT, 1254, textregexeq, false, false;
    642: "!~", TEXT, 1256, textregexne, false, true;
    1055: "~", BPCHAR, 1658, bpcharregexeq, false, false;
    1056: "!~", BPCHAR, 1659, bpcharregexne, false, true;
    1226: "~*", NAME, 1240, nameicregexeq, true, false;
    1227: "!~*", NAME, 1241, nameicregexne, true, true;
    1228: "~*", TEXT, 1238, texticregexeq, true, false;
    1229: "!~*", TEXT, 1239, texticregexne, true, true;
    1234: "~*", BPCHAR, 1656, bpcharicregexeq, true, false;
    1235: "!~*", BPCHAR, 1657, bpcharicregexne, true, true;
}

const fn array_predicate(oid: u32, name: &'static str, op: ArrayPredicate) -> Routine {
    Routine {
        operator: None,
        args: signature.args,
        result: signature.result,
        executable: signature.executable,
        null_behavior: signature.null_behavior,
        volatility: signature.volatility,
        nullability: signature.nullability,
        collation: signature.collation,
        comparison: signature.comparison,
    })
}

const ARRAY_CONCAT: Routine = Routine {
    operator: None,
    oid: Oid(383),
    name: "array_cat",
    args: &[Oid::ANYCOMPATIBLEARRAY, Oid::ANYCOMPATIBLEARRAY],
    result: Oid::ANYCOMPATIBLEARRAY,
    implementation: Implementation::ArrayConcat,
};

const ARRAY_APPEND: Routine = Routine {
    oid: Oid(378),
    name: "array_append",
    args: &[Oid::ANYCOMPATIBLEARRAY, Oid::ANYCOMPATIBLE],
    implementation: Implementation::ArrayPush { prepend: false },
    ..ARRAY_CONCAT
};

const ARRAY_PREPEND: Routine = Routine {
    oid: Oid(379),
    name: "array_prepend",
    args: &[Oid::ANYCOMPATIBLE, Oid::ANYCOMPATIBLEARRAY],
    implementation: Implementation::ArrayPush { prepend: true },
    ..ARRAY_CONCAT
};

const TEXT_ANY_CAT: Routine = Routine {
    oid: Oid(2003),
    name: "textanycat",
    args: &[Oid::TEXT, Oid::ANYNONARRAY],
    implementation: Implementation::ConcatWithCast,
    ..CONCAT
};
const ANY_TEXT_CAT: Routine = Routine {
    oid: Oid(2004),
    name: "anytextcat",
    args: &[Oid::ANYNONARRAY, Oid::TEXT],
    implementation: Implementation::ConcatWithCast,
    ..CONCAT
};

pub const CONCAT: Routine = Routine {
    operator: None,
    oid: Oid(1258),
    name: "textcat",
    args: &[Oid::TEXT, Oid::TEXT],
    result: Oid::TEXT,
    implementation: Implementation::Concat,
};

/// regproc output is qualified for overloaded PostgreSQL names. A numeric
/// OID remains printable even when there is no corresponding pg_proc row.
pub fn procedure_label(oid: Oid) -> std::borrow::Cow<'static, str> {
    use std::borrow::Cow::{Borrowed, Owned};
    if oid == Oid::INVALID {
        return Borrowed("-");
    }
    let Some(name) = procedure::signature(oid).map(|p| p.name) else {
        return Owned(oid.to_string());
    };
    let label = if super::identifier::unquoted(name) {
        Borrowed(name)
    } else {
        Owned(super::identifier::quote(name.into()))
    };
    // Some names have additional PostgreSQL overloads outside the local seed.
    if matches!(name, "char" | "varchar" | "numeric" | "unnest" | "pg_size_pretty"
        | "generate_series" | "rank" | "array_agg" | "string_agg" | "array_to_string" | "bool" | "lower" | "upper")
        || procedure::PROCEDURES.iter().filter(|p| p.name == name).nth(1).is_some()
    {
        Owned(format!("pg_catalog.{label}"))
    } else {
        label
    }
}

/// All operator procedures, shared by bootstrap, binding and stored queries.
pub fn operators() -> impl Iterator<Item = (Oid, &'static str, Routine)> {
    super::OPERATORS.iter().map(|op| (op.oid, op.operation.symbol(), Routine::from(op)))
        .chain(ARITHMETIC.iter().map(|(oid,op,p)| (*oid,op.symbol(),*p)))
        .chain([(Oid(654), "||", CONCAT), (Oid(375), "||", ARRAY_CONCAT),
            (Oid(349), "||", ARRAY_APPEND), (Oid(374), "||", ARRAY_PREPEND),
            (Oid(2779), "||", TEXT_ANY_CAT), (Oid(2780), "||", ANY_TEXT_CAT)])
        .chain([
            (Oid(2750), "&&", array_predicate(2747, "arrayoverlap", ArrayPredicate::Overlap)),
            (Oid(2751), "@>", array_predicate(2748, "arraycontains", ArrayPredicate::Contains)),
            (Oid(2752), "<@", array_predicate(2749, "arraycontained", ArrayPredicate::ContainedBy)),
        ])
        .chain(INTEGER_BITS.iter().copied())
        .chain(TIME_SHIFTS.iter().copied())
        .chain(JSON_FIELDS.iter().copied())
        .chain([
            (Oid(3285), "-", Routine {
                operator: None, oid: Oid(3302), name: "jsonb_delete",
                args: &[Oid::JSONB, Oid::TEXT], result: Oid::JSONB,
                implementation: Implementation::Session(SessionFunction::JsonbDeleteKey),
            }),
            (Oid(3284), "||", Routine {
                operator: None, oid: Oid(3301), name: "jsonb_concat",
                args: &[Oid::JSONB, Oid::JSONB], result: Oid::JSONB,
                implementation: Implementation::JsonbConcat,
            }),
            (Oid(3246), "@>", Routine {
                operator: None, oid: Oid(4046), name: "jsonb_contains",
                args: &[Oid::JSONB, Oid::JSONB], result: Oid::BOOL,
                implementation: Implementation::JsonbContains,
            }),
            (Oid(3250), "<@", Routine {
                operator: None, oid: Oid(4050), name: "jsonb_contained",
                args: &[Oid::JSONB, Oid::JSONB], result: Oid::BOOL,
                implementation: Implementation::JsonbContained,
            }),
        ])
        .chain([(Oid(3247), "?", Routine {
            operator: None, oid: Oid(4047), name: "jsonb_exists",
            args: &[Oid::JSONB, Oid::TEXT], result: Oid::BOOL,
            implementation: Implementation::JsonbExists,
        })])
        .chain(REGEX.iter().copied())
        .chain(UNARY.iter().copied())
}

pub fn routine(oid: Oid) -> Option<Routine> {
    FUNCTIONS.iter().copied().chain(operators().map(|(_, _, p)| p)).find(|p| p.oid == oid)
}

#[derive(Clone, Copy)]
pub enum CallName<'a> {
    Function(&'a str),
    Operator(&'a str),
}
