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
    Wasm(Oid),
    SqlSource { oid: Oid, strict: bool },
    Block { oid: Oid, strict: bool, returns_set: bool, types: super::polymorphic::PolymorphicTypes },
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
    MakeAclItem,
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
    BrinSummarize,
    BrinDesummarize,
    LoCreate,
    LoUnlink,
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
    RangeConstructor(Oid),
    RangeBound { upper: bool, subtype: Oid },
    BackendPid,
    TerminateBackend,
    CurrentSetting,
    SetConfig,
    IsBlocked,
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
            Self::InputErrorInfo => &[
                ("message", Oid::TEXT), ("detail", Oid::TEXT), ("hint", Oid::TEXT), ("sql_error_code", Oid::TEXT),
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
            Self::AvailableExtensions => &[("name", Oid::NAME), ("default_version", Oid::TEXT),
                ("location", Oid::TEXT), ("comment", Oid::TEXT)],
            _ => &[],
        }
    }

    pub fn returns_set(self) -> bool {
        matches!(self, Self::Block { returns_set: true, .. } | Self::OptionsToTable | Self::PartitionTree | Self::PartitionAncestors | Self::GenerateSeries | Self::Unnest(_) | Self::AvailableExtensions)
    }

    pub fn strict(self) -> bool {
        !matches!(self, Self::RangeConstructor(_) | Self::DomainInput(_) | Self::ConcatWs | Self::Format | Self::SetConfig | Self::FormatType | Self::Block { strict: false, .. } | Self::SqlSource { strict: false, .. })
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
    ArrayAppend,
    ArrayPrepend,
    ArrayRemove,
    ArrayPredicate(ArrayPredicate),
    ArrayToString,
    ArrayLower,
    ArrayUpper,
    ArrayLength,
    ArrayDims,
    ArrayNDims,
    ArrayCardinality,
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
    pub collation: ResultCollation,
    pub comparison: Option<Comparison>,
}

impl Routine {
    pub fn returns_set(self) -> bool {
        matches!(self.implementation, Implementation::Session(f) if f.returns_set())
    }

    pub fn accepts_arity(self, count: usize) -> bool {
        count == self.args.len() || (self.expands_variadic() && count > self.args.len())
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
    let signature = procedure::signature(oid)?;
    if signature.support_only {
        return None;
    }
    Some(Routine {
        oid,
        name: signature.name,
        implementation: procedure::implementation(oid),
        kind: signature.kind,
        variadic: signature.variadic,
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

#[derive(Clone, Copy)]
pub enum CallName<'a> {
    Function(&'a str),
    Operator(&'a str),
}
