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

mod aggregate;
mod arithmetic;
mod array;
mod bridge;
mod case;
mod catalog_grants;
mod catalog_revision;
mod constraint;
mod connection_id;
mod core_history;
mod catalog_integer_defaults;
pub mod catalog;
mod runtime_settings;
mod native_auth;
mod native_principal;
mod native_bridge;
pub mod native_catalog;
mod native_columns;
mod native_connection;
mod native_session_variables;
mod native_ddl;
mod native_mutation;
mod native_program;
mod native_query;
mod native_join;
mod native_select;
pub mod native_transaction;
/// Native command inputs and outputs shared with the MySQL service.
pub mod native_client {
    pub use crate::connection_id::ConnectionId;
    #[cfg(not(target_os = "emscripten"))]
    pub use crate::native_auth::fresh_challenge;
    pub use crate::native_auth::{open_authenticated_connection, LoginRequest};
    pub use crate::native_bridge::ffi::{
        NativeColumnType, NativeConnectionCode, NativeConnectionResult, NativeKeyKind, NativeKeyValue,
        NativePointColumn, NativePointParameter, NativePointRow, NativeTextColumn, NativeTextResult,
    };
    pub use crate::native_connection::NativeConnection;
    pub use crate::native_session_variables::{SessionDefaults, SessionOverrides};
}
mod cte;
mod defaults;
mod delete;
mod grouping;
mod insert;
mod lambda;
mod load;
mod load_source;
mod map;
mod lock;
mod namespace;
mod options;
mod output;
mod parameters;
mod partition;
mod predicate;
mod scalar;
mod set;
mod sources;
mod tail;
mod temporal;
pub mod types;
mod update;
mod values;
mod vector;
mod view;
mod weight_string;
mod window;
mod window_frame;

#[cfg(test)]
mod tests;

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
};

use catalog::{CatalogSnapshot, Column, ColumnType, ColumnVisibility, RelationLookup, TableName};
pub use delete::BoundDelete;
pub use cte::{BoundCommonTable, CommonTableRef};
use cte::CteScope;
use sql_parser::{expression::CastTarget, query::NamedTable, Node, NodeKind, ParameterEffects};
pub use temporal::{
    BoundTemporalLiteral, TemporalLiteralValue, TemporalConversionError, TemporalConverter, TemporalKind, TemporalValue,
};

pub use aggregate::{Aggregate, AggregateFunction};
pub use arithmetic::{Arithmetic, ArithmeticOperator};
pub use bridge::RuntimeTemporalConverter;
pub use case::BoundCase;
pub use grouping::{BindingWarning, BoundGrouping};
pub use insert::{BoundInsert, BoundInsertSource, InsertAssignments, InsertRow, InsertRows, WriteColumn};
pub use load::{
    bind_load_assignment_target, bind_load_fields, bind_load_set_value, BoundLoadColumn, BoundLoadField,
    bind_load_hints, BoundLoadHints, LoadHintWarning, LoadColumn, LoadColumnIdentity, LoadFieldError,
    LoadFieldScope, LoadFileFormat, LoadNames,
};
pub use load_source::{BoundLoadSource, LoadPaths, LoadSourceError};
pub use lock::QueryLock;
pub use partition::PartitionSelection;
pub use output::{FileField, FileFieldKind, FileOutput, IntoVariableError, OutputTarget};
pub use options::{
    SelectOptionError, SelectOptions, VectorQueryOptionError, VectorQueryOptions,
    approximate_query_has_valid_shape, bind_select_options, bind_vector_query_options,
};
use namespace::Namespace;
pub use parameters::{
    BoundParameter, ParameterFacts, ParameterLookup, ParameterType, ProjectionTemplate,
};
use predicate::Conditions;
pub use predicate::{Comparison, LogicalOperator, Predicate};
use scalar::OperandInput;
pub use scalar::CastOutput;
pub use set::{BoundSet, SetInput};
use sources::{BoundFrom, SourceInput};
pub use sources::{Source, SourceId, Sources};
pub use tail::{BoundLimit, BoundOrder, BoundTail, LimitValue, OrderParameter};
pub use update::{AssignmentValue, BoundAssignment, BoundUpdate};
pub use array::ArrayFunction;
pub use lambda::LambdaFunction;
pub use map::MapFunction;
pub use vector::VectorFunction;
pub use view::ViewDefinitions;
use view::ViewScope;
pub use window::{BoundWindowSpec, Window, WindowError, WindowFunction};

pub(crate) trait BindingCatalog: CatalogSnapshot + ParameterFacts {}
impl<C: CatalogSnapshot + ParameterFacts> BindingCatalog for C {}

#[derive(Clone, Copy)]
pub struct QueryContext<'a> {
    pub(crate) native_parallel_hint: bool,
    pub decimal_literals: bool,
    pub mysql_dates: bool,
    pub sql_auto_is_null: bool,
    pub temporal_converter: Option<&'a dyn TemporalConverter>,
    pub view_definitions: Option<&'a ViewDefinitions>,
    pub infer_decimal_integer: bool,
    pub min_integer_precision: i16,
    pub no_unsigned_subtraction: bool,
    pub no_backslash_escapes: bool,
    pub div_precision_increment: i16,
    pub inlist_rewrite_threshold: usize,
    pub order_parameter: OrderParameter,
    pub(crate) unicode_column_names: bool,
    pub parameterization: Option<&'a ParameterEffects>,
    pub default_database: &'a [u8],
    pub case_sensitive_table_names: bool,
    pub lowercase_table_names: bool,
    pub(crate) identifier_names_equal: fn(&[u8], &[u8]) -> bool,
    pub(crate) fold_identifier: fn(&[u8]) -> Vec<u8>,
    pub allow_union_values: bool,
    pub values_source_max_columns: usize,
    pub generated_source_sequence: Option<&'a Cell<i64>>,
    pub anonymous_view_sequence: Option<&'a Cell<i64>>,
    pub max_query_block_name_len: usize,
    pub allow_inserted_values: bool,
    pub(crate) default_column_scope: scalar::DefaultColumnScope<'a>,
    pub allow_into: bool,
    pub(crate) into_restriction: IntoRestriction,
    pub(crate) into_variables: output::IntoVariables,
    pub allow_found_rows: bool,
    /// The query is defining a view and uses view expression rules.
    pub view_definition: bool,
    pub(crate) system_view: bool,
    /// The caller has installed the hidden-rowid option for this generated query.
    pub hidden_rowid_visible: bool,
    pub allow_stored_rowid_hint: bool,
    /// The resolved target of the enclosing CREATE VIEW, including during stored view expansion.
    pub creating_view: Option<TableName<'a>>,
    pub values_target: &'a [ValuesTargetColumn<'a>],
    pub connection_collation: u16,
    pub cast_default_collation: u16,
    pub utf8_connection: bool,
    pub(crate) max_allowed_packet: Option<i64>,
}

