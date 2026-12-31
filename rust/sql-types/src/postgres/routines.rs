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
#[derive(Clone, Debug)]
pub struct AggregateDefinition {
    pub transition: Oid,
    pub transition_strict: bool,
    pub final_function: Oid,
    pub state_type: Oid,
    pub result_type: Oid,
    /// pg_aggregate.agginitval, in the input format of state_type.
    pub initial_value: Option<String>,
}

/// A zero castfunc is ambiguous: both I/O and binary casts omit a function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CastMethod {
    Binary,
    InputOutput,
    Function,
}

/// One visible pg_cast edge. Its minimum context is independent of how
/// a particular expression invokes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Cast {
    pub method: CastMethod,
    pub oid: Oid,
    pub source: Oid,
    pub target: Oid,
    pub context: Coercion,
    pub function: Oid,
}

impl Cast {
    /// User casts invoke a SQL function bound in the same snapshot.
    pub fn sql_function(self) -> Option<Oid> {
        (self.function >= Oid::FIRST_USER).then_some(self.function)
    }
}

/// Array conversion invokes the element conversion procedure.
pub fn builtin_cast_function(source: Oid, target: Oid) -> Option<Oid> {
    if source == target { return None; }
    let (source, target) = match (source.array_element(), target.array_element()) {
        (Some(from), Some(to)) => (from, to),
        _ => (source, target),
    };
    CASTS.iter().find(|c| c.source == source && c.target == target)
        .map(|c| c.function).filter(|&oid| oid != Oid::INVALID)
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

/// The original txid functions expose bigint, while pg_* functions use xid8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransactionIdFormat {
    Bigint,
    Xid8,
}

impl TransactionIdFormat {
    pub fn encode(self, id: u64) -> i64 {
        match self {
            Self::Bigint => id as i64,
            Self::Xid8 => super::integer::pack_unsigned(id),
        }
    }

