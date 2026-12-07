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

//! Bound statements, relation metadata and expressions produced by name and type resolution.

use std::borrow::Cow;

use sql_parser::expression::CastTarget;
use crate::{
    options, sources, vector, Aggregate, Arithmetic, ArrayFunction, BindingWarning, BoundCase,
    BoundCommonTable, BoundDelete, BoundGrouping, BoundInsert, BoundLimit, BoundLiteral, BoundOrder,
    BoundParameter, BoundSet, BoundTemporalLiteral, BoundUpdate, CastOutput, ColumnRef,
    ColumnType, CommonTableRef, LambdaFunction, MapFunction, OutputTarget, PartitionSelection,
    Predicate, ProjectionTemplate, QueryLock, SelectOptions, ValueRef, VectorFunction, Window,
};

pub type Source = sql_logical_plan::Source<Predicate>;
pub type Sources = sql_logical_plan::Sources<Predicate>;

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

#[derive(Clone, Copy, PartialEq)]
pub enum ConcatSyntax<Name> {
    Function(Name),
    Operator,
    WithSeparator(Name),
}

impl ConcatSyntax<&str> {
    pub(crate) fn own_names(self) -> ConcatSyntax<Box<[u8]>> {
        match self {
            Self::Function(name) => ConcatSyntax::Function(name.as_bytes().into()),
            Self::Operator => ConcatSyntax::Operator,
            Self::WithSeparator(name) => ConcatSyntax::WithSeparator(name.as_bytes().into()),
        }
    }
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