impl Default for QueryContext<'_> {
    fn default() -> Self {
        Self {
            native_parallel_hint: false,
            decimal_literals: false,
            mysql_dates: false,
            sql_auto_is_null: false,
            temporal_converter: None,
            view_definitions: None,
            infer_decimal_integer: false,
            min_integer_precision: 0,
            no_unsigned_subtraction: false,
            no_backslash_escapes: false,
            div_precision_increment: 4,
            inlist_rewrite_threshold: usize::MAX,
            order_parameter: OrderParameter::Unsupported,
            unicode_column_names: false,
            parameterization: None,
            default_database: &[],
            case_sensitive_table_names: false,
            lowercase_table_names: false,
            identifier_names_equal: <[u8]>::eq_ignore_ascii_case,
            fold_identifier: <[u8]>::to_ascii_lowercase,
            allow_union_values: true,
            values_source_max_columns: 4096,
            generated_source_sequence: None,
            anonymous_view_sequence: None,
            max_query_block_name_len: 20,
            allow_inserted_values: false,
            default_column_scope: scalar::DefaultColumnScope::Disabled,
            allow_into: true,
            into_restriction: IntoRestriction::None,
            into_variables: output::IntoVariables::default(),
            allow_found_rows: true,
            view_definition: false,
            system_view: false,
            hidden_rowid_visible: false,
            allow_stored_rowid_hint: false,
            creating_view: None,
            values_target: &[],
            connection_collation: 45,
            cast_default_collation: 45,
            utf8_connection: true,
            max_allowed_packet: None,
        }
    }
}

pub struct ValuesTargetColumn<'a> {
    pub table: &'a [u8],
    pub name: &'a [u8],
    pub generated: bool,
}

pub struct StatementContext<'a> {
    pub query: QueryContext<'a>,
    pub safe_updates: bool,
}