    pub fn decode(self, value: i64) -> u64 {
        match self {
            Self::Bigint => value as u64,
            Self::Xid8 => super::integer::unpack_unsigned(value),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PopulateMode {
    ToRecord,
    ToSet,
    One,
    Set,
    Validate,
}

/// Catalog routines share the session calling convention, including
/// strictness and the concrete types selected during overload resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoutineCall {
    pub oid: Oid,
    pub language: RoutineLanguage,
    pub strict: bool,
    pub returns_set: bool,
    pub types: super::polymorphic::PolymorphicTypes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutineLanguage {
    Sql,
    /// Identity of the procedure language in pg_language.
    Procedural(Oid),
}

/// Stable pg_language OID shared by the bootstrap catalog and the handler.
pub const PLPGSQL_LANGUAGE: Oid = Oid(14534);

impl RoutineLanguage {
    pub fn is_procedural(self) -> bool {
        matches!(self, Self::Procedural(_))
    }
}

/// Resolved at bind time, evaluated against the executing session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionFunction {
    ViewPredicate(Oid),
    // The same procedure can back several operators. Keep the chosen
    // identity for display without resolving the name again at execution.
    UserComparison { procedure: Oid, operator: Option<Oid> },
    ArrayPosition(Oid),
    ArrayPositions(Oid),
    JsonArrayElements,
    JsonArrayElementsText,
    JsonEach,
    JsonEachText,
    JsonObjectKeys,
    JsonbPathQuery { tz: bool },
    JsonbArrayElementsText,
    JsonbArrayElements,
    JsonbEach,
    JsonbEachText,
    JsonbObjectKeys,
    ToJsonb(Option<Oid>),
    JsonKey(Oid),
    JsonBuild { object: bool, binary: bool },
    JsonRecord,
    JsonPopulate { mode: PopulateMode, target: Oid, scan: bool },
    JsonArray { absent: bool, binary: bool },
    SqlJson(super::sql_json::Options),
    Strpos,
    SplitPart,
    Ascii,
    ParseIdent,
    StringToArray,
    StringToTable,
    Repeat,
    Lpad,
    Rpad,
    RegexpReplace,
    TypeOutput(Oid),
    CurrentSnapshot,
    SnapshotXmin(TransactionIdFormat),
    SnapshotXmax(TransactionIdFormat),
    SnapshotXip(TransactionIdFormat),
    VisibleInSnapshot(TransactionIdFormat),
    // For keyed advisory functions the flag selects shared mode.
    AdvisoryLock(bool),
    TryAdvisoryLock(bool),
    AdvisoryXactLock(bool),
    TryAdvisoryXactLock(bool),
    AdvisoryUnlock(bool),
    AdvisoryUnlockAll,
    BlockingPids,
    MakeInterval,
    JsonbSet,
    JsonbSetLax,
    JsonbInsert,
    JsonbDeletePath,
    JsonbDeleteIndex,
    JsonbDeleteKey,
    ObjectName(Oid),
    ObjectId(Oid),
    TransactionTimestamp,
    ToRegproc,
    ToRegprocedure,
    ToRegtype,
    ToRegtypemod,
    ToRegclass,
    ToRegnamespace,
    ToObject(Oid),
    ToRegrole,
    HashPartition { variadic: bool },
    PartitionRoot,
    RelationIsUpdatable,
    ColumnIsUpdatable,
    PartitionKey,
    PartitionConstraint,
    GenerateSeries,
    NumericSeries,
    TimestampSeries { zoned: bool },
    GenerateSubscripts(Oid),
    Keywords,
    AvailableExtensions,
    Unnest(Oid),
    /// FROM unnest(a, b, ...) yields one column per array, even if some arrays are NULL.
    UnnestArrays,
    ExpandArray(Oid),
    CurrentSchemas,
    Stored(RoutineCall),
    RangeConstructor(Oid),
    RangeBound { upper: bool, subtype: Oid },
    Wasm(Oid),
    ToJson(Option<Oid>),
    StartsWith,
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
    CurrentDate,
    CurrentTime(bool),
    SystemUser,
    UserById,
    TableVisible,
    FunctionVisible,
    FunctionSqlBody,
    FunctionResult,
    FunctionArguments,
    FunctionIdentityArguments,
    RuleDefinition,
    ObjectDescription,
    ColumnDescription,
    ReadBinaryFile,
    RelationSize,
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
    AclDefault,
    MakeAclItem,
    AclContains,
    AclExplode,
    InputIsValid,
    InputErrorInfo,
    LanguagePrivilege,
    LargeObjectPrivilege,
    LoOpen,
    LoClose,
    LoRead,
    LoWrite,
    LoTruncate,
    LoGet,
    LoPut,
    LoImport,
    LoExport,
    LoCreate,
    LoUnlink,
    SequenceParameters,
    SequenceData,
    IsInRecovery,
    CurrentWalLsn,
    SequenceLastValue,
    HasRole,
    ConcatWs,
    Format,
    FunctionDefinition,
    QuoteLiteral,
    QuoteLiteralAny,
    QuoteNullable,
    QuoteNullableAny,
    ShowAllSettings,
    TimeZoneNames,
    OptionsToTable,
    FormatType,
    BaseType,
    IndexDef,
    DescribeObject,
    ConstraintDef,
    TriggerDef,
    ExpressionDef,
    CurrentSchema,
    MyTempSchema,
    CurrentXactId(TransactionIdFormat),
    AssignedXactId(TransactionIdFormat),
    XactStatus(TransactionIdFormat),
    CurrentValue,
    SetValue,
    LastValue,
    EnumInput(Oid),
    EnumEndpoint { ty: Oid, last: bool },
    EnumRange(Oid),
    DomainInput(Oid, Option<usize>),
    ArrayDomainInput(Oid, i32),
    RecordInput(Oid),
    BackendPid,
    TerminateBackend,
    TimeOfDay,
    TriggerDepth,
    CurrentSetting,
    SetConfig,
    IsBlocked,
    ExportSnapshot,
    RegexpMatch,
    RegexpMatches,
    RegexpSplitTable,
}

impl SessionFunction {
    /// Number of fixed arguments before the variadic values.
    pub fn variadic_start(self) -> Option<usize> {
        match self {
            Self::Format | Self::ConcatWs => Some(1),
            Self::JsonBuild { .. } => Some(0),
            _ => None,
        }
    }

    /// OUT columns of functions, independently of whether they return a set.
    pub fn output_fields(self) -> &'static [(&'static str, Oid)] {
        match self {
            Self::JsonArrayElements => &[("value", Oid::JSON)],
            Self::JsonArrayElementsText | Self::JsonbArrayElementsText => &[("value", Oid::TEXT)],
            Self::JsonEach => &[("key", Oid::TEXT), ("value", Oid::JSON)],
            Self::JsonbArrayElements => &[("value", Oid::JSONB)],
            Self::JsonbEach => &[("key", Oid::TEXT), ("value", Oid::JSONB)],
            Self::JsonEachText | Self::JsonbEachText => &[("key", Oid::TEXT), ("value", Oid::TEXT)],
            Self::ExpandArray(_) => &[("x", Oid::ANYELEMENT), ("n", Oid::INT4)],
            Self::AclExplode => &[("grantor", Oid::OID), ("grantee", Oid::OID),
                ("privilege_type", Oid::TEXT), ("is_grantable", Oid::BOOL)],
            Self::ShowAllSettings => &[
                ("name", Oid::TEXT), ("setting", Oid::TEXT), ("unit", Oid::TEXT),
                ("category", Oid::TEXT), ("short_desc", Oid::TEXT), ("extra_desc", Oid::TEXT),
                ("context", Oid::TEXT), ("vartype", Oid::TEXT), ("source", Oid::TEXT),
                ("min_val", Oid::TEXT), ("max_val", Oid::TEXT), ("enumvals", Oid::TEXT_ARRAY),
                ("boot_val", Oid::TEXT), ("reset_val", Oid::TEXT), ("sourcefile", Oid::TEXT),
                ("sourceline", Oid::INT4), ("pending_restart", Oid::BOOL),
            ],
            Self::TimeZoneNames => &[
                ("name", Oid::TEXT),
                ("abbrev", Oid::TEXT),
                ("utc_offset", Oid::INTERVAL),
                ("is_dst", Oid::BOOL),
            ],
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
            Self::InputErrorInfo => &[
                ("message", Oid::TEXT), ("detail", Oid::TEXT),
                ("hint", Oid::TEXT), ("sql_error_code", Oid::TEXT),
            ],
            Self::Keywords => &[("word", Oid::TEXT), ("catcode", Oid::CHAR), ("barelabel", Oid::BOOL),
                ("catdesc", Oid::TEXT), ("baredesc", Oid::TEXT)],
            Self::AvailableExtensions => &[("name", Oid::NAME), ("default_version", Oid::TEXT),
                ("comment", Oid::TEXT)],
            _ => &[],
        }
    }

