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

//! Implementations keyed by the procedure OIDs in the PostgreSQL 19 seed.
//! SQL names and signatures are resolved against the current database.

use super::Oid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Coercion {
    Implicit,
    Assignment,
    Explicit,
}

impl Coercion {
    pub fn code(self) -> &'static str {
        match self {
            Self::Implicit => "i",
            Self::Assignment => "a",
            Self::Explicit => "e",
        }
    }
}

/// A resolved pg_cast edge. Overload selection needs only its context.
/// Load a SQL function body only after selecting the coercion.
#[derive(Clone, Copy, Debug)]
pub struct CastRule {
    pub context: Coercion,
    pub sql_function: Option<Oid>,
}

pub struct Cast {
    pub oid: Oid,
    pub source: Oid,
    pub target: Oid,
    pub context: Coercion,
    pub function: Oid,
}

/// Builtin casts are stored in expressions as a pair of types. An array
/// conversion invokes the same procedure on each element.
pub fn builtin_cast_function(source: Oid, target: Oid) -> Option<Oid> {
    if source == target { return None; }
    let (source, target) = match (source.array_element(), target.array_element()) {
        (Some(from), Some(to)) => (from, to),
        _ => (source, target),
    };
    CASTS.iter().find(|c| c.source == source && c.target == target)
        .map(|c| c.function).filter(|&oid| oid != Oid::INVALID)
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
    10111: OID => REGROLE, Implicit, 0;
    10112: REGROLE => OID, Implicit, 0;
    10113: INT8 => REGROLE, Implicit, 1287;
    10114: INT2 => REGROLE, Implicit, 313;
    10115: INT4 => REGROLE, Implicit, 0;
    10116: REGROLE => INT8, Assignment, 1288;
    10117: REGROLE => INT4, Assignment, 0;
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
    10181: TIMESTAMPTZ => TIMESTAMP, Assignment, 2027;
    10049: REGPROC => REGPROCEDURE, Implicit, 0;
    10050: REGPROCEDURE => REGPROC, Implicit, 0;
    10051: OID => REGPROCEDURE, Implicit, 0;
    10052: REGPROCEDURE => OID, Implicit, 0;
    10055: INT4 => REGPROCEDURE, Implicit, 0;
    10057: REGPROCEDURE => INT4, Assignment, 0;
    10067: OID => REGOPERATOR, Implicit, 0;
    10068: REGOPERATOR => OID, Implicit, 0;
    10071: INT4 => REGOPERATOR, Implicit, 0;
    10073: REGOPERATOR => INT4, Assignment, 0;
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
    CurrentSchemas,
    Block { oid: Oid, strict: bool, returns_set: bool },
    ToJson(Option<Oid>),
    TrimBoth,
    TrimLeft,
    TrimRight,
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
    CurrentValue,
    SetValue,
    LastValue,
    EnumInput(Oid),
    DomainInput(Oid),
    RecordInput(Oid),
    BackendPid,
    CurrentSetting,
    SetConfig,
    IsBlocked,
}

impl Implementation {
    pub fn strict(self) -> bool {
        match self {
            Self::ArrayConcat | Self::ArrayRemove | Self::ArrayAgg | Self::StringAgg | Self::TypeOf | Self::TypeOfValue(_) => false,
            Self::Session(function) => function.strict(),
            _ => true,
        }
    }