pub enum BoundStatement<'sql, E> {
    Query(BoundQuery<'sql>),
    Delete(BoundDelete<'sql, E>),
    Insert(BoundInsert<'sql, E>),
    Update(BoundUpdate<'sql, E>),
}

pub struct BoundWriteFrom<'sql> {
    pub common_tables: Vec<BoundCommonTable<'sql>>,
    pub relations: Vec<BoundRelation<'sql>>,
    pub sources: Sources,
    pub subqueries: Vec<BoundQuery<'sql>>,
}

pub struct BoundQuery<'sql> {
    pub options: SelectOptions,
    pub(crate) hints: options::QueryHints<'sql>,
    pub lock: Option<QueryLock>,
    pub output_target: Option<OutputTarget<'sql>>,
    pub projection: Vec<OutputColumn<'sql>>,
    pub relations: Vec<BoundRelation<'sql>>,
    pub sources: Sources,
    pub filter: Vec<Predicate>,
    pub named_window_columns: Vec<ValueRef>,
    pub grouping: Option<BoundGrouping>,
    pub having: Vec<Predicate>,
    pub warnings: Vec<BindingWarning>,
    pub order: Vec<BoundOrder>,
    pub limit: Option<BoundLimit>,
    pub(crate) approximate: Option<vector::BoundApproximate>,
    pub subqueries: Vec<BoundQuery<'sql>>,
    pub common_tables: Vec<BoundCommonTable<'sql>>,
    pub set: Option<Box<BoundSet<'sql>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueryUse {
    Select,
    Derived,
    SetBranch,
    Scalar,
    Set,
    Exists,
}

#[derive(Clone, Copy)]
pub(crate) enum IntoRestriction {
    None,
    Derived,
    Nested,
}

impl QueryUse {
    fn rejects_into(self, context: QueryContext<'_>) -> bool {
        match (self, context.into_restriction) {
            (Self::Select, _) => false,
            (_, IntoRestriction::Nested) | (Self::Derived, IntoRestriction::Derived) => true,
            _ => context.allow_into,
        }
    }
}

#[derive(Clone, Copy)]
pub struct BoundValuesColumn {
    pub type_cell: usize,
    pub ty: ColumnType,
}

pub enum BoundRelation<'sql> {
    Values { column_types: Vec<BoundValuesColumn>, cells: Vec<Expression>, generated: Option<(i64, Vec<u8>)> },
    Generator { argument: Expression, alias: Cow<'sql, [u8]>, name: &'sql [u8], generated_id: Option<i64> },
    Unnest { name: &'sql [u8], columns: Vec<(&'sql [u8], Expression)> },
    JsonTable(sources::BoundJsonTable<'sql>),
    Table(BoundTable<'sql>),
    View {
        table: BoundTable<'sql>,
        query: Box<BoundQuery<'sql>>,
    },
    Derived {
        query: Box<BoundQuery<'sql>>,
        alias: Cow<'sql, [u8]>,
        anonymous_id: Option<i64>,
        column_aliases: Vec<&'sql [u8]>,
        snapshot: Option<Box<Expression>>,
        hybrid_search: bool,
        lateral: bool,
    },
    CommonTable {
        reference: CommonTableRef,
        name: &'sql [u8],
        alias: Option<&'sql [u8]>,
    },
    WorkingTable {
        database: Vec<u8>,
        name: Vec<u8>,
        alias: Option<&'sql [u8]>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelationId(pub usize);

pub struct BoundTable<'sql> {
    pub id: u64,
    pub version: i64,
    pub database: Vec<u8>,
    pub name: Vec<u8>,
    pub alias: Option<&'sql [u8]>,
    pub database_explicit: bool,
    pub(crate) index_hints: Option<options::TableIndexHints<'sql>>,
    pub(crate) sampling: Option<options::Sampling>,
    pub(crate) snapshot: Option<Box<Expression>>,
    pub(crate) partitions: Option<Box<PartitionSelection>>,
}

pub struct OutputColumn<'sql> {
    pub expression: Expression,
    pub source_name: Cow<'sql, [u8]>,
    pub display_name: Cow<'sql, [u8]>,
    pub from_star: bool,
    pub explicit_alias: bool,
    pub parameter_template: Option<Box<ProjectionTemplate>>,
}

#[derive(Clone, PartialEq)]
pub enum Expression {
    Null,
    Literal(Box<BoundLiteral>),
    TemporalLiteral(BoundTemporalLiteral),
    DateUnit(Vec<u8>),
    UserVariable(Vec<u8>),
    Boolean(bool),
    Parameter(BoundParameter),
    Column(ValueRef),
    DefaultColumn(Box<Expression>),
    InsertedValue(ColumnRef),
    InsertSelectColumn { index: usize, ty: Option<ColumnType>, inserted_value: bool },
    OuterColumn { levels: usize, value: ValueRef },
    OuterOutput { levels: usize, index: usize, ty: Option<ColumnType> },
    Subquery { index: usize, width: usize, ty: Option<ColumnType>, set: bool },
    Quantified { query: Box<Expression>, any: bool },
    SignedInteger {
        value: i64,
        length: i16,
        precision: i16,
    },
    UnsignedInteger {
        value: u64,
        length: i16,
        precision: i16,
    },
    Arithmetic(Box<Arithmetic>),
    Negate(Box<Expression>),
    LambdaParameter(usize),
    ArrayLambda { function: LambdaFunction, operands: Box<[Expression]>, ty: Option<ColumnType> },
    Numeric {
        function: sql_parser::expression::NumericFunction,
        name: Box<[u8]>,
        operands: Box<[Expression]>,
        ty: Option<ColumnType>,
    },
    Round { name: Box<[u8]>, operands: Box<[Expression]>, ty: Option<ColumnType> },
    Truncate { operands: Box<[Expression]>, ty: Option<ColumnType> },
    Power { name: Box<[u8]>, operands: Box<[Expression]>, ty: Option<ColumnType> },
    Logarithm { name: Box<[u8]>, operands: Box<[Expression]>, ty: Option<ColumnType> },
    StringEdit {
        function: sql_parser::expression::StringEditFunction,
        name: Box<[u8]>,
        operands: Box<[Expression]>,
        ty: Option<ColumnType>,
    },
    Trim {
        function: sql_parser::expression::TrimFunction,
        name: Box<[u8]>,
        operands: Box<[Expression]>,
        ty: Option<ColumnType>,
    },
    StringLength {
        kind: sql_parser::expression::StringLengthKind,
        name: Box<[u8]>,
        operands: Box<[Expression]>,
        ty: Option<ColumnType>,
    },
    StringInteger {
        function: sql_parser::expression::StringIntegerFunction,
        name: Box<[u8]>,
        operands: Box<[Expression]>,
        ty: Option<ColumnType>,
    },
    JsonDocument {
        function: sql_parser::expression::JsonDocumentFunction,
        name: Box<[u8]>,
        operands: Box<[Expression]>,
        ty: Option<ColumnType>,
        returning_collation: u16,
    },
    CaseConversion { uppercase: bool, name: Box<[u8]>, operands: Box<[Expression]>, ty: Option<ColumnType> },
    Concat { syntax: ConcatSyntax<Box<[u8]>>, operands: Box<[Expression]>, ty: Option<ColumnType> },
    IfNull { name: Box<[u8]>, operands: Box<[Expression]>, ty: Option<ColumnType> },
    Coalesce { operands: Box<[Expression]>, ty: Option<ColumnType> },
    NullIf { name: Box<[u8]>, operands: Box<[Expression]>, ty: Option<ColumnType> },
    MatchAgainst {
        mode: sql_parser::FulltextMode,
        columns: Box<[ValueRef]>,
        search: Box<Expression>,
    },
    ElasticMatch {
        columns: Box<[(ValueRef, Expression)]>,
        search: Box<Expression>,
        options: Box<Expression>,
    },
    MatchScore,
    MapCall { function: MapFunction, operands: Box<[Expression]>, ty: Option<ColumnType> },
    ArrayCall { function: ArrayFunction, operands: Box<[Expression]>, ty: Option<ColumnType> },
    VectorCall { function: VectorFunction, operands: Box<[Expression]>, ty: Option<ColumnType> },
    Bitwise { operator: BitwiseOperator, operands: Box<[Expression]>, ty: Option<ColumnType> },
    Cast {
        value: Box<Expression>,
        target: CastTarget,
        output: CastOutput,
    },
    Collate { value: Box<Expression>, collation: u16, ty: Option<ColumnType> },
    Case(Box<BoundCase>),
    Aggregate(Box<Aggregate>),
    Window(Box<Window>),
    Predicate(Box<Predicate>),
    Row(Vec<Expression>),
    OutputColumn {
        index: usize,
        ty: Option<ColumnType>,
    },
}

#[derive(Clone, PartialEq)]
pub struct BoundLiteral {
    pub bytes: Box<[u8]>,
    pub ty: ColumnType,
    pub form: LiteralForm,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ConcatSyntax<Name> {
    Function(Name),
    Operator,
    WithSeparator(Name),
}

impl ConcatSyntax<&str> {
    fn own_names(self) -> ConcatSyntax<Box<[u8]>> {
        match self {
            Self::Function(name) => ConcatSyntax::Function(name.as_bytes().into()),
            Self::Operator => ConcatSyntax::Operator,
            Self::WithSeparator(name) => ConcatSyntax::WithSeparator(name.as_bytes().into()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LiteralForm {
    Double,
    Text,
    Hex,
    Decimal,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BitwiseOperator {
    And,
    Or,
    Xor,
    ShiftLeft,
    ShiftRight,
    Not,
}

#[derive(Clone, Copy, PartialEq)]
pub struct ColumnRef {
    pub relation: RelationId,
    /// Catalog column identifier for a base table, output ordinal for a derived table.
    pub id: u64,
    pub ty: ColumnType,
    pub generated: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ValueRef {
    Column(ColumnRef),
    Coalesced { index: usize, ty: ColumnType },
}

impl ValueRef {
    pub fn ty(self) -> ColumnType {
        match self {
            Self::Column(column) => column.ty,
            Self::Coalesced { ty, .. } => ty,
        }
    }

    fn extend_null(&mut self) {
        match self {
            Self::Column(column) => column.ty.nullable = true,
            Self::Coalesced { ty, .. } => ty.nullable = true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnScope {
    FieldList,
    From,
    Where,
    On,
    Group,
    Having,
    HavingAggregate,
    Order,
    NamedWindow,
}

#[derive(Debug)]
pub enum BindError<CatalogError> {
    InvalidView { database: Vec<u8>, name: Vec<u8> },
    RecursiveView { database: Vec<u8>, name: Vec<u8> },
    InvalidSourceSpan,
    MissingParameter,
    ViewVariable,
    JsonValueDefaultNull,
    UndeclaredIntoVariable(Vec<u8>),
    UnsupportedPreparedIntoVariable,
    InappropriateInto,
    ViewInto,
    NoDatabase,
    SafeUpdatesRequiresFilter,
    MissingTable { database: Vec<u8>, name: Vec<u8> },
    UnknownColumn(Vec<u8>, ColumnScope),
    AmbiguousColumn(Vec<u8>, ColumnScope),
    DuplicateTable(Vec<u8>),
    UnknownDeleteTarget(Vec<u8>),
    NonUpdatableUpdateTarget(Vec<u8>),
    NonUpdatableDeleteTarget(Vec<u8>),
    DuplicateWriteColumn(Vec<u8>),
    DuplicateDerivedColumn(Vec<u8>),
    DerivedColumnCount,
    CommonTableColumnCount,
    RecursiveCteRequiresUnion,
    RecursiveCteRequiresAnchor,
    RecursiveCteMultipleBranches,
    RecursiveCteOneReference,
    RecursiveCteNestedReference,
    RecursiveCteDistinct,
    RecursiveCteInvalidBranch,
    RecursiveCteJoin,
    SetColumnCount,
    ValuesTargetColumnCount(usize),
    EmptyValuesRow,
    TooManyValuesColumns,
    GeneratedValuesTarget { table: Vec<u8>, column: Vec<u8> },
    SetOrderTable(Vec<u8>),
    SubqueryColumnCount(usize),
    NoTablesUsed,
    DuplicateStar,
    UnknownStarTable(Vec<u8>),
    QualifiedUsingColumn,
    UnsupportedNaturalJoinSource,
    InvalidAggregate,
    DistinctNotAllowed,
    DuplicateLambdaParameter,
    LambdaArgumentCount,
    MapArgumentCount,
    UnnestColumnCount,
    InvalidGroupKey(Vec<u8>),
    NestedGroupRow,
    SelectOptions(SelectOptionError),
    Window(WindowError),
    Catalog(CatalogError),
    TemporalConversion(TemporalConversionError),
}

pub fn bind_statement<'sql, C: CatalogSnapshot + ParameterFacts>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: StatementContext<'sql>,
    catalog: &C,
) -> Result<Option<BoundStatement<'sql, C::Error>>, BindError<C::Error>> {
    match syntax.kind() {
        NodeKind::Select => bind_query(syntax, original_sql, context.query, catalog)
            .map(|query| query.map(BoundStatement::Query)),
        NodeKind::Delete => {
            delete::bind_delete(syntax, original_sql, context, catalog).map(|delete| delete.map(BoundStatement::Delete))
        }
        NodeKind::Insert => insert::bind_insert(syntax, original_sql, context.query, catalog)
            .map(|insert| insert.map(BoundStatement::Insert)),
        NodeKind::Update => update::bind_update(syntax, original_sql, context.query, catalog)
            .map(|update| update.map(BoundStatement::Update)),
        _ => Ok(None),
    }
}

/// Binds a query using the original SQL for field names.
/// During migration, unsupported query shapes return `Ok(None)`.
pub fn bind_query<'sql, C: CatalogSnapshot + ParameterFacts>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: QueryContext<'sql>,
    catalog: &C,
) -> Result<Option<BoundQuery<'sql>>, BindError<C::Error>> {
    bind_root_query(syntax, original_sql, context, catalog, None)
}

fn bind_root_query<'sql, C: BindingCatalog>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: QueryContext<'sql>,
    catalog: &C,
    insert: Option<&mut insert::InsertSelect<'sql, C::Error>>,
) -> Result<Option<BoundQuery<'sql>>, BindError<C::Error>> {
    let output_target = if context.allow_into && insert.is_none() {
        let Some(target) = output::bind_target(syntax, context) else {
            return Ok(None);
        };
        target
    } else {
        None
    };
    let deferred_child_checks = Cell::new(false);
    let result = bind_query_with_output(
        syntax, original_sql, context, catalog, 0, &deferred_child_checks, None, None,
        ViewScope::root(context.view_definitions), QueryUse::Select, insert, output_target,
    );
    if result.is_err() && deferred_child_checks.get() {
        // Preserve diagnostics that the host can raise before the bound error.
        Ok(None)
    } else {
        result
    }
}

#[allow(clippy::too_many_arguments)]
fn bind_query_block<'sql, C: BindingCatalog>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: QueryContext<'_>,
    catalog: &C,
    depth: usize,
    deferred_child_checks: &Cell<bool>,
    parent: Option<namespace::ParentScope<'_, 'sql>>,
    ctes: Option<&CteScope<'_, 'sql>>,
    view: ViewScope<'_, 'sql>,
    usage: QueryUse,
) -> Result<Option<BoundQuery<'sql>>, BindError<C::Error>> {
    bind_query_with_output(
        syntax, original_sql, context, catalog, depth, deferred_child_checks, parent, ctes,
        view, usage, None, None,
    )
}

#[allow(clippy::too_many_arguments)]
fn bind_query_with_output<'sql, C: BindingCatalog>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: QueryContext<'_>,
    catalog: &C,
    depth: usize,
    deferred_child_checks: &Cell<bool>,
    parent: Option<namespace::ParentScope<'_, 'sql>>,
    ctes: Option<&CteScope<'_, 'sql>>,
    view: ViewScope<'_, 'sql>,
    usage: QueryUse,
    insert: Option<&mut insert::InsertSelect<'sql, C::Error>>,
    output_target: Option<OutputTarget<'sql>>,
) -> Result<Option<BoundQuery<'sql>>, BindError<C::Error>> {
    if depth >= 32 {
        return Ok(None);
    }
    let Some(query) = syntax.as_query() else {
        return Ok(None);
    };
    let placement_error = if query.has_only_binding_clauses(output_target.is_some()) {
        None
    } else {
        let Some(error) = output::into_placement_error(usage.rejects_into(context), false) else {
            return Ok(None);
        };
        if !query.has_only_binding_clauses(true) {
            return Ok(None);
        }
        Some(error)
    };
    if !options::approximate_query_has_valid_shape(query) {
        return Ok(None);
    }
    let subqueries = RefCell::new(Vec::new());
    let fulltext = Cell::default();
    let query_scope = namespace::QueryScope {
        original_sql, depth, deferred_child_checks, deferred_fulltext_checks: deferred_child_checks,
        fulltext: &fulltext, parent, ctes, subqueries: &subqueries, view,
    };
    if let Some(set) = query.set_query() {
        if let Some(error) = placement_error {
            return Err(error);
        }
        if let Some(error) = output_target.as_ref().and_then(OutputTarget::variable_error) {
            return Err(error);
        }
        // Set statements validate the file target before resolving their branches.
        if matches!(&output_target, Some(OutputTarget::File(file))
            if file.charset.is_some() || file.invalid_delimiter
                || !file.options.is_empty() || !file.csv.is_empty())
        {
            deferred_child_checks.set(true);
        }
        if !query.hints().is_empty() {
            return Ok(None);
        }
        return set::bind_set(query, set, query_scope, context, catalog).map(|result| {
            result.map(|mut bound| {
                bound.output_target = output_target;
                bound
            })
        });
    }
    let hints = match query.hints() {
        [hint] if context.native_parallel_hint && hint.explicit_parallel_hint_degree() == Some(2) => &[][..],
        hints => hints,
    };
    let Some(hints) = options::bind_query_hints(
        hints, context.max_query_block_name_len, context.hidden_rowid_visible,
        context.allow_stored_rowid_hint && view.inside_definition(),
    ) else {
        return Ok(None);
    };
    if !hints.items.is_empty() || hints.enable_hidden_rowid {
        // Hint warnings and catalog name diagnostics precede errors from the query body.
        deferred_child_checks.set(true);
    }
    let allow_found_rows = context.allow_found_rows;
    let context = QueryContext {
        allow_found_rows: false,
        unicode_column_names: true,
        hidden_rowid_visible: context.hidden_rowid_visible || hints.enable_hidden_rowid,
        ..context
    };
    let Some(filter) = Conditions::read(query.filter(), context) else {
        return Ok(None);
    };
    let grouping = match query.grouping() {
        Some(grouping) => {
            let Some(grouping) = grouping::GroupingInput::read(grouping, context) else {
                return Ok(None);
            };
            Some(grouping)
        }
        None => None,
    };
    let Some(having) = Conditions::read(query.having(), context) else {
        return Ok(None);
    };
    let Some(tail) = tail::TailInput::read(
        query.order(),
        query.limit(),
        context,
        tail::TailScope::Select,
    ) else {
        return Ok(None);
    };
    if context.generated_source_sequence.is_none()
        && query.sources().iter().any(|node| node.as_values_rows().is_some())
        && query.order().any(|sort| {
            // A qualified name can refer to the table name generated by the host.
            sort.expression.literal().is_none()
                && !sort.expression.column_path().is_some_and(|path| path.len() == 1)
        })
    {
        return Ok(None);
    }
    let Some(sources) = SourceInput::read(query.sources(), context, true) else {
        return Ok(None);
    };
    let has_sources = !query.sources().is_empty();
    if !has_sources && parent.is_none() && filter.references_column() {
        return Ok(None);
    }
    let mut expressions = Vec::with_capacity(query.projections().len());
    for item in query.projections() {
        let node = item.expression();
        if usage == QueryUse::Exists
            && node.wildcard_path().is_some_and(|path| !path.is_empty() || !has_sources)
        {
            expressions.push(ProjectionInput::ExistsStar);
        } else if let Some(operand) = OperandInput::read(node, context) {
            if !has_sources && parent.is_none() && operand.references_column() {
                return Ok(None);
            }
            expressions.push(ProjectionInput::Expression(operand));
        } else if let Some(qualifiers) = node.wildcard_path().filter(|path| {
            path.len() <= 2 && path.iter().all(|part| supported_identifier(part.as_text()))
        }) {
            expressions.push(ProjectionInput::Star(qualifiers));
        } else {
            return Ok(None);
        }
    }
    let mut query_scope = query_scope;
    let Some(common_tables) = cte::bind_common_tables(query.with_clause(), query_scope, context, catalog)?
    else {
        return Ok(None);
    };
    let options = bind_select_options(query.options(), allow_found_rows)
        .map_err(BindError::SelectOptions)?;
    let local_ctes = CteScope::definitions(&common_tables, ctes);
    if !common_tables.is_empty() {
        query_scope.ctes = Some(&local_ctes);
    }
    let Some(BoundFrom {
        scope,
        sources,
        row,
    }) = sources.bind(query_scope, context, catalog)?
    else {
        return Ok(None);
    };
    let namespace = Namespace {
        tables: &scope,
        hidden_tables: None,
        rows: row.as_ref().map(|row| [row.columns.as_slice(), &[]]),
        full_keys: row.as_ref().map_or(&[], |row| row.full_keys.as_slice()),
        output: None,
        grouping: None,
        query_aggregates: true,
        query_windows: true,
        named_windows: &[],
        set_output: false,
        duplicate_key: None,
        query: Some(query_scope),
        lambda: None,
    };
    let Some(filter) = filter.bind(&namespace, context, ColumnScope::Where, catalog)? else {
        return Ok(None);
    };
    let Some(windows) = window::bind_named_windows(query.named_windows(), &namespace, context, catalog)?
    else {
        return Ok(None);
    };
    let namespace = Namespace { named_windows: &windows, ..namespace };
    let mut projection = Vec::with_capacity(expressions.len());
    let mut has_bare_star = false;
    for (item, input) in query.projections().zip(expressions) {
        let (expression, column_name) = match input {
            ProjectionInput::ExistsStar => {
                projection.push(OutputColumn {
                    expression: Expression::SignedInteger { value: 1, length: 1, precision: 1 },
                    source_name: Cow::Borrowed(b"1"),
                    display_name: Cow::Borrowed(b"1"),
                    from_star: false,
                    explicit_alias: false,
                    parameter_template: None,
                });
                continue;
            }
            ProjectionInput::Expression(input) => {
                let fields = Namespace { output: Some(&projection), ..namespace };
                // The compatibility resolver can revisit DEFAULT through a projection alias.
                let allows_default = || {
                    let projection_name = item.alias().map(Node::as_text).or_else(|| {
                        if !matches!(&input, OperandInput::DefaultColumn(_)) {
                            return None;
                        }
                        let span = item.expression().span();
                        let source = original_sql.get(span.start..span.end)?;
                        source.is_ascii().then(|| {
                            sql_parser::projection_names(item, source, context.parameterization, false).alias
                        })
                    });
                    let matches_alias = |name: &[u8]| {
                        projection_name.is_none_or(|alias| catalog.identifier_names_equal(name, alias))
                    };
                    let independent = |expression: &Node| {
                        !expression.references_unqualified_column(&matches_alias)
                    };
                    query.grouping().is_none_or(|group| {
                        group.keys().all(|key| independent(key.expression))
                    }) && query.having().is_none_or(independent)
                        && query.order().all(|key| independent(key.expression))
                };
                let projection_context = QueryContext {
                    default_column_scope: match context.default_column_scope {
                        scalar::DefaultColumnScope::Disabled => scalar::DefaultColumnScope::Disabled,
                        _ => scalar::DefaultColumnScope::Projection(&allows_default),
                    },
                    ..context
                };
                let Some(value) =
                    input.bind(&fields, projection_context, ColumnScope::FieldList, catalog)?
                else {
                    return Ok(None);
                };
                let name = match (&input, &value) {
                    (OperandInput::Column(path), Expression::Column(ValueRef::Column(_))) => {
                        path.last().map(Node::as_text)
                    }
                    (OperandInput::Column(path), Expression::OuterColumn { value: ValueRef::Column(_), .. })
                        if parent.is_some_and(namespace::ParentScope::within_lateral) =>
                    {
                        path.last().map(Node::as_text)
                    }
                    _ => None,
                };
                (value, name)
            }
            ProjectionInput::Star(qualifiers) => {
                if qualifiers.is_empty() && std::mem::replace(&mut has_bare_star, true) {
                    return Err(BindError::DuplicateStar);
                }
                if qualifiers.is_empty() && scope.is_empty() {
                    return Err(BindError::NoTablesUsed);
                }
                if qualifiers.is_empty() {
                    if let Some(row) = &row {
                        projection.extend(
                            row.columns
                                .iter()
                                .filter(|column| column.visible)
                                .map(|column| star_column(&column.name, column.star_value)),
                        );
                        continue;
                    }
                }
                let mut matched = false;
                for table in &scope {
                    if !matches_qualifiers(qualifiers, &table.relation, context) {
                        continue;
                    }
                    matched = true;
                    for column in table
                        .columns
                        .iter()
                        .filter(|column| column.visibility == ColumnVisibility::Visible)
                    {
                        if !qualifiers.is_empty() {
                            namespace.check_qualifier(table, &column.name)?;
                        }
                        projection.push(star_column(
                            &column.name,
                            ValueRef::Column(table.column_ref(column)),
                        ));
                    }
                }
                if !matched {
                    return Err(BindError::UnknownStarTable(qualified_name(
                        qualifiers,
                        if context.lowercase_table_names {
                            qualifiers.len()
                        } else {
                            0
                        },
                        context,
                    )));
                }
                continue;
            }
        };
        let span = item.expression().span();
        let source = original_sql
            .get(span.start..span.end)
            .ok_or(BindError::InvalidSourceSpan)?;
        let parameter_template = if expression.uses_parameter() {
            catalog.projection_template(item.node()).map(Box::new)
        } else {
            None
        };
        let null_template = parameter_template
            .as_ref()
            .is_some_and(|template| template.null_literal);
        let names =
            sql_parser::projection_names(item, source, context.parameterization, null_template);
        projection.push(OutputColumn {
            expression,
            source_name: Cow::Borrowed(names.expression),
            display_name: Cow::Borrowed(if names.has_alias {
                names.explicit_alias
            } else {
                column_name.unwrap_or(names.alias)
            }),
            from_star: false,
            explicit_alias: names.has_alias,
            parameter_template,
        });
    }
    let warnings = RefCell::new(Vec::new());
    let output = Namespace {
        output: Some(&projection),
        grouping: Some(grouping::GroupScope {
            warnings: &warnings,
            keys: &[],
        }),
        ..namespace
    };
    let Some((grouping, having, tail::BoundTail { order, limit })) =
        (|| -> Result<_, BindError<C::Error>> {
            let grouping = if let Some(grouping) = grouping {
                let Some(grouping) = grouping.bind(&output, context, catalog)? else {
                    return Ok(None);
                };
                Some(grouping)
            } else {
                None
            };
            let output = Namespace {
                grouping: Some(grouping::GroupScope {
                    warnings: &warnings,
                    keys: grouping.as_ref().map_or(&[], |group| &group.keys),
                }),
                ..output
            };
            let Some(having) = having.bind(&output, context, ColumnScope::Having, catalog)? else {
                return Ok(None);
            };
            let Some(tail) = tail.bind(&output, context, catalog)? else {
                return Ok(None);
            };
            Ok(Some((grouping, having, tail)))
        })().or_else(|error| {
            // Preserve earlier warnings when a later clause fails until diagnostics can carry both.
            if warnings.borrow().is_empty() { Err(error) } else { Ok(None) }
        })?
    else {
        return Ok(None);
    };
    if let Some(error) = placement_error {
        return if warnings.borrow().is_empty() {
            Err(error)
        } else {
            Ok(None)
        };
    }
    if let Some(insert) = insert {
        insert.bind(&namespace, query_scope, context, catalog);
    }
    let approximate = query.is_approximate().then(|| vector::BoundApproximate {
        sort: vector::classify_bound_approximate_sort(&order, &projection),
        options: options::bind_vector_query_options(query),
    });
    Ok(Some(BoundQuery {
        options,
        hints,
        lock: lock::bind_query_lock(query),
        output_target,
        projection,
        relations: scope.into_iter().map(|table| table.relation).collect(),
        sources,
        filter,
        named_window_columns: window::named_window_columns(&windows),
        grouping,
        having,
        warnings: warnings.into_inner(),
        order,
        limit,
        approximate,
        subqueries: subqueries.into_inner(),
        common_tables,
        set: None,
    }))
}

fn star_column(name: &[u8], value: ValueRef) -> OutputColumn<'static> {
    OutputColumn {
        expression: Expression::Column(value),
        source_name: Cow::Owned(name.to_vec()),
        display_name: Cow::Owned(name.to_vec()),
        from_star: true,
        explicit_alias: false,
        parameter_template: None,
    }
}