    pub fn returns_set(self) -> bool {
        matches!(
            self,
            Self::SqlJson(super::sql_json::Options { op: super::sql_json::Operation::Table, .. }) | Self::Stored(RoutineCall {
                returns_set: true,
                ..
            }) | Self::AclExplode
                | Self::TimeZoneNames
                | Self::ShowAllSettings
                | Self::OptionsToTable
                | Self::PartitionTree
                | Self::PartitionAncestors
                | Self::SnapshotXip(_)
                | Self::GenerateSeries
                | Self::NumericSeries
                | Self::TimestampSeries { .. }
                | Self::GenerateSubscripts(_)
                | Self::Unnest(_)
                | Self::UnnestArrays
                | Self::ExpandArray(_)
                | Self::JsonPopulate {
                    mode: PopulateMode::Set | PopulateMode::ToSet,
                    ..
                }
                | Self::JsonArrayElements
                | Self::JsonArrayElementsText
                | Self::JsonEach
                | Self::JsonEachText
                | Self::JsonObjectKeys
                | Self::JsonbPathQuery { .. }
                | Self::JsonbArrayElementsText
                | Self::JsonbArrayElements
                | Self::JsonbEach
                | Self::JsonbEachText
                | Self::JsonbObjectKeys
                | Self::RegexpMatches
                | Self::StringToTable
                | Self::RegexpSplitTable
                | Self::Keywords
                | Self::AvailableExtensions
        )
    }

    pub fn strict(self) -> bool {
        !matches!(self, Self::UnnestArrays | Self::RangeConstructor(_) | Self::Stored(RoutineCall { strict: false, .. }) | Self::JsonbSetLax | Self::ViewPredicate(_) | Self::UserComparison { .. } | Self::EnumEndpoint { .. } | Self::EnumRange(_) | Self::ArrayPosition(_) | Self::ArrayPositions(_) | Self::StringToArray | Self::StringToTable | Self::JsonBuild { .. } | Self::JsonRecord | Self::JsonPopulate { .. } | Self::JsonArray { .. } | Self::SqlJson(_) | Self::DomainInput(..) | Self::ConcatWs | Self::Format | Self::SetConfig | Self::FormatType)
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
    ArrayRemove,
    ArrayReplace,
    ArrayPredicate(ArrayPredicate),
    ArrayToString,
    ArrayUpper,
    ArrayLength,
    ConcatWithCast,
    NextValue,
    SerialSequence,
    ViewDefinition,
    Regex { insensitive: bool, negate: bool },
    Session(SessionFunction),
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

/// PostgreSQL routine categories. Only expression-callable kinds have kernels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ProcedureKind {
    Function,
    Aggregate,
    Window,
    Procedure,
}

/// Object classes accepted by SQL routine commands. GRANT ON FUNCTION
/// includes aggregates, while DROP FUNCTION requires a function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutineTarget {
    Function,
    Procedure,
    Aggregate,
    Routine,
}

