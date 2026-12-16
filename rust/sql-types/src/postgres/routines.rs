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

use super::{Builtin, Oid};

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

pub struct Cast {
    pub oid: Oid,
    pub source: Builtin,
    pub target: Builtin,
    pub context: Coercion,
    pub function: Oid,
}

macro_rules! casts {
    ($($oid:literal: $from:ident => $to:ident, $context:ident, $proc:literal;)+) => {
        pub const CASTS: &[Cast] = &[$(Cast {
            oid: Oid($oid), source: Builtin::$from, target: Builtin::$to,
            context: Coercion::$context, function: Oid($proc),
        },)+];
    }
}

casts! {
    10000: Int8 => Int2, Assignment, 714;
    10001: Int8 => Int4, Assignment, 480;
    10002: Int8 => Float4, Implicit, 652;
    10003: Int8 => Float8, Implicit, 482;
    10004: Int8 => Numeric, Implicit, 1781;
    10005: Int2 => Int8, Implicit, 754;
    10006: Int2 => Int4, Implicit, 313;
    10007: Int2 => Float4, Implicit, 236;
    10008: Int2 => Float8, Implicit, 235;
    10009: Int2 => Numeric, Implicit, 1782;
    10010: Int4 => Int8, Implicit, 481;
    10011: Int4 => Int2, Assignment, 314;
    10012: Int4 => Float4, Implicit, 318;
    10013: Int4 => Float8, Implicit, 316;
    10014: Int4 => Numeric, Implicit, 1740;
    10015: Float4 => Int8, Assignment, 653;
    10016: Float4 => Int2, Assignment, 238;
    10017: Float4 => Int4, Assignment, 319;
    10018: Float4 => Float8, Implicit, 311;
    10019: Float4 => Numeric, Assignment, 1742;
    10020: Float8 => Int8, Assignment, 483;
    10021: Float8 => Int2, Assignment, 237;
    10022: Float8 => Int4, Assignment, 317;
    10023: Float8 => Float4, Assignment, 312;
    10024: Float8 => Numeric, Assignment, 1743;
    10025: Numeric => Int8, Assignment, 1779;
    10026: Numeric => Int2, Assignment, 1783;
    10027: Numeric => Int4, Assignment, 1744;
    10028: Numeric => Float4, Implicit, 1745;
    10029: Numeric => Float8, Implicit, 1746;
    10032: Int4 => Money, Assignment, 3811;
    10033: Int8 => Money, Assignment, 3812;
    10034: Int4 => Bool, Explicit, 2557;
    10035: Bool => Int4, Explicit, 2558;
    10036: Xid8 => Xid, Explicit, 5071;
    10037: Int8 => Oid, Implicit, 1287;
    10038: Int2 => Oid, Implicit, 313;
    10039: Int4 => Oid, Implicit, 0;
    10040: Oid => Int8, Assignment, 1288;
    10041: Oid => Int4, Assignment, 0;
    10208: Regproc => Regprocedure, Implicit, 0;
    10209: Regprocedure => Regproc, Implicit, 0;
    10200: Oid => Regprocedure, Implicit, 0;
    10201: Regprocedure => Oid, Implicit, 0;
    10202: Int4 => Regprocedure, Implicit, 0;
    10203: Regprocedure => Int4, Assignment, 0;
    10204: Oid => Regoperator, Implicit, 0;
    10205: Regoperator => Oid, Implicit, 0;
    10206: Int4 => Regoperator, Implicit, 0;
    10207: Regoperator => Int4, Assignment, 0;
    10042: Oid => Regproc, Implicit, 0;
    10043: Regproc => Oid, Implicit, 0;
    10044: Int8 => Regproc, Implicit, 1287;
    10045: Int2 => Regproc, Implicit, 313;
    10046: Int4 => Regproc, Implicit, 0;
    10047: Regproc => Int8, Assignment, 1288;
    10048: Regproc => Int4, Assignment, 0;
    10074: Oid => Regclass, Implicit, 0;
    10075: Regclass => Oid, Implicit, 0;
    10076: Int8 => Regclass, Implicit, 1287;
    10077: Int2 => Regclass, Implicit, 313;
    10078: Int4 => Regclass, Implicit, 0;
    10079: Regclass => Int8, Assignment, 1288;
    10080: Regclass => Int4, Assignment, 0;
    10118: Oid => Regnamespace, Implicit, 0;
    10119: Regnamespace => Oid, Implicit, 0;
    10120: Int8 => Regnamespace, Implicit, 1287;
    10121: Int2 => Regnamespace, Implicit, 313;
    10122: Int4 => Regnamespace, Implicit, 0;
    10123: Regnamespace => Int8, Assignment, 1288;
    10124: Regnamespace => Int4, Assignment, 0;
    10088: Oid => Regtype, Implicit, 0;
    10089: Regtype => Oid, Implicit, 0;
    10090: Int8 => Regtype, Implicit, 1287;
    10091: Int2 => Regtype, Implicit, 313;
    10092: Int4 => Regtype, Implicit, 0;
    10093: Regtype => Int8, Assignment, 1288;
    10094: Regtype => Int4, Assignment, 0;
    10109: Text => Regclass, Implicit, 1079;
    10110: Varchar => Regclass, Implicit, 1079;
    10137: Text => Bpchar, Implicit, 0;
    10138: Text => Varchar, Implicit, 0;
    10139: Bpchar => Text, Implicit, 401;
    10140: Bpchar => Varchar, Implicit, 401;
    10141: Varchar => Text, Implicit, 0;
    10142: Varchar => Bpchar, Implicit, 0;
    10143: Char => Text, Implicit, 946;
    10144: Char => Bpchar, Assignment, 860;
    10145: Char => Varchar, Assignment, 946;
    10146: Name => Text, Implicit, 406;
    10147: Name => Bpchar, Assignment, 408;
    10148: Name => Varchar, Assignment, 1401;
    10149: Text => Char, Assignment, 944;
    10150: Bpchar => Char, Assignment, 944;
    10151: Varchar => Char, Assignment, 944;
    10152: Text => Name, Implicit, 407;
    10153: Bpchar => Name, Implicit, 409;
    10154: Varchar => Name, Implicit, 1400;
    10155: Int2 => Bytea, Explicit, 6367;
    10156: Int4 => Bytea, Explicit, 6368;
    10157: Int8 => Bytea, Explicit, 6369;
    10158: Bytea => Int2, Explicit, 6370;
    10159: Bytea => Int4, Explicit, 6371;
    10160: Bytea => Int8, Explicit, 6372;
    10163: Char => Int4, Explicit, 77;
    10164: Int4 => Char, Explicit, 78;
    10181: TimestampTz => Timestamp, Assignment, 2027;
    10211: Bool => Text, Assignment, 2971;
    10216: Bool => Varchar, Assignment, 2971;
    10221: Bool => Bpchar, Assignment, 2971;
    10224: Bpchar => Bpchar, Implicit, 668;
    10225: Varchar => Varchar, Implicit, 669;
    10233: Numeric => Numeric, Implicit, 1703;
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
    ObjectName(Builtin),
    ObjectId(Builtin),
    ToRegclass,
    ToRegnamespace,
    PartitionRoot,
    PartitionKey,
    PartitionConstraint,
    GenerateSeries,
    AvailableExtensions,
    Unnest(Builtin),
    CurrentSchemas,
    Block { oid: Oid, strict: bool },
    ToJson(Option<super::TypeRef>),
    TrimBoth,
    TrimLeft,
    TrimRight,
    StartsWith,
    Replace,
    PartitionTree,
    PartitionAncestors,
    Publishable,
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
    DatabaseSize,
    DatabasePrivilege,
    HasRole,
    RemoveTextElement,
    ConcatWs,
    Format,
    FunctionDefinition,
    QuoteLiteral,
    OptionsToTable,
    FormatType,
    IndexDef,
    ConstraintDef,
    TriggerDef,
    ExpressionDef,
    CurrentSchema,
    CurrentXactId,
    EnumInput(Oid),
    BackendPid,
    CurrentSetting,
    SetConfig,
    IsBlocked,
}