type Scope<'sql> = [ScopedTable<'sql>];

struct ScopedTable<'sql> {
    id: RelationId,
    relation: BoundRelation<'sql>,
    columns: Vec<Column>,
    has_triggers: bool,
    null_extended: bool,
}

impl ScopedTable<'_> {
    fn column_ref(&self, column: &Column) -> ColumnRef {
        let mut ty = column.ty;
        ty.nullable |= self.null_extended;
        ColumnRef {
            relation: self.id,
            id: column.id,
            ty,
            generated: column.generated,
        }
    }
}

struct SourceName<'sql> {
    database: Vec<u8>,
    name: Vec<u8>,
    alias: Option<&'sql [u8]>,
    database_explicit: bool,
    index_hints: Option<options::TableIndexHints<'sql>>,
    sampling: Option<options::Sampling>,
}

#[derive(Default)]
struct WriteScope<'sql> {
    deferred_child_checks: Cell<bool>,
    deferred_fulltext_checks: Cell<bool>,
    fulltext: Cell<namespace::FulltextMatches>,
    subqueries: RefCell<Vec<BoundQuery<'sql>>>,
}

impl<'sql> WriteScope<'sql> {
    fn common_tables<C: BindingCatalog>(
        &self,
        syntax: &'sql Node,
        frame: namespace::QueryScope<'_, 'sql>,
        context: QueryContext<'sql>,
        catalog: &C,
    ) -> Result<Option<Vec<BoundCommonTable<'sql>>>, BindError<C::Error>> {
        let definitions = cte::bind_common_tables(syntax.with_clause(), frame, context, catalog);
        if self.deferred_child_checks.get() { Ok(None) } else { definitions }
    }

    fn frame(&self, original_sql: &'sql [u8], context: QueryContext<'sql>) -> namespace::QueryScope<'_, 'sql> {
        namespace::QueryScope {
            original_sql,
            depth: 0,
            deferred_child_checks: &self.deferred_child_checks,
            deferred_fulltext_checks: &self.deferred_fulltext_checks,
            fulltext: &self.fulltext,
            parent: None,
            ctes: None,
            subqueries: &self.subqueries,
            view: ViewScope::root(context.view_definitions),
        }
    }
}