    pub fn volatility(self) -> Volatility {
        match self {
            Self::Session(function) => function.volatility(),
            Self::ReferentialTrigger | Self::Random | Self::NextValue => Volatility::Volatile,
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
                ("location", Oid::TEXT), ("comment", Oid::TEXT)],
            _ => &[],
        }
    }

    pub fn returns_set(self) -> bool {
        matches!(self, Self::Block { returns_set: true, .. } | Self::OptionsToTable | Self::PartitionTree | Self::PartitionAncestors | Self::GenerateSeries | Self::Unnest(_) | Self::AvailableExtensions)
    }

    pub fn strict(self) -> bool {
        !matches!(self, Self::DomainInput(_) | Self::ConcatWs | Self::Format | Self::SetConfig | Self::FormatType | Self::Block { strict: false, .. })
    }

    pub fn volatility(self) -> Volatility {
        match self {
            Self::QuoteLiteral | Self::GenerateSeries | Self::Unnest(_) | Self::TrimLeft | Self::TrimRight | Self::TrimBoth | Self::StartsWith | Self::Replace | Self::PartitionRoot | Self::SizePretty => Volatility::Immutable,
            Self::SequenceData | Self::CurrentWalLsn | Self::SequenceLastValue | Self::CurrentValue | Self::SetValue | Self::LastValue | Self::Block { .. } | Self::PartitionAncestors | Self::SetConfig | Self::IsBlocked | Self::TableSize
            | Self::PartitionTree | Self::DatabaseSize | Self::DatabaseSizeByOid
            | Self::TablespaceSize | Self::TablespaceSizeByName => Volatility::Volatile,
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
    ReferentialTrigger,
    ArrayConcat,
    ArrayRemove,
    BooleanOutput,
    ArrayPredicate(ArrayPredicate),
    ArrayToString,
    ArrayUpper,
    ArrayLength,
    ArrayAgg,
    StringAgg,
    NullIf(super::Comparison),
    Concat,
    ConcatWithCast,
    IntegerToMoney,
    FormatInteger,
    RelationOid,
    NextValue,
    SerialSequence,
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
    BitAnd,
    BitOr,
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
}

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum Volatility {
    #[default]
    Immutable,
    Stable,
    Volatile,
}

impl Volatility {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Immutable => "i",
            Self::Stable => "s",
            Self::Volatile => "v",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Routine {
    /// Set by operator lookup, absent for a direct call to the same procedure.
    pub operator: Option<Oid>,
    pub oid: Oid,
    pub name: &'static str,
    pub args: &'static [Oid],
    pub result: Oid,
    pub implementation: Implementation,
}

impl Routine {
    /// PostgreSQL declares the final VARIADIC "any" parameter once in
    /// pg_proc. Expansion belongs to call resolution, never the stored row.
    pub fn variadic(self) -> Option<Oid> {
        match self.implementation {
            Implementation::Session(function) => self.args.get(function.variadic_start()?).copied(),
            _ => None,
        }
    }

    pub fn accepts_arity(self, count: usize) -> bool {
        count == self.args.len() || (count > self.args.len() && self.variadic().is_some())
    }

    pub fn argument(self, index: usize) -> Oid {
        self.args.get(index).copied().or_else(|| self.variadic()).unwrap_or(Oid::INVALID)
    }

    pub fn volatility(self) -> Volatility {
        // Timestamp conversion depends on the session time zone.
        if self.implementation == Implementation::Convert && self.args == [Oid::TIMESTAMPTZ]
            && self.result == Oid::TIMESTAMP
        {
            Volatility::Stable
        } else {
            self.implementation.volatility()
        }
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

macro_rules! routines {
    ($($id:literal: $name:ident($($arg:ident),*) -> $result:ident, $kind:ident $(($session:ident $(($value:expr))?))?;)+) => {
        pub const FUNCTIONS: &[Routine] = &[$(Routine {
            operator: None, oid: Oid($id), name: stringify!($name), args: &[$(Oid::$arg),*],
            result: Oid::$result, implementation: Implementation::$kind $((SessionFunction::$session $(($value))?))?,
        },)+];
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
    1598: random() -> FLOAT8, Random;
    6339: random(INT4,INT4) -> INT4, Random;
    6340: random(INT8,INT8) -> INT8, Random;
    3495: to_regclass(TEXT) -> REGCLASS, Session(ToRegclass);
    4093: to_regrole(TEXT) -> REGROLE, Session(ToRegrole);
    4086: to_regnamespace(TEXT) -> REGNAMESPACE, Session(ToRegnamespace);
    2335: array_agg(ANYNONARRAY) -> ANYARRAY, ArrayAgg;
    3538: string_agg(TEXT,TEXT) -> TEXT, StringAgg;
    3082: pg_available_extensions() -> RECORD, Session(AvailableExtensions);
    2331: unnest(ANYARRAY) -> ANYELEMENT, Session(Unnest(Oid::ANYARRAY));
    1403: current_schemas(BOOL) -> NAME_ARRAY, Session(CurrentSchemas);
    3176: to_json(ANYELEMENT) -> JSON, Session(ToJson(None));
    875: ltrim(TEXT,TEXT) -> TEXT, Session(TrimLeft);
    876: rtrim(TEXT,TEXT) -> TEXT, Session(TrimRight);
    881: ltrim(TEXT) -> TEXT, Session(TrimLeft);
    882: rtrim(TEXT) -> TEXT, Session(TrimRight);
    884: btrim(TEXT,TEXT) -> TEXT, Session(TrimBoth);
    885: btrim(TEXT) -> TEXT, Session(TrimBoth);
    3696: starts_with(TEXT,TEXT) -> BOOL, Session(StartsWith);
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
    2323: pg_tablespace_size(NAME) -> INT8, Session(TablespaceSizeByName);
    2168: pg_database_size(NAME) -> INT8, Session(DatabaseSize);
    2324: pg_database_size(OID) -> INT8, Session(DatabaseSizeByOid);
    3012: has_column_privilege(NAME,TEXT,TEXT,TEXT) -> BOOL, Session(ColumnPrivilege);
    3013: has_column_privilege(NAME,TEXT,INT2,TEXT) -> BOOL, Session(ColumnPrivilege);
    3014: has_column_privilege(NAME,OID,TEXT,TEXT) -> BOOL, Session(ColumnPrivilege);
    3015: has_column_privilege(NAME,OID,INT2,TEXT) -> BOOL, Session(ColumnPrivilege);
    3016: has_column_privilege(OID,TEXT,TEXT,TEXT) -> BOOL, Session(ColumnPrivilege);
    3017: has_column_privilege(OID,TEXT,INT2,TEXT) -> BOOL, Session(ColumnPrivilege);
    3018: has_column_privilege(OID,OID,TEXT,TEXT) -> BOOL, Session(ColumnPrivilege);
    3019: has_column_privilege(OID,OID,INT2,TEXT) -> BOOL, Session(ColumnPrivilege);
    3020: has_column_privilege(TEXT,TEXT,TEXT) -> BOOL, Session(ColumnPrivilege);
    3021: has_column_privilege(TEXT,INT2,TEXT) -> BOOL, Session(ColumnPrivilege);
    3022: has_column_privilege(OID,TEXT,TEXT) -> BOOL, Session(ColumnPrivilege);
    3023: has_column_privilege(OID,INT2,TEXT) -> BOOL, Session(ColumnPrivilege);
    3024: has_any_column_privilege(NAME,TEXT,TEXT) -> BOOL, Session(AnyColumnPrivilege);
    3025: has_any_column_privilege(NAME,OID,TEXT) -> BOOL, Session(AnyColumnPrivilege);
    3026: has_any_column_privilege(OID,TEXT,TEXT) -> BOOL, Session(AnyColumnPrivilege);
    3027: has_any_column_privilege(OID,OID,TEXT) -> BOOL, Session(AnyColumnPrivilege);
    3028: has_any_column_privilege(TEXT,TEXT) -> BOOL, Session(AnyColumnPrivilege);
    3029: has_any_column_privilege(OID,TEXT) -> BOOL, Session(AnyColumnPrivilege);
    6385: pg_get_acl(OID,OID,INT4) -> ACLITEM_ARRAY, Session(ObjectAcl);
    1922: has_table_privilege(NAME,TEXT,TEXT) -> BOOL, Session(TablePrivilege);
    1923: has_table_privilege(NAME,OID,TEXT) -> BOOL, Session(TablePrivilege);
    1924: has_table_privilege(OID,TEXT,TEXT) -> BOOL, Session(TablePrivilege);
    1925: has_table_privilege(OID,OID,TEXT) -> BOOL, Session(TablePrivilege);
    1926: has_table_privilege(TEXT,TEXT) -> BOOL, Session(TablePrivilege);
    1927: has_table_privilege(OID,TEXT) -> BOOL, Session(TablePrivilege);
    2181: has_sequence_privilege(NAME,TEXT,TEXT) -> BOOL, Session(SequencePrivilege);
    2182: has_sequence_privilege(NAME,OID,TEXT) -> BOOL, Session(SequencePrivilege);
    2183: has_sequence_privilege(OID,TEXT,TEXT) -> BOOL, Session(SequencePrivilege);
    2184: has_sequence_privilege(OID,OID,TEXT) -> BOOL, Session(SequencePrivilege);
    2185: has_sequence_privilege(TEXT,TEXT) -> BOOL, Session(SequencePrivilege);
    2186: has_sequence_privilege(OID,TEXT) -> BOOL, Session(SequencePrivilege);
    6427: pg_get_sequence_data(REGCLASS) -> RECORD, Session(SequenceData);
    2849: pg_current_wal_lsn() -> PG_LSN, Session(CurrentWalLsn);
    3078: pg_sequence_parameters(OID) -> RECORD, Session(SequenceParameters);
    4032: pg_sequence_last_value(REGCLASS) -> INT8, Session(SequenceLastValue);
    2250: has_database_privilege(NAME,TEXT,TEXT) -> BOOL, Session(DatabasePrivilege);
    2251: has_database_privilege(NAME,OID,TEXT) -> BOOL, Session(DatabasePrivilege);
    2252: has_database_privilege(OID,TEXT,TEXT) -> BOOL, Session(DatabasePrivilege);
    2253: has_database_privilege(OID,OID,TEXT) -> BOOL, Session(DatabasePrivilege);
    2254: has_database_privilege(TEXT,TEXT) -> BOOL, Session(DatabasePrivilege);
    2255: has_database_privilege(OID,TEXT) -> BOOL, Session(DatabasePrivilege);
    2268: has_schema_privilege(NAME,TEXT,TEXT) -> BOOL, Session(SchemaPrivilege);
    2269: has_schema_privilege(NAME,OID,TEXT) -> BOOL, Session(SchemaPrivilege);
    2270: has_schema_privilege(OID,TEXT,TEXT) -> BOOL, Session(SchemaPrivilege);
    2271: has_schema_privilege(OID,OID,TEXT) -> BOOL, Session(SchemaPrivilege);
    2272: has_schema_privilege(TEXT,TEXT) -> BOOL, Session(SchemaPrivilege);
    2273: has_schema_privilege(OID,TEXT) -> BOOL, Session(SchemaPrivilege);
    2256: has_function_privilege(NAME,TEXT,TEXT) -> BOOL, Session(FunctionPrivilege);
    2257: has_function_privilege(NAME,OID,TEXT) -> BOOL, Session(FunctionPrivilege);
    2258: has_function_privilege(OID,TEXT,TEXT) -> BOOL, Session(FunctionPrivilege);
    2259: has_function_privilege(OID,OID,TEXT) -> BOOL, Session(FunctionPrivilege);
    2260: has_function_privilege(TEXT,TEXT) -> BOOL, Session(FunctionPrivilege);
    2261: has_function_privilege(OID,TEXT) -> BOOL, Session(FunctionPrivilege);
    3138: has_type_privilege(NAME,TEXT,TEXT) -> BOOL, Session(TypePrivilege);
    3139: has_type_privilege(NAME,OID,TEXT) -> BOOL, Session(TypePrivilege);
    3140: has_type_privilege(OID,TEXT,TEXT) -> BOOL, Session(TypePrivilege);
    3141: has_type_privilege(OID,OID,TEXT) -> BOOL, Session(TypePrivilege);
    3142: has_type_privilege(TEXT,TEXT) -> BOOL, Session(TypePrivilege);
    3143: has_type_privilege(OID,TEXT) -> BOOL, Session(TypePrivilege);
    2705: pg_has_role(NAME,NAME,TEXT) -> BOOL, Session(HasRole);
    2706: pg_has_role(NAME,OID,TEXT) -> BOOL, Session(HasRole);
    2707: pg_has_role(OID,NAME,TEXT) -> BOOL, Session(HasRole);
    2708: pg_has_role(OID,OID,TEXT) -> BOOL, Session(HasRole);
    2709: pg_has_role(NAME,TEXT) -> BOOL, Session(HasRole);
    2710: pg_has_role(OID,TEXT) -> BOOL, Session(HasRole);
    3167: array_remove(ANYCOMPATIBLEARRAY,ANYCOMPATIBLE) -> ANYCOMPATIBLEARRAY, ArrayRemove;
    3059: concat_ws(TEXT,ANY) -> TEXT, Session(ConcatWs);
    3539: format(TEXT,ANY) -> TEXT, Session(Format);
    3540: format(TEXT) -> TEXT, Session(Format);
    1285: quote_literal(ANYELEMENT) -> TEXT, Session(QuoteLiteralAny);
    1283: quote_literal(TEXT) -> TEXT, Session(QuoteLiteral);
    2289: pg_options_to_table(TEXT_ARRAY) -> RECORD, Session(OptionsToTable);
    2098: pg_get_functiondef(OID) -> TEXT, Session(FunctionDefinition);
    3425: pg_partition_ancestors(REGCLASS) -> REGCLASS, Session(PartitionAncestors);
    3352: pg_get_partkeydef(OID) -> TEXT, Session(PartitionKey);
    3408: pg_get_partition_constraintdef(OID) -> TEXT, Session(PartitionConstraint);
    3842: pg_relation_is_updatable(REGCLASS,BOOL) -> INT4, Session(RelationIsUpdatable);
    3843: pg_column_is_updatable(REGCLASS,INT2,BOOL) -> BOOL, Session(ColumnIsUpdatable);
    3424: pg_partition_root(REGCLASS) -> REGCLASS, Session(PartitionRoot);
    6121: pg_relation_is_publishable(REGCLASS) -> BOOL, Session(Publishable);
    395: array_to_string(ANYARRAY,TEXT) -> TEXT, ArrayToString;
    2176: array_length(ANYARRAY,INT4) -> INT4, ArrayLength;
    2081: pg_function_is_visible(OID) -> BOOL, Session(FunctionVisible);
    2162: pg_get_function_arguments(OID) -> TEXT, Session(FunctionArguments);
    2165: pg_get_function_result(OID) -> TEXT, Session(FunctionResult);
    1573: pg_get_ruledef(OID) -> TEXT, Session(RuleDefinition);
    2504: pg_get_ruledef(OID,BOOL) -> TEXT, Session(RuleDefinition);
    1215: obj_description(OID,NAME) -> TEXT, Session(ObjectDescription);
    1348: obj_description(OID) -> TEXT, Session(ObjectDescription);
    1216: col_description(OID,INT4) -> TEXT, Session(ColumnDescription);
    2997: pg_table_size(REGCLASS) -> INT8, Session(TableSize);
    2999: pg_relation_filenode(REGCLASS) -> OID, Session(RelationFilenode);
    3454: pg_filenode_relation(OID, OID) -> REGCLASS, Session(FilenodeRelation);
    2288: pg_size_pretty(INT8) -> TEXT, Session(SizePretty);
    1597: pg_encoding_to_char(INT4) -> NAME, Session(EncodingName);
    2092: array_upper(ANYARRAY,INT4) -> INT4, ArrayUpper;
    3415: pg_get_statisticsobjdef(OID) -> TEXT, Session(StatisticsDefinition);
    6173: pg_get_statisticsobjdef_expressions(OID) -> TEXT_ARRAY, Session(StatisticsExpressions);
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
    5071: xid(XID8) -> XID, Convert;
    2026: pg_backend_pid() -> INT4, Session(BackendPid);
    2077: current_setting(TEXT) -> TEXT, Session(CurrentSetting);
    3294: current_setting(TEXT,BOOL) -> TEXT, Session(CurrentSetting);
    2078: set_config(TEXT,TEXT,BOOL) -> TEXT, Session(SetConfig);
    3378: pg_isolation_test_session_is_blocked(INT4,INT4_ARRAY) -> BOOL, Session(IsBlocked);
    1619: pg_typeof(ANY) -> REGTYPE, TypeOf;
    2024: timestamp(DATE) -> TIMESTAMP, Convert;
    2027: timestamp(TIMESTAMPTZ) -> TIMESTAMP, Convert;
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
        oid: Oid(oid),
        name,
        args: &[Oid::ANYARRAY, Oid::ANYARRAY],
        result: Oid::BOOL,
        implementation: Implementation::ArrayPredicate(op),
    }
}

const ARRAY_CONCAT: Routine = Routine {
    operator: None,
    oid: Oid(383),
    name: "array_cat",
    args: &[Oid::ANYCOMPATIBLEARRAY, Oid::ANYCOMPATIBLEARRAY],
    result: Oid::ANYCOMPATIBLEARRAY,
    implementation: Implementation::ArrayConcat,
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
    let Some(name) = routine(oid).map(|p| p.name) else {
        return Owned(oid.to_string());
    };
    let label = if super::identifier::unquoted(name) {
        Borrowed(name)
    } else {
        Owned(super::identifier::quote(name.into()))
    };
    // Some names have additional PostgreSQL overloads outside the local seed.
    if matches!(name, "char" | "varchar" | "numeric" | "unnest" | "pg_size_pretty"
        | "generate_series" | "array_agg" | "string_agg" | "array_to_string" | "bool" | "lower" | "upper")
        || FUNCTIONS.iter().filter(|p| p.name == name).nth(1).is_some()
    {
        Owned(format!("pg_catalog.{label}"))
    } else {
        label
    }
}

const fn integer_binary(oid: u32, name: &'static str, args: &'static [Oid; 2], implementation: Implementation) -> Routine {
    Routine { operator: None, oid: Oid(oid), name, args, result: args[0], implementation }
}

/// All operator procedures, shared by bootstrap, binding and stored queries.
pub fn operators() -> impl Iterator<Item = (Oid, &'static str, Routine)> {
    super::OPERATORS.iter().map(|op| (op.oid, op.operation.symbol(), Routine::from(op)))
        .chain(ARITHMETIC.iter().map(|(oid,op,p)| (*oid,op.symbol(),*p)))
        .chain([(Oid(654), "||", CONCAT), (Oid(375), "||", ARRAY_CONCAT),
            (Oid(2779), "||", TEXT_ANY_CAT), (Oid(2780), "||", ANY_TEXT_CAT)])
        .chain([
            (Oid(1874), "&", integer_binary(1892, "int2and", &[Oid::INT2; 2], Implementation::BitAnd)),
            (Oid(1875), "|", integer_binary(1893, "int2or", &[Oid::INT2; 2], Implementation::BitOr)),
            (Oid(1880), "&", integer_binary(1898, "int4and", &[Oid::INT4; 2], Implementation::BitAnd)),
            (Oid(1881), "|", integer_binary(1899, "int4or", &[Oid::INT4; 2], Implementation::BitOr)),
            (Oid(1886), "&", integer_binary(1904, "int8and", &[Oid::INT8; 2], Implementation::BitAnd)),
            (Oid(1887), "|", integer_binary(1905, "int8or", &[Oid::INT8; 2], Implementation::BitOr)),
            (Oid(2750), "&&", array_predicate(2747, "arrayoverlap", ArrayPredicate::Overlap)),
            (Oid(2751), "@>", array_predicate(2748, "arraycontains", ArrayPredicate::Contains)),
            (Oid(2752), "<@", array_predicate(2749, "arraycontained", ArrayPredicate::ContainedBy)),
        ])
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
