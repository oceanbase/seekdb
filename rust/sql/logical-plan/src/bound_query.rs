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

use std::{borrow::Cow, collections::HashSet};

use catalog_metadata::Column;
use parser::{Node, SampleMethod, SampleScope, SetOperator, query};
use sql_types::column::ColumnType;

use crate::{AnnOrder, BoundLimit, BoundOrder, Expression, OutputColumn, Predicate, Sources, ValueRef};

pub struct BoundQuery<'sql> {
    pub options: SelectOptions,
    pub hints: QueryHints<'sql>,
    pub lock: Option<QueryLock>,
    pub output_target: Option<OutputTarget<'sql>>,
    pub projection: Vec<OutputColumn<'sql>>,
    pub relations: Vec<BoundRelation<'sql>>,
    pub sources: Sources<Predicate>,
    pub filter: Vec<Predicate>,
    pub named_window_columns: Vec<ValueRef>,
    pub grouping: Option<BoundGrouping>,
    pub having: Vec<Predicate>,
    pub warnings: Vec<BindingWarning>,
    pub order: Vec<BoundOrder>,
    pub limit: Option<BoundLimit>,
    pub approximate: Option<BoundApproximate>,
    pub ann: Option<AnnOrder>,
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
    JsonTable(BoundJsonTable<'sql>),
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
    pub index_hints: Option<TableIndexHints<'sql>>,
    pub sampling: Option<Sampling>,
    pub snapshot: Option<Box<Expression>>,
    pub partitions: Option<Box<PartitionSelection>>,
}

pub struct BoundCommonTable<'sql> {
    pub name: &'sql [u8],
    pub query: BoundQuery<'sql>,
    pub column_aliases: Vec<&'sql [u8]>,
    pub columns: Vec<Column>,
}

#[derive(Clone, Copy)]
pub struct CommonTableRef {
    pub levels: usize,
    pub index: usize,
}

pub struct BindingWarning {
    pub column: Vec<u8>,
    pub location: ColumnScope,
}

pub struct BoundGrouping {
    pub keys: Vec<BoundOrder>,
    pub explicit_direction: bool,
    pub rollup: bool,
}

pub struct BoundSet<'sql> {
    pub operator: SetOperator,
    pub input: SetInput<'sql>,
}

