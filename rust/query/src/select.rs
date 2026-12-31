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

use std::{borrow::Cow, ops::Range};

use catalog_types::Column;
use ::sql_types::query::{JsonColumnKind, SampleMethod, SampleScope, SetOperator};
use ::sql_types::ColumnDesc;
use catalog_types::ColumnWidth;

use super::{Limit, SortKey, Expr, TargetEntry, Predicate, Sources, ColumnRef};

/// Short name used for a bound query in the read pipeline.
pub use BoundQuery as Query;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct BoundQuery<'sql> {
    pub options: SelectOptions,
    #[serde(skip)]
    pub hints: QueryHints<'sql>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<QueryLock>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lock_targets: Vec<super::RelationIndex>,
    pub projection: Vec<TargetEntry<'sql>>,
    pub relations: Vec<RangeTableEntry<'sql>>,
    pub sources: Sources<Predicate>,
    pub filter: Vec<Predicate>,
    pub named_window_columns: Vec<ColumnRef>,
    pub grouping: Option<Grouping>,
    pub having: Vec<Predicate>,
    #[serde(skip)]
    pub warnings: Vec<BindingWarning>,
    pub order: Vec<SortKey>,
    pub limit: Option<Limit>,
    pub subqueries: Vec<Query<'sql>>,
    pub common_tables: Vec<CommonTableExpr<'sql>>,
    pub set: Option<Box<SetOperation<'sql>>>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct ValuesColumn {
    pub type_cell: usize,
    pub column_type: ColumnDesc,
    pub width: ColumnWidth,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub enum RangeTableEntry<'sql> {
    Values {
        column_types: Vec<ValuesColumn>,
        cells: Vec<Expr>,
        generated: Option<(i64, Vec<u8>)>,
    },
    Generator {
        columns: Vec<Vec<u8>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        origins: Vec<(usize, i16)>,
        cast: bool,
        argument: Expr,
        function_source: bool,
        ordinality: bool,
        alias: Cow<'sql, [u8]>,
        #[serde(skip)]
        name: &'sql [u8],
        generated_id: Option<i64>,
    },
    #[serde(skip)]
    JsonTable(BoundJsonTable<'sql>),
    Table(RelationRef<'sql>),
    #[serde(skip)]
    View {
        table: RelationRef<'sql>,
        query: Box<Query<'sql>>,
    },
    Derived {
        #[serde(default)]
        joined: bool,
        query: Box<Query<'sql>>,
        alias: Cow<'sql, [u8]>,
        anonymous_id: Option<i64>,
        column_aliases: Vec<Cow<'sql, [u8]>>,
        snapshot: Option<Box<Expr>>,
        hybrid_search: bool,
        lateral: bool,
    },
    CommonTable {
        reference: CommonTableRef,
        name: Cow<'sql, [u8]>,
        alias: Option<Cow<'sql, [u8]>>,
    },
    WorkingTable {
        schema: Vec<u8>,
        name: Vec<u8>,
        alias: Option<Cow<'sql, [u8]>>,
    },
}

/// One table occurrence in a statement, independent of expression probe
/// numbers and of a relation's position within a single query block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanSlot(pub usize);

#[derive(Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct RelationRef<'sql> {
    /// Statement-local authorized range. A stored view gets fresh bindings
    /// on expansion, even when the caller references the same table.
    #[serde(skip)]
    pub binding: Option<ScanSlot>,
    /// Independent evaluations of a duplicated probe reuse one binding.
    #[serde(skip)]
    pub shared_binding: bool,
    /// OLD and NEW have no physical row for one side of INSERT or DELETE.
    #[serde(skip)]
    pub returning_image: bool,
    #[serde(default)]
    pub only: bool,
    pub id: catalog_types::Oid,
    #[serde(skip, default = "unresolved_revision")]
    pub version: std::num::NonZeroU64,
    #[serde(skip)]
    pub schema: Vec<u8>,
    #[serde(skip)]
    pub name: Vec<u8>,
    pub alias: Option<Cow<'sql, [u8]>>,
    pub schema_explicit: bool,
    #[serde(skip)]
    pub index_hints: Option<TableIndexHints<'sql>>,
    #[serde(skip)]
    pub sampling: Option<SampleClause>,
    #[serde(skip)]
    pub snapshot: Option<Box<Expr>>,
    #[serde(skip)]
    pub partitions: Option<Box<PartitionSelection>>,
    /// Visible names keyed by catalog column ID, retained through lowering
    /// only for a caller that requested plan provenance.
    #[serde(skip)]
    pub column_labels: Option<Box<ColumnLabels<'sql>>>,
}