impl<'sql> BoundFrom<'sql> {
    fn write_namespace<'scope>(&'scope self, frame: namespace::QueryScope<'scope, 'sql>) -> Namespace<'scope, 'sql> {
        Namespace {
            rows: self.row.as_ref().map(|row| [row.columns.as_slice(), &[]]),
            full_keys: self.row.as_ref().map_or(&[], |row| row.full_keys.as_slice()),
            query: Some(frame),
            ..Namespace::from_tables(&self.scope)
        }
    }

    fn into_write_from(
        self,
        common_tables: Vec<BoundCommonTable<'sql>>,
        subqueries: Vec<BoundQuery<'sql>>,
    ) -> BoundWriteFrom<'sql> {
        BoundWriteFrom {
            common_tables,
            relations: self.scope.into_iter().map(|table| table.relation).collect(),
            sources: self.sources,
            subqueries,
        }
    }
}

fn bind_write_from<'sql, C: BindingCatalog>(
    sources: &'sql [Node],
    frame: namespace::QueryScope<'_, 'sql>,
    context: QueryContext<'sql>,
    mode: view::WriteTargetMode,
    catalog: &C,
) -> Result<Option<BoundFrom<'sql>>, BindError<C::Error>> {
    let named = match sources {
        [source] => source.as_named_table(),
        _ => None,
    };
    if let Some(target) = named.filter(|_| frame.ctes.is_none()) {
        return Ok(bind_write_target(target, frame.original_sql, context, mode, catalog)?
            .filter(|table| !table.has_triggers)
            .map(|table| BoundFrom {
                scope: vec![table],
                sources: Sources { nodes: Vec::new(), roots: Vec::new() },
                row: None,
            }));
    }
    let Some(input) = SourceInput::read(sources, context, false) else {
        return Ok(None);
    };
    // Apply the INTO restriction while binding write sources.
    let context = QueryContext { into_restriction: IntoRestriction::Derived, ..context };
    let result = input.bind(frame, context, catalog);
    if frame.deferred_child_checks.get() || (frame.deferred_fulltext_checks.get() && result.is_err()) {
        return Ok(None);
    }
    Ok(result?.filter(|from| {
        !from.scope.is_empty() && !from.scope.iter().any(|table| table.has_triggers)
    }))
}