pub enum SetInput<'sql> {
    Compound(Vec<SetBranch<'sql>>),
    Recursive(Box<[BoundQuery<'sql>; 2]>),
    Values { rows: Vec<Expression>, generated: Option<(i64, Vec<u8>)> },
}

pub struct SetBranch<'sql> {
    pub query: BoundQuery<'sql>,
    pub pull_up: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct VectorQueryOptions {
    pub ef_search: Option<i32>,
    pub refine_k: Option<f32>,
    pub drop_ratio_search: Option<f32>,
    pub similarity: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorQueryOptionError {
    InvalidArgument,
    Duplicate,
    InvalidNumber,
    RefineKOutOfRange,
    DropRatioOutOfRange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApproximateSortStatus {
    Bound,
    MultipleOrderItems,
    UnsupportedFunction,
    UnsupportedOperand,
    MissingOperand,
    MissingConstant,
}

pub struct ApproximateSort {
    pub status: ApproximateSortStatus,
    // Check the catalog for columns before reporting the first invalid operand.
    pub operand_prefix: usize,
    pub can_use_index: bool,
}

pub struct BoundApproximate {
    pub sort: Option<ApproximateSort>,
    pub options: Result<VectorQueryOptions, VectorQueryOptionError>,
}

pub struct Sampling {
    pub method: SampleMethod,
    pub scope: SampleScope,
    pub percent: f64,
    pub seed: Option<i64>,
}

pub struct TableIndexHints<'sql> {
    pub exclude: bool,
    pub names: Vec<&'sql [u8]>,
}

#[derive(Default)]
pub struct QueryHints<'sql> {
    pub name: Vec<u8>,
    pub items: Vec<QueryHint<'sql>>,
    pub enable_hidden_rowid: bool,
}

pub enum QueryHint<'sql> {
    Timeout(i64),
    AccessPath(query::AccessPathHint<'sql>),
}

#[derive(Default)]
pub struct SelectOptions {
    pub distinct: bool,
    pub straight_join: bool,
    pub calc_found_rows: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum QueryLock {
    DefaultWait,
    WaitMicros(i64),
    SkipLocked,
    InvalidFraction,
    DurationOverflow,
}

#[derive(Clone, Copy)]
pub enum JsonTableName {
    Valid,
    Missing,
    TrailingSpace,
    Duplicate,
}

pub struct JsonTableColumn<'sql> {
    pub syntax: &'sql Node,
    pub id: i32,
    pub parent: i32,
    pub output: usize,
    pub end: usize,
    pub kind: parser::JsonColumnKind,
    pub name: &'sql [u8],
    pub name_quoted: bool,
    pub name_status: JsonTableName,
}

pub struct BoundJsonTable<'sql> {
    pub name: &'sql [u8],
    pub document: Expression,
    pub path: &'sql Node,
    pub columns: Vec<JsonTableColumn<'sql>>,
}

pub enum OutputTarget<'sql> {
    Variables(Vec<Vec<u8>>),
    File(Box<FileOutput<'sql>>),
    InvalidVariable(IntoVariableError<'sql>),
}

#[derive(Clone, Copy)]
pub enum IntoVariableError<'sql> {
    Undeclared(&'sql [u8]),
    UnsupportedPrepared,
}

pub struct FileOutput<'sql> {
    pub dumpfile: bool,
    pub charset: Option<Vec<u8>>,
    pub fields: Vec<FileField>,
    pub optionally_enclosed: bool,
    pub invalid_delimiter: bool,
    pub options: Vec<FileSetting<'sql>>,
    pub csv: Vec<CsvSetting<'sql>>,
}

pub enum FileSetting<'sql> {
    Single(bool),
    MaxSize(FileSize<'sql>),
    BufferSize(FileSize<'sql>),
}

pub enum FileSize<'sql> {
    Bytes(i64),
    Capacity(&'sql [u8]),
    InvalidInteger,
    Negative,
}

pub enum CsvSetting<'sql> {
    Encoding(&'sql [u8]),
    Defaults,
    FieldTerminator(CsvExpression<'sql>),
    LineTerminator(CsvExpression<'sql>),
    Escape(CsvExpression<'sql>),
    Enclosure { value: CsvExpression<'sql>, optional: bool },
    NullIf { values: &'sql [Node], origin: &'sql Node },
    SkipHeader(u64),
    ParseHeader(bool),
    SkipBlankLines(bool),
    TrimSpace(bool),
    EmptyFieldAsNull(bool),
    IgnoreLastEmptyColumn(bool),
    Compression(&'sql [u8]),
    Hex,
    Base64,
    FileExtension(&'sql [u8]),
    Error(CsvError<'sql>),
}

pub struct CsvExpression<'sql> {
    pub expression: &'sql Node,
    pub origin: &'sql Node,
}

pub enum CsvError<'sql> {
    UnknownFormat(&'sql [u8]),
    MissingFormatType,
    InvalidSkipHeader,
    SkipParseHeaderConflict,
    UnknownBinaryFormat(&'sql [u8]),
    FileExtensionSeparator,
}

pub struct FileField {
    pub kind: FileFieldKind,
    pub parameter: Option<usize>,
    pub bytes: Vec<u8>,
    pub binary: bool,
}

#[derive(Clone, Copy)]
pub enum FileFieldKind {
    Name,
    FieldTerminated,
    Enclosed,
    Escaped,
    LineTerminated,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PartitionSelection {
    pub names: Vec<Vec<u8>>,
    pub ids: Vec<u64>,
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

impl BoundRelation<'_> {
    pub fn named_table(&self) -> Option<&BoundTable<'_>> {
        match self {
            Self::Table(table) | Self::View { table, .. } => Some(table),
            _ => None,
        }
    }

    pub fn database(&self) -> &[u8] {
        match self {
            Self::Table(table) | Self::View { table, .. } => &table.database,
            Self::Derived { .. } | Self::CommonTable { .. } | Self::Values { .. } | Self::Generator { .. } | Self::Unnest { .. } | Self::JsonTable(_) => &[],
            Self::WorkingTable { database, .. } => database,
        }
    }

    pub fn visible_name(&self) -> &[u8] {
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

impl Sampling {
    pub fn seed_outside_documented_range(&self) -> bool {
        self.seed.is_some_and(|seed| seed > i64::from(u32::MAX))
    }
}

impl PartitionSelection {
    /// Each catalog lookup returns the selected partition's physical leaf IDs in schema order.
    pub fn bind<E>(
        nodes: &[Node],
        fold: impl Fn(&[u8]) -> Vec<u8>,
        mut lookup: impl FnMut(&[u8]) -> Result<Vec<u64>, E>,
    ) -> Result<Self, (Vec<u8>, E)> {
        let mut selection = Self::default();
        let mut seen = HashSet::new();
        for node in nodes {
            let name = fold(node.as_text());
            match lookup(&name) {
                Ok(ids) => selection.ids.extend(ids.into_iter().filter(|id| seen.insert(*id))),
                Err(error) => return Err((name, error)),
            }
            selection.names.push(name);
        }
        Ok(selection)
    }
}