#[derive(Clone, PartialEq)]
pub struct ColumnLabels<'sql> {
    pub names: Vec<(u64, &'sql [u8])>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct CommonTableExpr<'sql> {
    pub materialized: bool,
    pub name: Cow<'sql, [u8]>,
    pub query: Query<'sql>,
    pub column_aliases: Vec<Cow<'sql, [u8]>>,
    pub columns: Vec<Column>,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct CommonTableRef {
    pub levels: usize,
    pub index: usize,
}

pub struct BindingWarning {
    pub column: Vec<u8>,
    pub location: ColumnScope,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Grouping {
    /// Each set indexes the distinct grouping keys. An empty outer list
    /// denotes an ordinary GROUP BY, while an empty inner list is ().
    pub sets: Vec<Vec<usize>>,
    /// Expansion loses tuple boundaries, overlapping keys and DISTINCT.
    /// Store references to the same keys so renames apply to every occurrence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clause: Option<Box<GroupingClause>>,
    pub keys: Vec<SortKey>,
    /// Each occurrence of a relation and the primary key that allows its
    /// ungrouped values to appear in this query block.
    pub dependencies: Vec<(super::RelationIndex, catalog_types::Oid)>,
    pub explicit_direction: bool,
    pub rollup: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct GroupingClause {
    pub distinct: bool,
    pub factors: Vec<::sql_types::query::GroupingFactor<Vec<usize>>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct SetOperation<'sql> {
    pub operator: SetOperator,
    pub input: SetInput<'sql>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub enum SetInput<'sql> {
    Compound(Vec<SetBranch<'sql>>),
    Recursive(Box<[Query<'sql>; 2]>, Option<Box<TraversalSpec>>),
    Values { rows: Vec<Expr>, generated: Option<(i64, Vec<u8>)> },
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct TraversalSpec {
    /// Field indices refer to the non-recursive projection. Generated
    /// targets are appended to the UNION, never to either user arm.
    pub search: Option<(Vec<usize>, bool)>,
    pub cycle: Option<(Vec<usize>, [Expr; 2])>,
}

impl TraversalSpec {
    pub fn width(&self) -> usize {
        usize::from(self.search.is_some()) + 2 * usize::from(self.cycle.is_some())
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct SetBranch<'sql> {
    pub query: Query<'sql>,
    pub pull_up: bool,
    /// Planning decision, never part of a stored query.
    #[serde(skip)]
    pub execution: SetBranchExecution,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum SetBranchExecution {
    #[default]
    Read,
    /// Retain the typed input to a binary operator without scanning it.
    Empty,
    /// Remove the input and simplify the parent operation.
    Pruned,
}

#[derive(Clone, PartialEq)]
pub enum SampleClause {
    Fixed(Sampling),
    Table { block: bool, percent: Box<Expr>, seed: Option<Box<Expr>> },
}

#[derive(Clone, PartialEq)]
pub struct Sampling {
    pub method: SampleMethod,
    pub scope: SampleScope,
    pub percent: f64,
    pub seed: Option<i64>,
}

#[derive(Clone, PartialEq)]
pub struct TableIndexHints<'sql> {
    pub exclude: bool,
    pub force: bool,
    pub multiple: bool,
    pub names: Vec<&'sql [u8]>,
}

#[derive(Default)]
pub struct QueryHints<'sql> {
    /// Bound on flattening independent FROM groups in this planning run.
    pub from_collapse_limit: Option<usize>,
    pub name: Vec<u8>,
    pub items: Vec<QueryHint<'sql>>,
    pub enable_hidden_rowid: bool,
}

pub enum QueryHint<'sql> {
    Timeout(i64),
    AccessPath(AccessPathHint<'sql>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessPathKind {
    FullScan,
    UseDas,
    NoUseDas,
    IndexScan,
    NoIndex,
    IndexAsc,
    IndexDesc,
}

pub struct AccessPathHint<'sql> {
    pub kind: AccessPathKind,
    pub query_block: Option<&'sql [u8]>,
    pub table_query_block: Option<&'sql [u8]>,
    pub schema: Option<&'sql [u8]>,
    pub table: &'sql [u8],
    pub index: Option<(&'sql [u8], i64)>,
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct SelectOptions {
    /// Append a non-null marker after the derived plan has produced its
    /// visible tuple. This is planning state, never part of a stored view.
    #[serde(skip)]
    pub row_presence: bool,
    #[serde(default)]
    pub values_list: bool,
    pub distinct: bool,
    /// Nonzero for DISTINCT ON. Only this prefix of the order defines equality.
    #[serde(default)]
    pub distinct_on: usize,
    /// ORDER BY keys explicitly requested before adding grouping keys.
    #[serde(default)]
    pub requested_order: usize,
    pub straight_join: bool,
    pub calc_found_rows: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum QueryLock {
    KeyShare,
    KeyShareNoWait,
    KeyShareSkipLocked,
    Share,
    ShareNoWait,
    ShareSkipLocked,
    NoKeyUpdate,
    NoKeyUpdateNoWait,
    NoKeyUpdateSkipLocked,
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
    pub source: Range<usize>,
    pub column_type: Option<ColumnDesc>,
    pub width: ColumnWidth,
    pub id: i32,
    pub parent: i32,
    pub output: usize,
    pub end: usize,
    pub kind: JsonColumnKind,
    pub name: &'sql [u8],
    pub name_quoted: bool,
    pub name_status: JsonTableName,
}

pub struct BoundJsonTable<'sql> {
    pub name: &'sql [u8],
    pub document: Expr,
    pub path: Range<usize>,
    pub columns: Vec<JsonTableColumn<'sql>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
    Limit,
    Offset,
    NamedWindow,
}

// The catalog codec always refreshes this value before releasing the query.
fn unresolved_revision() -> std::num::NonZeroU64 { std::num::NonZeroU64::MIN }

impl RangeTableEntry<'_> {
    pub fn named_table(&self) -> Option<&RelationRef<'_>> {
        match self {
            Self::Table(table) | Self::View { table, .. } => Some(table),
            _ => None,
        }
    }

    pub fn schema(&self) -> &[u8] {
        match self {
            Self::Table(table) | Self::View { table, .. } => &table.schema,
            Self::Derived { .. } | Self::CommonTable { .. } | Self::Values { .. } | Self::Generator { .. } | Self::JsonTable(_) => &[],
            Self::WorkingTable { schema, .. } => schema,
        }
    }

    pub fn visible_name(&self) -> &[u8] {
        match self {
            Self::Table(table) | Self::View { table, .. } => table.alias.as_deref().unwrap_or(&table.name),
            Self::Derived { alias, .. } => alias,
            Self::Generator { alias, .. } => alias,
            Self::JsonTable(source) => source.name,
            Self::Values { generated, .. } => generated.as_ref().map_or(&[], |(_, name)| name.as_slice()),
            Self::CommonTable { name, alias, .. } => alias.as_deref().unwrap_or(name),
            Self::WorkingTable { name, alias, .. } => alias.as_deref().unwrap_or(name),
        }
    }
}

impl Sampling {
    pub fn seed_outside_documented_range(&self) -> bool {
        self.seed.is_some_and(|seed| seed > i64::from(u32::MAX))
    }
}

impl Query<'_> {
    /// ORDER BY expressions can be the only aggregate targets of a query.
    /// They still produce a group on empty input without GROUP BY.
    pub fn has_aggregates(&self) -> bool {
        self.projection.iter().any(|item| item.expression.contains_aggregate())
            || self.order.iter().any(|key| key.expression.contains_aggregate())
    }

    fn singleton_source(&self) -> bool {
        match self.relations.as_slice() {
            [] => true,
            [RangeTableEntry::Derived { query, .. }] => {
                // A one-row VALUES list is represented as SELECT with no
                // input. Only discard unused, side-effect-free expressions.
                query.relations.is_empty() && query.filter.is_empty()
                    && query.common_tables.is_empty() && query.having.is_empty()
                    && query.order.is_empty() && query.grouping.is_none()
                    && query.limit.is_none() && query.set.is_none() && query.lock.is_none()
                    && (0..query.projection.len()).all(|slot| query.scalar_projection(slot)
                        .is_some_and(|expr| !expr.contains_set_returning_call()
                            && !expr.exceeds_volatility(sql_types::postgres::routines::Volatility::Stable)))
            }
            _ => false,
        }
    }

}

mod singleton;