impl RoutineTarget {
    pub fn label(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Procedure => "procedure",
            Self::Aggregate => "aggregate",
            Self::Routine => "routine",
        }
    }

    pub fn accepts(self, actual: ProcedureKind) -> bool {
        match self {
            Self::Function => matches!(actual, ProcedureKind::Function | ProcedureKind::Window),
            Self::Procedure => actual == ProcedureKind::Procedure,
            Self::Aggregate => actual == ProcedureKind::Aggregate,
            Self::Routine => true,
        }
    }

    pub fn grants(self, actual: ProcedureKind) -> bool {
        self.accepts(actual) || (self == Self::Function && actual == ProcedureKind::Aggregate)
    }
}

impl ProcedureKind {
    pub fn object_type(self) -> &'static str {
        match self {
            Self::Procedure => "procedure",
            Self::Aggregate => "aggregate",
            Self::Function | Self::Window => "function",
        }
    }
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
    pub comparison: Option<Comparison>,
}

/// Built-in defaults are attached to the selected procedure, not its SQL name.
#[derive(Clone, Copy)]
pub enum ArgumentDefault {
    Jsonb(&'static str),
    Double(&'static str),
    Boolean(bool),
    Text(&'static str),
}

pub const JSONB_PATH_FUNCTIONS: &[Oid] = &[
    procedure::JSONB_PATH_EXISTS,
    procedure::JSONB_PATH_MATCH,
    procedure::JSONB_PATH_QUERY,
    procedure::JSONB_PATH_QUERY_ARRAY,
    procedure::JSONB_PATH_QUERY_FIRST,
    procedure::JSONB_PATH_EXISTS_TZ,
    procedure::JSONB_PATH_MATCH_TZ,
    procedure::JSONB_PATH_QUERY_TZ,
    procedure::JSONB_PATH_QUERY_ARRAY_TZ,
    procedure::JSONB_PATH_QUERY_FIRST_TZ,
];

pub fn trailing_defaults(oid: Oid) -> &'static [ArgumentDefault] {
    use ArgumentDefault::{Boolean, Text};
    match oid {
        procedure::RANDOM_NORMAL => &[ArgumentDefault::Double("0"), ArgumentDefault::Double("1")],
        oid if JSONB_PATH_FUNCTIONS.contains(&oid) => &[ArgumentDefault::Jsonb("{}"), Boolean(false)],
        procedure::PARSE_IDENT | procedure::JSONB_SET => &[Boolean(true)],
        procedure::JSONB_SET_LAX => &[Boolean(true), Text("use_json_null")],
        procedure::JSONB_INSERT | procedure::JSON_STRIP_NULLS | procedure::JSONB_STRIP_NULLS
        | procedure::JSON_POPULATE_RECORD | procedure::JSON_POPULATE_RECORDSET => &[Boolean(false)],
        _ => &[],
    }
}

pub fn argument_names(oid: Oid) -> Option<&'static [&'static str]> {
    match oid {
        procedure::RANDOM_NORMAL => Some(&["mean", "stddev"]),
        procedure::RANDOM_INT4_INT4
        | procedure::RANDOM_INT8_INT8
        | procedure::RANDOM_NUMERIC_NUMERIC
        | procedure::RANDOM_DATE_DATE
        | procedure::RANDOM_TIMESTAMP_TIMESTAMP
        | procedure::RANDOM_TIMESTAMPTZ_TIMESTAMPTZ => Some(&["min", "max"]),
        oid if JSONB_PATH_FUNCTIONS.contains(&oid) => Some(&["target", "path", "vars", "silent"]),
        procedure::JSONB_SET => Some(&["jsonb_in", "path", "replacement", "create_if_missing"]),
        procedure::JSONB_SET_LAX => Some(&["jsonb_in", "path", "replacement", "create_if_missing", "null_value_treatment"]),
        procedure::JSONB_INSERT => Some(&["jsonb_in", "path", "replacement", "insert_after"]),
        _ => None,
    }
}

impl Routine {
    pub fn is_array_position(self) -> bool {
        matches!(self.implementation, Implementation::Session(
            SessionFunction::ArrayPosition(_) | SessionFunction::ArrayPositions(_)))
    }