fn bound_write_target(relation: &BoundRelation<'_>, mode: view::WriteTargetMode) -> bool {
    match relation {
        BoundRelation::Table(_) => true,
        BoundRelation::View { query, .. } => view::has_write_sources(query, mode),
        _ => false,
    }
}

fn bind_write_target<'sql, C: BindingCatalog>(
    target: NamedTable<'sql>,
    original_sql: &'sql [u8],
    context: QueryContext<'sql>,
    mode: view::WriteTargetMode,
    catalog: &C,
) -> Result<Option<ScopedTable<'sql>>, BindError<C::Error>> {
    let Some(source) = source_names(target, context) else {
        return Ok(None);
    };
    let lookup = read_catalog_tables([&source], catalog, false, false).pop().expect("one write target");
    let Some(mut table) = bind_catalog_write_target(
        source, lookup, original_sql, ViewScope::root(context.view_definitions), context, mode, catalog,
    )? else {
        return Ok(None);
    };
    if bind_source_partitions(&mut table.relation, target.partitions, catalog).is_none() {
        return Ok(None);
    }
    Ok(Some(table))
}

fn bind_source_partitions(
    relation: &mut BoundRelation<'_>,
    partitions: &[Node],
    catalog: &impl CatalogSnapshot,
) -> Option<()> {
    if !partitions.is_empty() {
        if let BoundRelation::Table(table) = relation {
            table.partitions = Some(Box::new(PartitionSelection::bind(
                partitions,
                |name| catalog.fold_partition_name(name),
                |name| catalog.read_partition_ids(table.id, name).ok_or(()),
            ).ok()?));
        }
    }
    Some(())
}