impl Implementation {
    pub fn strict(self) -> bool {
        match self {
            Self::ArrayConcat | Self::ArrayAgg | Self::StringAgg | Self::TypeOf | Self::TypeOfValue(_) => false,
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
    /// OUT columns of set functions, in declaration order.
    pub fn output_fields(self) -> &'static [(&'static str, Builtin)] {
        match self {
            Self::OptionsToTable => &[("option_name", Builtin::Text), ("option_value", Builtin::Text)],
            Self::PartitionTree => &[
                ("relid", Builtin::Regclass), ("parentrelid", Builtin::Regclass),
                ("isleaf", Builtin::Bool), ("level", Builtin::Int4),
            ],
            Self::PartitionAncestors => &[("relid", Builtin::Regclass)],
            Self::AvailableExtensions => &[("name", Builtin::Name), ("default_version", Builtin::Text),
                ("location", Builtin::Text), ("comment", Builtin::Text)],
            _ => &[],
        }
    }

    pub fn returns_set(self) -> bool {
        matches!(self, Self::OptionsToTable | Self::PartitionTree | Self::PartitionAncestors | Self::GenerateSeries | Self::Unnest(_) | Self::AvailableExtensions)
    }

    pub fn strict(self) -> bool {
        !matches!(self, Self::RemoveTextElement | Self::ConcatWs | Self::Format | Self::SetConfig | Self::FormatType | Self::Block { strict: false, .. })
    }