    pub fn renders_array(self, array: &crate::SqlType) -> bool {
        matches!(self.implementation, Implementation::ArrayToString)
            && (array.enum_element().is_some() || array.domain_array_storage().is_some())
    }

    pub fn compares_arrays(self) -> bool {
        self.args == [Oid::ANYARRAY, Oid::ANYARRAY]
            && (self.comparison.is_some() || matches!(self.implementation, Implementation::ArrayPredicate(_)))
    }

    pub fn returns_set(self) -> bool {
        matches!(self.implementation, Implementation::Session(f) if f.returns_set())
    }

    pub fn accepts_arity(self, count: usize) -> bool {
        count == self.args.len() || (self.expands_variadic() && count > self.args.len())
            || (self.operator.is_none() && self.args.len().checked_sub(count)
                .is_some_and(|missing| missing <= trailing_defaults(self.oid).len()))
            || self.default_integer(count).is_some()
    }

    /// Materialize the trailing default before expression lowering so that
    /// the executor always sees the declared pg_proc signature.
    pub fn default_integer(self, supplied: usize) -> Option<i64> {
        match (self.implementation, supplied) {
            (Implementation::Session(SessionFunction::TerminateBackend), 1) => Some(0),
            _ => None,
        }
    }

    /// An operator always takes the arguments declared by pg_operator, even
    /// if the underlying function accepts variadic calls by name.
    pub fn expands_variadic(self) -> bool {
        self.operator.is_none() && self.variadic != Oid::INVALID
    }

    /// Expand the trailing variadic type after checking the call's arity.
    pub fn argument_type(self, index: usize) -> Oid {
        if self.expands_variadic() && index + 1 >= self.args.len() {
            self.variadic
        } else {
            self.args[index]
        }
    }
}

/// SQL-callable declarations, including unimplemented overloads. Internal
/// support signatures are reached through pg_aggregate instead.
pub fn routine(oid: Oid) -> Option<Routine> {
    procedure::signature(oid)?.routine()
}

impl super::builtins::ProcedureSignature {
    /// Resolve a declaration already selected by its position or OID.
    pub fn routine(&self) -> Option<Routine> {
        if self.support_only {
            return None;
        }
        Some(Routine {
            oid: self.oid,
            name: self.name(),
            implementation: procedure::implementation(self.oid),
            kind: self.kind,
            variadic: self.variadic,
            operator: None,
            args: self.args(),
            result: self.result,
            executable: self.executable,
            null_behavior: self.null_behavior,
            volatility: self.volatility,
            nullability: self.nullability,
            comparison: self.comparison,
        })
    }
}

/// regproc output is qualified for overloaded PostgreSQL names. A numeric
/// OID remains printable even when there is no corresponding pg_proc row.
pub fn procedure_label(oid: Oid) -> std::borrow::Cow<'static, str> {
    use std::borrow::Cow::{Borrowed, Owned};
    if oid == Oid::INVALID {
        return Borrowed("-");
    }
    let Some(name) = procedure::signature(oid).map(|p| p.name()) else {
        return Owned(oid.to_string());
    };
    let label = if super::identifier::unquoted(name) {
        Borrowed(name)
    } else {
        Owned(super::identifier::quote(name.into()))
    };
    // Some names have additional PostgreSQL overloads outside the local seed.
    if matches!(name, "char" | "varchar" | "numeric" | "unnest" | "pg_size_pretty"
        | "pow" | "power" | "generate_series" | "rank" | "array_agg" | "string_agg" | "array_to_string" | "bool" | "lower" | "upper")
        || procedure::PROCEDURES.iter().filter(|p| p.name() == name).nth(1).is_some()
    {
        Owned(format!("pg_catalog.{label}"))
    } else {
        label
    }
}

#[derive(Clone, Copy)]
pub enum CallName<'a> {
    Function(&'a str),
    Operator(&'a str),
}

#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct OutputBinding {
    pub position: usize,
    pub inout: bool,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FunctionNotice {
    pub parts: Vec<String>,
    pub arguments: Vec<super::NoticeArgument<usize>>,
}