fn bind_catalog_write_target<'sql, C: BindingCatalog>(
    source: SourceName<'sql>,
    lookup: Result<RelationLookup, C::Error>,
    original_sql: &'sql [u8],
    view_scope: ViewScope<'_, 'sql>,
    context: QueryContext<'_>,
    mode: view::WriteTargetMode,
    catalog: &C,
) -> Result<Option<ScopedTable<'sql>>, BindError<C::Error>> {
    let mut tables = Vec::with_capacity(1);
    match lookup {
        Ok(RelationLookup::View(view)) => {
            let deferred_child_checks = Cell::new(false);
            let subqueries = RefCell::new(Vec::new());
            let fulltext = Cell::default();
            let frame = namespace::QueryScope {
                original_sql,
                depth: 0,
                deferred_child_checks: &deferred_child_checks,
                deferred_fulltext_checks: &deferred_child_checks,
                fulltext: &fulltext,
                parent: None,
                ctes: None,
                subqueries: &subqueries,
                view: view_scope,
            };
            view::bind_view(source, view, &mut tables, frame, context, catalog)?;
            if deferred_child_checks.get() {
                return Ok(None);
            }
            Ok(tables.pop().filter(|table| {
                matches!(&table.relation, BoundRelation::View { query, .. } if view::has_write_sources(query, mode))
            }))
        }
        lookup => {
            append_relation(&mut tables, source, lookup, context)?;
            Ok(tables.pop())
        }
    }
}

fn read_catalog_tables<'a, 'sql: 'a, C: CatalogSnapshot>(
    sources: impl IntoIterator<Item = &'a SourceName<'sql>>,
    catalog: &C,
    in_view: bool,
    hidden_rowid_visible: bool,
) -> Vec<Result<RelationLookup, C::Error>> {
    let names: Vec<_> = sources.into_iter()
        .map(|source| TableName {
            database: &source.database,
            name: &source.name,
        })
        .collect();
    let lookups = if names.is_empty() {
        Vec::new()
    } else if in_view {
        catalog.read_view_tables(&names, hidden_rowid_visible)
    } else if hidden_rowid_visible {
        catalog.read_hybrid_tables(&names)
    } else {
        catalog.read_tables(&names)
    };
    assert_eq!(names.len(), lookups.len());
    lookups
}