    pub fn volatility(self) -> Volatility {
        match self {
            Self::GenerateSeries | Self::Unnest(_) | Self::TrimLeft | Self::TrimRight | Self::TrimBoth | Self::StartsWith | Self::Replace | Self::PartitionRoot | Self::SizePretty => Volatility::Immutable,
            Self::Block { .. } | Self::PartitionAncestors | Self::SetConfig | Self::IsBlocked | Self::TableSize => Volatility::Volatile,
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
    pub args: &'static [Builtin],
    pub result: Builtin,
    pub implementation: Implementation,
}

impl From<&'static super::Operator> for Routine {
    fn from(op: &'static super::Operator) -> Self {
        Self {
            operator: None,
            oid: op.proc_oid,
            name: op.function,
            args: &op.operands,
            result: Builtin::Bool,
            implementation: Implementation::Compare(op.operation),
        }
    }
}

macro_rules! routines {
    ($($id:literal: $name:ident($($arg:ident),*) -> $result:ident, $kind:ident $(($session:ident $(($value:expr))?))?;)+) => {
        pub const FUNCTIONS: &[Routine] = &[$(Routine {
            operator: None, oid: Oid($id), name: stringify!($name), args: &[$(Builtin::$arg),*],
            result: Builtin::$result, implementation: Implementation::$kind $((SessionFunction::$session $(($value))?))?,
        },)+];
    }
}

routines! {
    1644: RI_FKey_check_ins() -> Trigger, ReferentialTrigger;
    1645: RI_FKey_check_upd() -> Trigger, ReferentialTrigger;
    1646: RI_FKey_cascade_del() -> Trigger, ReferentialTrigger;
    1647: RI_FKey_cascade_upd() -> Trigger, ReferentialTrigger;
    1648: RI_FKey_restrict_del() -> Trigger, ReferentialTrigger;
    1649: RI_FKey_restrict_upd() -> Trigger, ReferentialTrigger;
    1650: RI_FKey_setnull_del() -> Trigger, ReferentialTrigger;
    1651: RI_FKey_setnull_upd() -> Trigger, ReferentialTrigger;
    1652: RI_FKey_setdefault_del() -> Trigger, ReferentialTrigger;
    1653: RI_FKey_setdefault_upd() -> Trigger, ReferentialTrigger;
    1654: RI_FKey_noaction_del() -> Trigger, ReferentialTrigger;
    1655: RI_FKey_noaction_upd() -> Trigger, ReferentialTrigger;
    3811: money(Int4) -> Money, IntegerToMoney;
    3812: money(Int8) -> Money, IntegerToMoney;
    1773: to_char(Int4,Text) -> Text, FormatInteger;
    1774: to_char(Int8,Text) -> Text, FormatInteger;
    1640: pg_get_viewdef(Text) -> Text, ViewDefinition;
    1641: pg_get_viewdef(Oid) -> Text, ViewDefinition;
    2505: pg_get_viewdef(Text,Bool) -> Text, ViewDefinition;
    2506: pg_get_viewdef(Oid,Bool) -> Text, ViewDefinition;
    3159: pg_get_viewdef(Oid,Int4) -> Text, ViewDefinition;
    1598: random() -> Float8, Random;
    6339: random(Int4,Int4) -> Int4, Random;
    6340: random(Int8,Int8) -> Int8, Random;
    3495: to_regclass(Text) -> Regclass, Session(ToRegclass);
    4086: to_regnamespace(Text) -> Regnamespace, Session(ToRegnamespace);
    2335: array_agg(AnyNonArray) -> AnyArray, ArrayAgg;
    3538: string_agg(Text,Text) -> Text, StringAgg;
    3082: pg_available_extensions() -> Record, Session(AvailableExtensions);
    2331: unnest(AnyArray) -> AnyElement, Session(Unnest(Builtin::AnyArray));
    1403: current_schemas(Bool) -> NameArray, Session(CurrentSchemas);
    3176: to_json(AnyElement) -> Json, Session(ToJson(None));
    875: ltrim(Text,Text) -> Text, Session(TrimLeft);
    876: rtrim(Text,Text) -> Text, Session(TrimRight);
    881: ltrim(Text) -> Text, Session(TrimLeft);
    882: rtrim(Text) -> Text, Session(TrimRight);
    884: btrim(Text,Text) -> Text, Session(TrimBoth);
    885: btrim(Text) -> Text, Session(TrimBoth);
    3696: starts_with(Text,Text) -> Bool, Session(StartsWith);
    2087: replace(Text,Text,Text) -> Text, Session(Replace);
    1067: generate_series(Int4,Int4) -> Int4, Session(GenerateSeries);
    3423: pg_partition_tree(Regclass) -> Record, Session(PartitionTree);
    3166: pg_size_pretty(Numeric) -> Text, Session(SizePretty);
    3425: pg_partition_ancestors(Regclass) -> Regclass, Session(PartitionAncestors);
    3352: pg_get_partkeydef(Oid) -> Text, Session(PartitionKey);
    3408: pg_get_partition_constraintdef(Oid) -> Text, Session(PartitionConstraint);
    3424: pg_partition_root(Regclass) -> Regclass, Session(PartitionRoot);
    6121: pg_relation_is_publishable(Regclass) -> Bool, Session(Publishable);
    395: array_to_string(AnyArray,Text) -> Text, ArrayToString;
    2176: array_length(AnyArray,Int4) -> Int4, ArrayLength;
    2081: pg_function_is_visible(Oid) -> Bool, Session(FunctionVisible);
    2162: pg_get_function_arguments(Oid) -> Text, Session(FunctionArguments);
    2165: pg_get_function_result(Oid) -> Text, Session(FunctionResult);
    1573: pg_get_ruledef(Oid) -> Text, Session(RuleDefinition);
    2504: pg_get_ruledef(Oid,Bool) -> Text, Session(RuleDefinition);
    1215: obj_description(Oid,Name) -> Text, Session(ObjectDescription);
    1348: obj_description(Oid) -> Text, Session(ObjectDescription);
    1216: col_description(Oid,Int4) -> Text, Session(ColumnDescription);
    2997: pg_table_size(Regclass) -> Int8, Session(TableSize);
    2999: pg_relation_filenode(Regclass) -> Oid, Session(RelationFilenode);
    3454: pg_filenode_relation(Oid, Oid) -> Regclass, Session(FilenodeRelation);
    2288: pg_size_pretty(Int8) -> Text, Session(SizePretty);
    1597: pg_encoding_to_char(Int4) -> Name, Session(EncodingName);
    2092: array_upper(AnyArray,Int4) -> Int4, ArrayUpper;
    6174: pg_get_statisticsobjdef_columns(Oid) -> Text, Session(StatisticsColumns);
    89: version() -> Text, Session(Version);
    745: current_user() -> Name, Session(User);
    746: session_user() -> Name, Session(SessionUser);
    861: current_database() -> Name, Session(Database);
    1081: format_type(Oid,Int4) -> Text, Session(FormatType);
    1642: pg_get_userbyid(Oid) -> Name, Session(UserById);
    2079: pg_table_is_visible(Oid) -> Bool, Session(TableVisible);
    2082: pg_operator_is_visible(Oid) -> Bool, Session(CatalogVisible(Oid(2617)));
    2083: pg_opclass_is_visible(Oid) -> Bool, Session(CatalogVisible(Oid(2616)));
    3829: pg_opfamily_is_visible(Oid) -> Bool, Session(CatalogVisible(Oid(2753)));
    2093: pg_conversion_is_visible(Oid) -> Bool, Session(CatalogVisible(Oid(2607)));
    3403: pg_statistics_obj_is_visible(Oid) -> Bool, Session(CatalogVisible(Oid(3381)));
    3756: pg_ts_parser_is_visible(Oid) -> Bool, Session(CatalogVisible(Oid(3601)));
    3757: pg_ts_dict_is_visible(Oid) -> Bool, Session(CatalogVisible(Oid(3600)));
    3768: pg_ts_template_is_visible(Oid) -> Bool, Session(CatalogVisible(Oid(3764)));
    3758: pg_ts_config_is_visible(Oid) -> Bool, Session(CatalogVisible(Oid(3602)));
    3815: pg_collation_is_visible(Oid) -> Bool, Session(CatalogVisible(Oid(3456)));
    1993: shobj_description(Oid,Name) -> Text, Session(SharedDescription);
    1039: getdatabaseencoding() -> Name, Session(DatabaseEncoding);
    1264: pg_char_to_encoding(Name) -> Int4, Session(EncodingId);
    3778: pg_tablespace_location(Oid) -> Text, Session(TablespaceLocation);
    2322: pg_tablespace_size(Oid) -> Int8, Session(TablespaceSize);
    2168: pg_database_size(Name) -> Int8, Session(DatabaseSize);
    2254: has_database_privilege(Text,Text) -> Bool, Session(DatabasePrivilege);
    2709: pg_has_role(Name,Text) -> Bool, Session(HasRole);
    3167: array_remove(TextArray,Text) -> TextArray, Session(RemoveTextElement);
    3059: concat_ws(Text,Text,Text,Text) -> Text, Session(ConcatWs);
    3539: format(Text,Text) -> Text, Session(Format);
    8101: format(Text,Text,Text) -> Text, Session(Format);
    8102: format(Text,Text,Regclass) -> Text, Session(Format);
    1283: quote_literal(Text) -> Text, Session(QuoteLiteral);
    2289: pg_options_to_table(TextArray) -> Record, Session(OptionsToTable);
    2098: pg_get_functiondef(Oid) -> Text, Session(FunctionDefinition);
    2080: pg_type_is_visible(Oid) -> Bool, Session(TypeVisible);
    1643: pg_get_indexdef(Oid) -> Text, Session(IndexDef);
    2507: pg_get_indexdef(Oid,Int4,Bool) -> Text, Session(IndexDef);
    1662: pg_get_triggerdef(Oid) -> Text, Session(TriggerDef);
    2730: pg_get_triggerdef(Oid,Bool) -> Text, Session(TriggerDef);
    1387: pg_get_constraintdef(Oid) -> Text, Session(ConstraintDef);
    2508: pg_get_constraintdef(Oid,Bool) -> Text, Session(ConstraintDef);
    1716: pg_get_expr(PgNodeTree,Oid) -> Text, Session(ExpressionDef);
    2509: pg_get_expr(PgNodeTree,Oid,Bool) -> Text, Session(ExpressionDef);
    1402: current_schema() -> Name, Session(CurrentSchema);
    5059: pg_current_xact_id() -> Xid8, Session(CurrentXactId);
    5071: xid(Xid8) -> Xid, Convert;
    2026: pg_backend_pid() -> Int4, Session(BackendPid);
    2077: current_setting(Text) -> Text, Session(CurrentSetting);
    3294: current_setting(Text,Bool) -> Text, Session(CurrentSetting);
    2078: set_config(Text,Text,Bool) -> Text, Session(SetConfig);
    3378: pg_isolation_test_session_is_blocked(Int4,Int4Array) -> Bool, Session(IsBlocked);
    1619: pg_typeof(Any) -> Regtype, TypeOf;
    714: int2(Int8) -> Int2, Convert;
    480: int4(Int8) -> Int4, Convert;
    652: float4(Int8) -> Float4, Convert;
    482: float8(Int8) -> Float8, Convert;
    1781: numeric(Int8) -> Numeric, Convert;
    754: int8(Int2) -> Int8, Convert;
    313: int4(Int2) -> Int4, Convert;
    236: float4(Int2) -> Float4, Convert;
    235: float8(Int2) -> Float8, Convert;
    1782: numeric(Int2) -> Numeric, Convert;
    481: int8(Int4) -> Int8, Convert;
    314: int2(Int4) -> Int2, Convert;
    318: float4(Int4) -> Float4, Convert;
    316: float8(Int4) -> Float8, Convert;
    1740: numeric(Int4) -> Numeric, Convert;
    653: int8(Float4) -> Int8, Convert;
    238: int2(Float4) -> Int2, Convert;
    319: int4(Float4) -> Int4, Convert;
    311: float8(Float4) -> Float8, Convert;
    1742: numeric(Float4) -> Numeric, Convert;
    483: int8(Float8) -> Int8, Convert;
    237: int2(Float8) -> Int2, Convert;
    317: int4(Float8) -> Int4, Convert;
    312: float4(Float8) -> Float4, Convert;
    1743: numeric(Float8) -> Numeric, Convert;
    1779: int8(Numeric) -> Int8, Convert;
    1783: int2(Numeric) -> Int2, Convert;
    1744: int4(Numeric) -> Int4, Convert;
    1745: float4(Numeric) -> Float4, Convert;
    1746: float8(Numeric) -> Float8, Convert;
    2557: bool(Int4) -> Bool, Convert;
    2558: int4(Bool) -> Int4, Convert;
    1079: regclass(Text) -> Regclass, RelationOid;
    1574: nextval(Regclass) -> Int8, NextValue;
    1665: pg_get_serial_sequence(Text,Text) -> Text, SerialSequence;
    1287: oid(Int8) -> Oid, Convert;
    1288: int8(Oid) -> Int8, Convert;
    401: text(Bpchar) -> Text, Convert;
    946: text(Char) -> Text, Convert;
    860: bpchar(Char) -> Bpchar, Convert;
    406: text(Name) -> Text, Convert;
    408: bpchar(Name) -> Bpchar, Convert;
    1401: varchar(Name) -> Varchar, Convert;
    944: char(Text) -> Char, Convert;
    407: name(Text) -> Name, Convert;
    409: name(Bpchar) -> Name, Convert;
    1400: name(Varchar) -> Name, Convert;
    6367: bytea(Int2) -> Bytea, Convert;
    6368: bytea(Int4) -> Bytea, Convert;
    6369: bytea(Int8) -> Bytea, Convert;
    6370: int2(Bytea) -> Int2, Convert;
    6371: int4(Bytea) -> Int4, Convert;
    6372: int8(Bytea) -> Int8, Convert;
    77: int4(Char) -> Int4, Convert;
    78: char(Int4) -> Char, Convert;
    2971: text(Bool) -> Text, Convert;
    668: bpchar(Bpchar, Int4, Bool) -> Bpchar, Convert;
    669: varchar(Varchar, Int4, Bool) -> Varchar, Convert;
    1703: numeric(Numeric, Int4) -> Numeric, Convert;
    720: octet_length(Bytea) -> Int4, Octets;
    1282: quote_ident(Text) -> Text, QuoteIdent;
    870: lower(Text) -> Text, Lower;
    871: upper(Text) -> Text, Upper;
    877: substr(Text,Int4,Int4) -> Text, Substring;
    883: substr(Text,Int4) -> Text, Substring;
    936: substring(Text,Int4,Int4) -> Text, Substring;
    937: substring(Text,Int4) -> Text, Substring;
    1317: length(Text) -> Int4, Length;
    1318: length(Bpchar) -> Int4, Length;
    1372: char_length(Bpchar) -> Int4, Length;
    1374: octet_length(Text) -> Int4, Octets;
    1375: octet_length(Bpchar) -> Int4, Octets;
    1381: char_length(Text) -> Int4, Length;
    1342: round(Float8) -> Float8, Round;
    1343: trunc(Float8) -> Float8, Trunc;
    1706: sign(Numeric) -> Numeric, Sign;
    1707: round(Numeric, Int4) -> Numeric, Round;
    1708: round(Numeric) -> Numeric, Round;
    1709: trunc(Numeric, Int4) -> Numeric, Trunc;
    1710: trunc(Numeric) -> Numeric, Trunc;
    1711: ceil(Numeric) -> Numeric, Ceil;
    1712: floor(Numeric) -> Numeric, Floor;
    2167: ceiling(Numeric) -> Numeric, Ceil;
    2308: ceil(Float8) -> Float8, Ceil;
    2309: floor(Float8) -> Float8, Floor;
    2310: sign(Float8) -> Float8, Sign;
    2320: ceiling(Float8) -> Float8, Ceil;
    1394: abs(Float4) -> Float4, Abs;
    1395: abs(Float8) -> Float8, Abs;
    1396: abs(Int8) -> Int8, Abs;
    1397: abs(Int4) -> Int4, Abs;
    1398: abs(Int2) -> Int2, Abs;
    1705: abs(Numeric) -> Numeric, Abs;
    2010: length(Bytea) -> Int4, Length;
}

macro_rules! arithmetic {
    ($($oid:literal: $op:ident($l:ident, $r:ident) -> $ret:ident, $proc:literal, $name:ident;)+) => {
        pub const ARITHMETIC: &[(Oid, Arithmetic, Routine)] = &[$((
            Oid($oid), Arithmetic::$op, Routine {
                operator: None, oid: Oid($proc), name: stringify!($name), args: &[Builtin::$l, Builtin::$r],
                result: Builtin::$ret, implementation: Implementation::Arithmetic(Arithmetic::$op),
            },
        ),)+];
    }
}

arithmetic! {
    439: Modulo(Int8, Int8) -> Int8, 945, int8mod;
    514: Multiply(Int4, Int4) -> Int4, 141, int4mul;
    526: Multiply(Int2, Int2) -> Int2, 152, int2mul;
    527: Divide(Int2, Int2) -> Int2, 153, int2div;
    528: Divide(Int4, Int4) -> Int4, 154, int4div;
    529: Modulo(Int2, Int2) -> Int2, 155, int2mod;
    530: Modulo(Int4, Int4) -> Int4, 156, int4mod;
    544: Multiply(Int2, Int4) -> Int4, 170, int24mul;
    545: Multiply(Int4, Int2) -> Int4, 171, int42mul;
    546: Divide(Int2, Int4) -> Int4, 172, int24div;
    547: Divide(Int4, Int2) -> Int4, 173, int42div;
    550: Add(Int2, Int2) -> Int2, 176, int2pl;
    551: Add(Int4, Int4) -> Int4, 177, int4pl;
    552: Add(Int2, Int4) -> Int4, 178, int24pl;
    553: Add(Int4, Int2) -> Int4, 179, int42pl;
    554: Subtract(Int2, Int2) -> Int2, 180, int2mi;
    555: Subtract(Int4, Int4) -> Int4, 181, int4mi;
    556: Subtract(Int2, Int4) -> Int4, 182, int24mi;
    557: Subtract(Int4, Int2) -> Int4, 183, int42mi;
    684: Add(Int8, Int8) -> Int8, 463, int8pl;
    685: Subtract(Int8, Int8) -> Int8, 464, int8mi;
    686: Multiply(Int8, Int8) -> Int8, 465, int8mul;
    687: Divide(Int8, Int8) -> Int8, 466, int8div;
    688: Add(Int8, Int4) -> Int8, 1274, int84pl;
    689: Subtract(Int8, Int4) -> Int8, 1275, int84mi;
    690: Multiply(Int8, Int4) -> Int8, 1276, int84mul;
    691: Divide(Int8, Int4) -> Int8, 1277, int84div;
    692: Add(Int4, Int8) -> Int8, 1278, int48pl;
    693: Subtract(Int4, Int8) -> Int8, 1279, int48mi;
    694: Multiply(Int4, Int8) -> Int8, 1280, int48mul;
    695: Divide(Int4, Int8) -> Int8, 1281, int48div;
    818: Add(Int8, Int2) -> Int8, 837, int82pl;
    819: Subtract(Int8, Int2) -> Int8, 838, int82mi;
    820: Multiply(Int8, Int2) -> Int8, 839, int82mul;
    821: Divide(Int8, Int2) -> Int8, 840, int82div;
    822: Add(Int2, Int8) -> Int8, 841, int28pl;
    823: Subtract(Int2, Int8) -> Int8, 942, int28mi;
    824: Multiply(Int2, Int8) -> Int8, 943, int28mul;
    825: Divide(Int2, Int8) -> Int8, 948, int28div;
    586: Add(Float4, Float4) -> Float4, 204, float4pl;
    587: Subtract(Float4, Float4) -> Float4, 205, float4mi;
    588: Divide(Float4, Float4) -> Float4, 203, float4div;
    589: Multiply(Float4, Float4) -> Float4, 202, float4mul;
    591: Add(Float8, Float8) -> Float8, 218, float8pl;
    592: Subtract(Float8, Float8) -> Float8, 219, float8mi;
    593: Divide(Float8, Float8) -> Float8, 217, float8div;
    594: Multiply(Float8, Float8) -> Float8, 216, float8mul;
    1116: Add(Float4, Float8) -> Float8, 281, float48pl;
    1117: Subtract(Float4, Float8) -> Float8, 282, float48mi;
    1118: Divide(Float4, Float8) -> Float8, 280, float48div;
    1119: Multiply(Float4, Float8) -> Float8, 279, float48mul;
    1126: Add(Float8, Float4) -> Float8, 285, float84pl;
    1127: Subtract(Float8, Float4) -> Float8, 286, float84mi;
    1128: Divide(Float8, Float4) -> Float8, 284, float84div;
    1129: Multiply(Float8, Float4) -> Float8, 283, float84mul;
    1758: Add(Numeric, Numeric) -> Numeric, 1724, numeric_add;
    1759: Subtract(Numeric, Numeric) -> Numeric, 1725, numeric_sub;
    1760: Multiply(Numeric, Numeric) -> Numeric, 1726, numeric_mul;
    1761: Divide(Numeric, Numeric) -> Numeric, 1727, numeric_div;
    1762: Modulo(Numeric, Numeric) -> Numeric, 1729, numeric_mod;
}

macro_rules! unary {
    ($($ty:ident: $neg:literal, $neg_fn:literal, $neg_name:ident, $pos:literal, $pos_fn:literal, $pos_name:ident;)+) => {
        pub const UNARY: &[(Oid, &str, Routine)] = &[$(
            (Oid($neg), "-", Routine { operator: None, oid: Oid($neg_fn), name: stringify!($neg_name),
                args: &[Builtin::$ty], result: Builtin::$ty, implementation: Implementation::Negate}),
            (Oid($pos), "+", Routine { operator: None, oid: Oid($pos_fn), name: stringify!($pos_name),
                args: &[Builtin::$ty], result: Builtin::$ty, implementation: Implementation::Identity}),
        )+];
    }
}

unary! {
    Int2: 559, 213, int2um, 1917, 1911, int2up;
    Int4: 558, 212, int4um, 1918, 1912, int4up;
    Int8: 484, 462, int8um, 1916, 1910, int8up;
    Float4: 584, 206, float4um, 1919, 1913, float4up;
    Float8: 585, 220, float8um, 1920, 1914, float8up;
    Numeric: 1751, 1771, numeric_uminus, 1921, 1915, numeric_uplus;
}

macro_rules! regex_operators {
    ($($oid:literal: $symbol:literal, $ty:ident, $proc:literal, $name:ident, $icase:literal, $negate:literal;)+) => {
        pub const REGEX: &[(Oid, &str, Routine)] = &[$(
            (Oid($oid), $symbol, Routine {
                operator: None, oid: Oid($proc), name: stringify!($name),
                args: &[Builtin::$ty, Builtin::Text], result: Builtin::Bool,
                implementation: Implementation::Regex { insensitive: $icase, negate: $negate },
            }),
        )+];
    }
}

regex_operators! {
    639: "~", Name, 79, nameregexeq, false, false;
    640: "!~", Name, 1252, nameregexne, false, true;
    641: "~", Text, 1254, textregexeq, false, false;
    642: "!~", Text, 1256, textregexne, false, true;
    1055: "~", Bpchar, 1658, bpcharregexeq, false, false;
    1056: "!~", Bpchar, 1659, bpcharregexne, false, true;
    1226: "~*", Name, 1240, nameicregexeq, true, false;
    1227: "!~*", Name, 1241, nameicregexne, true, true;
    1228: "~*", Text, 1238, texticregexeq, true, false;
    1229: "!~*", Text, 1239, texticregexne, true, true;
    1234: "~*", Bpchar, 1656, bpcharicregexeq, true, false;
    1235: "!~*", Bpchar, 1657, bpcharicregexne, true, true;
}

const fn array_predicate(oid: u32, name: &'static str, op: ArrayPredicate) -> Routine {
    Routine {
        operator: None,
        oid: Oid(oid),
        name,
        args: &[Builtin::AnyArray, Builtin::AnyArray],
        result: Builtin::Bool,
        implementation: Implementation::ArrayPredicate(op),
    }
}

const ARRAY_CONCAT: Routine = Routine {
    operator: None,
    oid: Oid(383),
    name: "array_cat",
    args: &[Builtin::AnyCompatibleArray, Builtin::AnyCompatibleArray],
    result: Builtin::AnyCompatibleArray,
    implementation: Implementation::ArrayConcat,
};

const TEXT_ANY_CAT: Routine = Routine {
    oid: Oid(2003),
    name: "textanycat",
    args: &[Builtin::Text, Builtin::AnyNonArray],
    implementation: Implementation::ConcatWithCast,
    ..CONCAT
};
const ANY_TEXT_CAT: Routine = Routine {
    oid: Oid(2004),
    name: "anytextcat",
    args: &[Builtin::AnyNonArray, Builtin::Text],
    implementation: Implementation::ConcatWithCast,
    ..CONCAT
};

pub const CONCAT: Routine = Routine {
    operator: None,
    oid: Oid(1258),
    name: "textcat",
    args: &[Builtin::Text, Builtin::Text],
    result: Builtin::Text,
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

/// All operator procedures, shared by bootstrap, binding and stored queries.
pub fn operators() -> impl Iterator<Item = (Oid, &'static str, Routine)> {
    super::OPERATORS.iter().map(|op| (op.oid, op.operation.symbol(), Routine::from(op)))
        .chain(ARITHMETIC.iter().map(|(oid,op,p)| (*oid,op.symbol(),*p)))
        .chain([(Oid(654), "||", CONCAT), (Oid(375), "||", ARRAY_CONCAT),
            (Oid(2779), "||", TEXT_ANY_CAT), (Oid(2780), "||", ANY_TEXT_CAT)])
        .chain([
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