fn append_relation<'sql, E>(
    scope: &mut Vec<ScopedTable<'sql>>,
    source: SourceName<'sql>,
    lookup: Result<RelationLookup, E>,
    context: QueryContext<'_>,
) -> Result<Option<RelationId>, BindError<E>> {
    let SourceName {
        database,
        name,
        alias,
        database_explicit,
        index_hints,
        sampling,
    } = source;
    if database.is_empty() {
        return Err(BindError::NoDatabase);
    }
    let table = match lookup.map_err(BindError::Catalog)? {
        RelationLookup::Table(table) => table,
        RelationLookup::Missing => return Err(BindError::MissingTable { database, name }),
        RelationLookup::View(_) | RelationLookup::Unsupported => return Ok(None),
    };
    if table
        .columns
        .iter()
        .any(|column| !ordinary_identifier(&column.name)
            && !(context.unicode_column_names && unicode_identifier(&column.name)))
    {
        return Ok(None);
    }
    let visible_name = alias.unwrap_or(&name);
    if scope.iter().any(|other| {
        table_name_matches(&database, other.relation.database(), context)
            && table_name_matches(visible_name, other.relation.visible_name(), context)
    }) {
        return Err(BindError::DuplicateTable(visible_name.to_vec()));
    }
    let id = RelationId(scope.len());
    scope.push(ScopedTable {
        id,
        relation: BoundRelation::Table(BoundTable {
            id: table.id,
            version: table.version,
            database,
            name,
            alias,
            database_explicit,
            index_hints,
            sampling,
            snapshot: None,
            partitions: None,
        }),
        columns: table.columns,
        has_triggers: table.has_triggers,
        null_extended: false,
    });
    Ok(Some(id))
}

fn source_names<'sql>(
    source: NamedTable<'sql>,
    context: QueryContext<'_>,
) -> Option<SourceName<'sql>> {
    let database = source
        .database
        .map_or(context.default_database, Node::as_text);
    let name = source.name.as_text();
    let alias = source.alias.map(Node::as_text);
    if (!database.is_empty() && !supported_identifier(database))
        || !supported_identifier(name)
        || alias.is_some_and(|name| !supported_identifier(name))
    {
        return None;
    }
    let (database, name) = if context.lowercase_table_names {
        ((context.fold_identifier)(database), (context.fold_identifier)(name))
    } else {
        (database.to_vec(), name.to_vec())
    };
    Some(SourceName {
        database,
        name,
        alias,
        database_explicit: source.database.is_some(),
        index_hints: options::bind_table_index_hints(source.index_hints),
        sampling: source.sampling.map(options::bind_sampling).transpose().ok()?,
    })
}

enum ProjectionInput<'a> {
    Expression(OperandInput<'a>),
    Star(&'a [Node]),
    ExistsStar,
}

fn ordinary_column_path(node: &Node, hidden_rowid_visible: bool) -> Option<&[Node]> {
    column_path(node, hidden_rowid_visible, ordinary_identifier)
}

fn unicode_column_path(node: &Node, hidden_rowid_visible: bool) -> Option<&[Node]> {
    column_path(node, hidden_rowid_visible, supported_identifier)
}

fn column_path(node: &Node, hidden_rowid_visible: bool, valid_name: fn(&[u8]) -> bool) -> Option<&[Node]> {
    let path = node.column_path()?;
    let [qualifier @ .., name] = path else { return None };
    let column = name.as_text();
    (qualifier.len() <= 2 && qualifier.iter().all(|part| valid_name(part.as_text()))
        && valid_name(column)
        && !column.eq_ignore_ascii_case(b"ora_rowscn")
        && (hidden_rowid_visible || !column.eq_ignore_ascii_case(b"__pk_increment"))).then_some(path)
}

fn supported_identifier(name: &[u8]) -> bool {
    ordinary_identifier(name) || unicode_identifier(name)
}

fn unicode_identifier(name: &[u8]) -> bool {
    !name.is_ascii() && std::str::from_utf8(name).is_ok_and(|name| {
        name.chars().count() <= 64 && name.chars().all(|character| character.is_alphanumeric() || character == '_')
    })
}

fn ordinary_identifier(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn qualified_name(path: &[Node], lowercase: usize, context: QueryContext<'_>) -> Vec<u8> {
    let mut name = Vec::new();
    for (index, part) in path.iter().enumerate() {
        if index != 0 {
            name.push(b'.');
        }
        if index < lowercase {
            name.extend_from_slice(&(context.fold_identifier)(part.as_text()));
        } else {
            name.extend_from_slice(part.as_text());
        }
    }
    name
}

impl BoundRelation<'_> {
    fn named_table(&self) -> Option<&BoundTable<'_>> {
        match self {
            Self::Table(table) | Self::View { table, .. } => Some(table),
            _ => None,
        }
    }

    fn database(&self) -> &[u8] {
        match self {
            Self::Table(table) | Self::View { table, .. } => &table.database,
            Self::Derived { .. } | Self::CommonTable { .. } | Self::Values { .. } | Self::Generator { .. } | Self::Unnest { .. } | Self::JsonTable(_) => &[],
            Self::WorkingTable { database, .. } => database,
        }
    }

    fn visible_name(&self) -> &[u8] {
        match self {
            Self::Table(table) | Self::View { table, .. } => table.alias.unwrap_or(&table.name),
            Self::Derived { alias, .. } => alias,
            Self::Generator { alias, .. } => alias,
            Self::Unnest { name, .. } => name,
            Self::JsonTable(source) => source.name,
            Self::Values { generated, .. } => generated.as_ref().map_or(&[], |(_, name)| name.as_slice()),
            Self::CommonTable { name, alias, .. } => alias.unwrap_or(name),
            Self::WorkingTable { name, alias, .. } => alias.unwrap_or(name),
        }
    }
}

fn table_name_matches(a: &[u8], b: &[u8], context: QueryContext<'_>) -> bool {
    if context.case_sensitive_table_names {
        a == b
    } else {
        (context.identifier_names_equal)(a, b)
    }
}

fn matches_qualifiers(
    qualifier: &[Node],
    relation: &BoundRelation<'_>,
    context: QueryContext<'_>,
) -> bool {
    let matches = |a: &[u8], b: &[u8]| table_name_matches(a, b, context);
    let visible_table = relation.visible_name();
    match qualifier {
        [] => true,
        [table] => matches(table.as_text(), visible_table),
        [database, table] => {
            matches(database.as_text(), relation.database())
                && matches(table.as_text(), visible_table)
        }
        _ => unreachable!("column path has at most three parts"),
    }
}

pub fn integral_literal_precision(
    token_length: i16,
    infer_decimal_integer: bool,
    arithmetic: bool,
    minimum: i16,
) -> i16 {
    if !infer_decimal_integer {
        token_length
    } else if !arithmetic {
        20
    } else {
        let precision = match token_length {
            ..=4 => 4,
            5..=8 => 8,
            9..=16 => 16,
            _ => 20,
        };
        minimum.max(precision)
    }
}
