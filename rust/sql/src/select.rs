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

mod query_catalog;
use query_catalog::QueryCatalog;
use optimizer::physical_planner::{join, scan::prepared};
use optimizer::Statistics;
mod presence;
use catalog_types::Table;
use executor::{ExecContext, StatementReader};
pub use executor::QueryBatches;
use query::{Expr, RelationRef, CatalogColumnId};
use catalog_types::FulltextIndex;
use plan_builder::{ColumnOrigin, PlanCatalog, ScanTable};
use physical_plan::{PrimaryKeySelection, Operator, PhysicalPlan, PrimaryScan, ScanAccess};
use sql_types::{ColumnDesc, SqlType};
use values::ScalarValue;
use std::collections::BTreeMap;

use binding::state::{Binder, StatementCatalog};
use catalog_types::{RelationLookup, TableName};
use std::cell::RefCell;
use std::collections::BTreeSet;
use crate::{QuerySource, TableReference};

pub(crate) use optimizer::logical_optimizer::constant_value;
use optimizer::logical_optimizer::constant_integer;

static OPTIMIZER: std::sync::LazyLock<optimizer::Optimizer> = std::sync::LazyLock::new(|| {
    optimizer::Optimizer::new(&optimizer::logical_optimizer::FoldIntegerKeys(constant_integer))
});

static WRITE_OPTIMIZER: std::sync::LazyLock<optimizer::Optimizer> = std::sync::LazyLock::new(|| {
    optimizer::Optimizer::for_write(&optimizer::logical_optimizer::FoldIntegerKeys(constant_integer))
});

pub(crate) enum ReadSource<T, V = Table> {
    Base(ReadTable<T>),
    View(V),
}

/// A relation can occur both directly and through a view in one statement.
/// Its effective role, and therefore its allowed columns, can differ.
#[derive(Default)]
pub(crate) struct ColumnChecks {
    pub(crate) definition: bool,
    returning: bool,
    permissions: BTreeMap<(Option<catalog_types::Oid>, catalog_types::Oid), ::catalog::ColumnAccess>,
}

impl ColumnChecks {
    pub fn add(&mut self, relation: &::catalog::ResolvedRelation<'_, '_>, actor: catalog_types::Oid,
        via: Option<catalog_types::Oid>) -> error::Result<()> {
        // A stored view may be defined before its owner receives SELECT.
        // The expanded query checks current grants each time the view runs.
        if self.definition { return Ok(()); }
        let grants = if self.returning && via.is_none() {
            relation.returning_grants(actor)?
        } else {
            relation.column_access(actor, via, sql_types::postgres::acl::Privileges::SELECT, false)?
        };
        if let Some(access) = grants {
            self.permissions.insert((via, relation.oid()), access);
        }
        Ok(())
    }

    fn enforce(self, query: &query::Query<'_>) -> error::Result<()> {
        if self.permissions.is_empty() { return Ok(()); }
        let mut denied = None;
        let visit = |via, oid, id| {
            if let Some(access) = self.permissions.get(&(via, oid)) {
                denied = access.require_select(id).err();
            }
            denied.is_some()
        };
        let stopped = if self.returning {
            query.visit_returning_columns(visit)
        } else {
            query.visit_selected_columns(visit)
        };
        if let Some(error) = denied { return Err(error.into()); }
        if stopped { return Err(sql_error::invalid_row()); }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ScanParameters<'a> {
    Describe,
    Execute(&'a [ScalarValue]),
    Custom(&'a [ScalarValue]),
}

/// Schema lookup and explicit authorization against one statement catalog.
pub(crate) trait ReadCatalog {
    fn transaction_micros(&self) -> Option<i64> { None }
    fn input_settings(&self) -> Option<&variables::SessionSettings> { None }
    fn languages(&self) -> crate::LanguageRegistry { Default::default() }
    type Metadata;
    type Table;
    type Index: Into<catalog::Oid>;

    fn lookup_source(&mut self, source: TableReference<'_>, checks: &mut ColumnChecks)
        -> error::Result<Option<ReadSource<Self::Metadata>>>;
    fn stored_source(
        &mut self,
        _: &RelationRef<'_>,
        _via: Option<catalog_types::Oid>,
        _checks: &mut ColumnChecks,
    ) -> error::Result<ReadSource<Self::Metadata, Box<query::Query<'static>>>> {
        Err(sql_error::unsupported())
    }
    fn catalog_index(&self, _table: &Self::Table, _encoding: row_store::IndexEncoding, _slots: &[usize])
        -> error::Result<Option<Self::Index>> { Ok(None) }
    fn authorize_select(&mut self, _metadata: &Self::Metadata) -> error::Result<()> { Ok(()) }
    fn common_input(&self, _: &Self::Metadata, _:usize)->bool {false}
    fn is_working_table(&self, _: &Self::Table) -> bool { false }

    fn prepare_scan(&mut self, metadata: Self::Metadata, instance: usize, only: bool,
        filters: &[query::Predicate], virtuals: query::VirtualColumns, parameters: ScanParameters<'_>) -> error::Result<Self::Table>;
    fn partition_lock_columns(&self, _: &Self::Table) -> error::Result<Option<Vec<u64>>> { Ok(None) }
    fn bind_index(&self, _: &Self::Table, _: catalog::Oid) -> error::Result<Self::Index> {
        Err(sql_error::unsupported())
    }
    fn require_base_storage(&mut self, table: &Self::Table) -> error::Result<()>;
    fn fulltext_indexes(&self, table: &Self::Table) -> error::Result<Vec<FulltextIndex>>;
    fn full_bitmap_index(&self, _: &Self::Table) -> error::Result<Option<Self::Index>> { Ok(None) }
    fn bitmap_key(&self, _: &Self::Table, _: u64, _range: bool) -> error::Result<Option<Self::Index>> { Ok(None) }
    fn covering_index(&self, table: &Self::Table, keys: &[u64], required: &[u64])
        -> error::Result<Option<plan_builder::OrderedIndex<Self::Index>>> {
        self.distinct_index(table, keys, required)
    }
    fn strict_point_index(&self, table: &Self::Table, key: u64)
        -> error::Result<Option<plan_builder::OrderedIndex<Self::Index>>> {
        self.covering_index(table, &[key], &[key])
    }
    fn required_input(&self, _table: &Self::Table, _slot: usize) -> error::Result<bool> {
        Ok(false)
    }
    fn record_equality_index(&self, _table: &Self::Table, _slot: usize)
        -> error::Result<Option<(Self::Index, Vec<sql_types::SqlType>)>> { Ok(None) }
    fn partial_join_index(&self, _table: &Self::Table, _key: u64, _filters: &[query::Predicate])
        -> error::Result<Option<(Self::Index, physical_plan::IndexSearch)>> { Ok(None) }
    fn positive_key_index(&self, _table: &Self::Table, _slot: usize)
        -> error::Result<Option<Self::Index>> { Ok(None) }
    fn probe_leaves(&self, _: &Self::Table, _: &Self::Table)
        -> error::Result<Vec<(usize,f32)>> { Ok(Vec::new()) }
    fn bind_probe(&self, _: &Self::Table) -> error::Result<Self::Table> { Err(sql_error::invalid_row()) }
    fn probe_partitions(&self, _: &Self::Table, _: &Self::Table)
        -> error::Result<Vec<(Self::Table, Self::Table, f32)>> { Ok(Vec::new()) }
    fn covering_scans_enabled(&self) -> bool { false }
    fn stored_column(&self, _table: &Self::Table, _slot: usize)
        -> error::Result<Option<u64>> { Ok(None) }
    fn complete_parent(&self, _leaves: &[&Self::Table]) -> error::Result<Option<Self::Table>> { Ok(None) }
    fn leaf_covering_index(&self, _table: &Self::Table, _keys: &[u64])
        -> error::Result<Option<plan_builder::OrderedIndex<Self::Index>>> { Ok(None) }
    fn leaf_key(&self, _table: &Self::Table, _column: u64)
        -> error::Result<(Option<f32>, Option<Self::Index>)> { Ok((None, None)) }
    fn expression_partitions(&self, _tables: [&Self::Table; 2], _expressions: &[[&query::Expr; 2]])
        -> error::Result<Vec<[(Self::Table, f32); 2]>> { Ok(Vec::new()) }
    fn leaf_fraction(&self, _: &Self::Table, _: usize, _: u64, _: &[(i64,i64)])
        -> error::Result<Option<f32>> { Ok(None) }
    fn join_subtrees(&self, _tables: [&Self::Table; 2], _keys: &[[u64; 2]],
        _filters: [&[query::Predicate]; 2], _bounds: Option<query::PartitionJoinBounds>) -> error::Result<Vec<[Vec<(Self::Table, f32)>; 2]>> { Ok(Vec::new()) }
    fn join_groups(&self,_tables:[&Self::Table;2],_keys:&[[u64;2]],_filters:[&[query::Predicate];2],_bounds:Option<query::PartitionJoinBounds>)
        ->error::Result<optimizer::physical_planner::partition::LeafGroups>{Ok(vec![])}
    fn aligned_leaves(&self,_tables:[&Self::Table;2],_keys:optimizer::physical_planner::partition::Keys<'_>,_bounds:std::ops::RangeInclusive<i64>)
        ->error::Result<Vec<optimizer::physical_planner::partition::Leaves>> {Ok(vec![])}
    fn leaf_covering(&self,_table:&Self::Table,_position:usize,_keys:&[u64])
        ->error::Result<Option<optimizer::physical_planner::scan::OrderedIndex>>{Ok(None)}
    fn leaf_bitmap(&self,_table:&Self::Table,_position:usize,_key:u64,_range:bool)
        ->error::Result<Option<catalog::Oid>>{Ok(None)}
    fn leaf_parameter(&self,_table:&Self::Table,_position:usize,_key:&Expr)
        ->error::Result<Option<catalog::Oid>>{Ok(None)}
    fn leaf_statistics_at(&self,_table:&Self::Table,_position:usize,_column:u64)
        ->error::Result<(Option<f32>,Option<catalog::Oid>)>{Ok((None,None))}
    fn leaf_frequencies(&self,_table:&Self::Table,_position:usize,_column:u64)
        ->error::Result<Vec<(i64,f32)>>{Ok(vec![])}
    fn join_leaves(&self, _tables:[&Self::Table;2], _keys:[u64;2], _inner:&Expr, _ordered:bool)
        ->error::Result<Vec<optimizer::physical_planner::join::fractional::Leaf>>{Ok(Vec::new())}
    fn aligned_partitions(&self, _tables: [&Self::Table; 2], _columns: [u64; 2],
        _keys: std::ops::RangeInclusive<i64>)
        -> error::Result<Vec<[(Self::Table, f32); 2]>> { Ok(Vec::new()) }
    fn pair_indexes(&self,_tables:[&Self::Table;3],_columns:[u64;3])
        ->error::Result<Vec<optimizer::physical_planner::membership::PartitionIndex>>{Ok(Vec::new())}
    fn partition_aggregation_enabled(&self) -> bool { false }
    fn partition_parallelism(&self, _: &Self::Table, _: &[Vec<(Self::Table,f32)>])
        -> error::Result<Option<plan_builder::PartitionParallelism>> { Ok(None) }
    fn grouping_partitions(&self, _: &Self::Table, _: &[query::Expr])
        -> error::Result<Option<Vec<Vec<(Self::Table, f32)>>>> { Ok(None) }
    fn aggregate_leaves(&self,_:&Self::Table)->error::Result<Vec<(usize,f32)>> {Ok(Vec::new())}
    fn extremum_leaves(&self, _table: &Self::Table, _column: u64)
        -> error::Result<Vec<optimizer::physical_planner::scan::LeafIndex>> { Ok(Vec::new()) }
    fn null_partitions(&self,_table:&Self::Table, _column:&Expr) -> error::Result<Vec<usize>> {Ok(vec![])}
    fn bind_leaf(&self,_table:&Self::Table,_position:usize)->error::Result<Self::Table>{Err(sql_error::invalid_row())}
    fn ordered_leaves(&self, _table: &Self::Table, _key: &query::Expr)
        -> error::Result<Vec<(Self::Table, Option<Self::Index>)>> { Ok(Vec::new()) }
    fn parameter_index(&self, _table: &Self::Table, _key: &query::Expr)
        -> error::Result<Option<(Self::Index, usize)>> { Ok(None) }
    fn distinct_index(&self, _table: &Self::Table, _keys: &[u64], _required: &[u64])
        -> error::Result<Option<plan_builder::OrderedIndex<Self::Index>>> { Ok(None) }
    fn parallel_aggregate_index(&self, _table: &Self::Table, _slot: usize, _scan: &mut plan_builder::ParallelScan)
        -> error::Result<Option<Self::Index>> { Ok(None) }
    fn parallel_scan(&self, _table: &Self::Table, _index: bool, _first: bool, _branches: usize)
        -> error::Result<Option<plan_builder::ParallelScan>> { Ok(None) }
    fn sort_enabled(&self) -> bool { true }
    fn seqscan_enabled(&self) -> bool { true }
    fn memoize_enabled(&self) -> bool { true }
    fn work_mem_bytes(&self) -> Option<usize> { None }
    fn debug_worker(&self) -> bool { false }
    fn worker_source(&self, _table:&Self::Table)->bool { false }
    fn presorted_aggregate_enabled(&self) -> bool { true }
    fn incremental_sort_enabled(&self) -> bool { true }
    fn eager_aggregate_enabled(&self) -> bool { true }
    fn hash_aggregation_enabled(&self) -> bool { true }
    fn tuple_index(
        &self, _table: &Self::Table, _filter: &[query::Predicate], _order: &[u64], _bounded: bool,
    ) -> error::Result<Option<(Self::Index, physical_plan::TupleSearch)>> { Ok(None) }
    fn find_index<V>(
        &self, table: &Self::Table,
        allowed: impl Fn(&[u8]) -> bool,
        match_column: impl FnMut(u64, bool) -> Option<V>,
    ) -> error::Result<Option<(Self::Index, V)>>;
}

/// Resolved table and the snapshot offered to the binder.
pub(crate) struct ReadTable<T> {
    pub virtuals: query::VirtualColumns,
    pub handle: T,
    pub name: Vec<u8>,
    pub columns: Table,
    pub slots: Vec<u64>,
    pub primary_key: Option<u64>,
    pub row_key: Vec<u64>,
    pub base_only: bool,
    pub ordinary_columns: bool,
    pub fulltext_columns: bool,
}

#[derive(Clone)]
pub struct SelectColumn {
    pub(crate) procedure_labels: Option<std::sync::Arc<crate::relation_names::ProcedureLabels>>,
    pub descriptor: ColumnDesc,
    pub display_length: Option<u32>,
    pub computed: bool,
    pub primary_key: bool,
    pub schema: Vec<u8>,
    pub table: Vec<u8>,
    pub original_table: Vec<u8>,
    pub name: Vec<u8>,
    pub original_name: Vec<u8>,
}

impl SelectColumn {
    pub fn procedure_label(&self, oid: sql_types::Oid) -> error::Result<std::borrow::Cow<'_, str>> {
        Ok(self.procedure_labels.as_ref().ok_or_else(sql_error::invalid_row)?.label(oid))
    }
}

pub(crate) struct CompiledQuery<T, I> {
    pub(crate) action_filter: bool,
    pub(crate) startup: Vec<std::sync::Arc<physical_expr::PhysicalExpr>>,
    pub(crate) records: Vec<RecordReference>,
    pub(crate) scalar_safety: Option<query::ParallelSafety>,
    pub(crate) requires_transaction: bool,
    pub(crate) locks_rows: bool,
    pub(crate) expanded: bool,
    pub(crate) retained_ctes: Option<Vec<(usize, PhysicalPlan<T, I>)>>,
    plan: PhysicalPlan<T, I>,
    parameter_types: BTreeMap<usize, SqlType>,
    columns: Vec<SelectColumn>,
    timeout_hint_us: Option<u64>,
}

impl<T, I> CompiledQuery<T, I> {
    pub(crate) fn into_physical(self) -> PhysicalPlan<T, I> { self.plan }

    pub(crate) fn supports_backward_scan(&self) -> bool {
        let mut node = &self.plan.root;
        while let Operator::Projection { input, .. }
            | Operator::Filter { input, .. }
            | Operator::Limit { input, .. } = node
        {
            node = input;
        }
        matches!(node, Operator::Scan { .. } | Operator::FunctionScan { .. }
            | Operator::Values { .. } | Operator::Sort { .. })
    }

    pub(crate) fn materialized(columns: Vec<SelectColumn>, values: Vec<Vec<ScalarValue>>) -> error::Result<Self> {
        let mut rows = Vec::with_capacity(values.len());
        for row in values {
            if row.len() != columns.len() {
                return Err(sql_error::invalid_row());
            }
            rows.push(physical_expr::ExpressionGroup::values(row.into_iter().zip(&columns).map(|(value, column)| {
                physical_expr::PhysicalExpr::constant(value, column.descriptor.sql_type.clone())
            }).collect()));
        }
        let output = sql_types::RowLayout::new(columns.iter().map(|c| c.descriptor.clone()).collect());
        Ok(Self {
            plan: PhysicalPlan { root: Operator::Values { rows }, output },
            columns, action_filter: false, startup: Vec::new(), records: Vec::new(), scalar_safety: None, requires_transaction: false, expanded: false, locks_rows: false, retained_ctes: None,
            parameter_types: BTreeMap::new(), timeout_hint_us: None,
        })
    }

}
impl<T, I> CompiledQuery<T, I> {
    pub(crate) fn root_mut(&mut self) -> &mut Operator<T, I> {
        &mut self.plan.root
    }

    pub(crate) fn root(&self) -> &Operator<T, I> {
        &self.plan.root
    }

    pub fn timeout_hint_us(&self) -> Option<u64> {
        self.timeout_hint_us
    }

    pub fn columns(&self) -> &[SelectColumn] {
        &self.columns
    }

    pub(crate) fn into_parameter_types(self) -> BTreeMap<usize, SqlType> {
        self.parameter_types
    }

    pub(crate) fn parameter_type(&self, slot: usize) -> Option<&SqlType> {
        self.parameter_types.get(&slot)
    }

    pub fn parameter_types(&self, count: usize) -> Vec<Option<SqlType>> {
        (0..count).map(|slot| self.parameter_type(slot).cloned()).collect()
    }

    pub(crate) fn streaming_scan(&self) -> Option<&T> {
        self.plan.streaming_scan()
    }

    pub fn primary_point_table(&self) -> Option<&T> {
        if self.expanded {
            return None;
        }
        let (table, access) = self.scan()?;
        matches!(access, ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Point(_))))
            .then_some(table)
    }

    pub(crate) fn sequential_scan(&self) -> Option<&T> {
        Self::plain_scan(&self.plan.root)
    }

    fn plain_scan(mut node: &Operator<T, I>) -> Option<&T> {
        while matches!(node, Operator::Projection { .. } | Operator::Filter { .. }) {
            node = node.unary_input()?;
        }
        match node {
            Operator::Scan { table, access: ScanAccess::Table(
                PrimaryScan::Serial(PrimaryKeySelection::Full)) } => Some(table),
            _ => None,
        }
    }

    pub(crate) fn scan(&self) -> Option<(&T, &ScanAccess<I>)> {
        let mut node = &self.plan.root;
        while let Some(input) = node.unary_input() {
            node = input;
        }
        let Operator::Scan { table, access } = node else { return None };
        Some((table, access))
    }

    /// Only the main scan is supplied by the writer. Nested reads, including
    /// reads of the same relation, retain the original statement snapshot.
    pub(crate) fn returning_input(&mut self, joined_ranges: usize) -> error::Result<&mut Vec<Vec<ScalarValue>>> {
        let Operator::Projection { input, .. } = &mut self.plan.root else {
            return Err(sql_error::unsupported());
        };
        let Operator::ScalarApply { outer, .. } = input.as_mut() else {
            return Err(sql_error::unsupported());
        };
        if !matches!(outer.as_ref(), Operator::Images { .. }) {
            // The writer supplies the target, captured source fields, then
            // OLD/NEW aliases. Only replace this exact input shape.
            let mut input = outer.as_ref();
            for _ in 0..joined_ranges {
                let Operator::Join { outer, inner: physical_plan::Inner::Table(_), .. } = input else {
                    return Err(sql_error::unsupported());
                };
                input = outer;
            }
            if !matches!(input, Operator::Scan { .. }) { return Err(sql_error::unsupported()); }
            **outer = Operator::Images { rows: Vec::new() };
        }
        let Operator::Images { rows } = outer.as_mut() else {
            return Err(sql_error::unsupported());
        };
        Ok(rows)
    }

    pub fn execute<R>(
        &self, parameters: &[ScalarValue], reader: &R, control: ExecContext<'_>,
        eval: physical_expr::EvalContext<'_>,
        consume: impl FnMut(QueryBatches<'_, R::Error>) -> Result<(), R::Error>,
    ) -> Result<(), R::Error>
    where
        R: StatementReader<Table = T, Index = I>,
    {
        executor::execute(&self.plan, parameters, reader, control, eval, consume)
    }
}

pub(crate) enum SelectPurpose<'a> {
    Returning { parameters: binding::state::Parameters<'a>, insert: bool },
    /// The first range supplies an internal locator. Check SELECT on
    /// explicit target references and all independent source ranges.
    JoinedWrite(binding::state::Parameters<'a>),
    WriteSource(binding::state::Parameters<'a>),
    Execute(binding::state::Parameters<'a>),
    Explain(binding::state::Parameters<'a>),
    View,
}

enum StoredAccess {
    Caller,
    Owner(catalog_types::Oid),
}

pub(crate) struct AnalyzedSelect<'sql, C: ReadCatalog> {
    pub(crate) query: query::Query<'sql>,
    pub(crate) write_input: Option<crate::write::WriteInput>,
    pub(crate) guard_write: bool,
    pub(crate) write_action: Option<optimizer::logical_plan::SourceAction>,
    function_settings: Option<crate::CompileSettings>,
    stored_access: Option<StoredAccess>,
    views: std::collections::BTreeSet<catalog_types::Oid>,
    catalog: C,
    tables: Vec<ReadTable<C::Metadata>>,
    parallel: bool,
    index_scan: bool,
    joins: plan_builder::JoinMethods,
    collapse: crate::settings::CollapseLimits,
    timeout_hint_us: Option<u64>,
}

impl AnalyzedSelect<'_, &crate::rows::Access<'_>> {
    /// A direct column has a complete descriptor at bind time. The CTE
    /// visitor can expose it to its single consumer without building a scan.
    pub(crate) fn direct_column(&self) -> Option<SelectColumn> {
        let [table]=self.tables.as_slice() else{return None};
        let [target]=self.query.projection.as_slice() else{return None};
        let [query::RangeTableEntry::Table(source)]=self.query.relations.as_slice() else{return None};
        let Expr::Column(query::ColumnRef::Column(var))=&target.expression else{return None};
        let id=var.catalog_id()?.0;
        let column=table.columns.columns.iter().find(|c|c.id==id)?;
        if var.generated || !matches!(table.handle,crate::rows::Source::Stored(..))
            || self.query.set.is_some() || self.query.grouping.is_some() || !self.views.is_empty()
            || self.query.lock.is_some() || self.query.options.distinct || !self.query.filter.is_empty()
            || self.query.limit.is_some() || !self.query.subqueries.is_empty() || !self.query.common_tables.is_empty()
        {return None}
        Some(SelectColumn{
            procedure_labels:None,descriptor:column.column_type.clone(),display_length:None,computed:false,
            primary_key:table.row_key.contains(&id)&&table.row_key.first()!=Some(&catalog::TABLE_OID_COLUMN),
            schema:table.columns.schema.clone(),table:source.alias.as_deref().unwrap_or(&source.name).to_vec(),
            original_table:table.name.clone(),name:target.display_name.to_vec(),
            original_name:target.original_name.as_deref().unwrap_or_default().to_vec(),
        })
    }
    pub(crate) fn cursor_locator(&mut self) -> error::Result<Option<::catalog::RelationVersion>> {
        let [table] = self.tables.as_slice() else { return Ok(None) };
        let query = &mut self.query;
        let Some(key) = table.primary_key else { return Ok(None) };
        if !matches!(&table.handle, crate::rows::Source::Stored(..))
            || !matches!(query.relations.as_slice(), [query::RangeTableEntry::Table(_)])
            || query.options.distinct || query.set.is_some() || query.grouping.is_some()
            || !query.having.is_empty() || !query.order.is_empty()
            || query.projection.iter().any(|item| {
                item.expression.contains_aggregate() || item.expression.contains_window()
                    || item.expression.contains_set_returning_call()
            })
        {
            return Ok(None);
        }
        let column = table.columns.columns.iter().find(|column| column.id == key)
            .ok_or_else(sql_error::invalid_row)?;
        let var = query::Var {
            relation: query::RelationIndex(0),
            identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(column.id)),
            column_type: column.column_type.clone(),
            width: column.width,
            generated: false,
        };
        query.projection.push(query::TargetEntry {
            sql_type: Some(column.column_type.sql_type.clone()),
            expression: query::Expr::Column(query::ColumnRef::Column(var)),
            source_name: Default::default(), original_name: None, display_name: Default::default(),
            from_star: false, explicit_alias: false, parameter_template: None,
        });
        Ok(Some(::catalog::RelationVersion {
            oid: table.columns.id,
            revision: table.columns.version,
        }))
    }
}

impl<C: ReadCatalog> AnalyzedSelect<'_, C> {
    pub(crate) fn can_inline_cte(&self) -> bool {
        self.views.is_empty() && !self.query.locks_rows() && !self.query.contains_volatile_calls()
    }
    pub(crate) fn range_slots(&self, range: usize) -> Option<&[u64]> {
        let query::RangeTableEntry::Table(reference) = self.query.relations.get(range)? else { return None };
        Some(&self.tables.iter().find(|t| t.columns.id == reference.id)?.slots)
    }

    pub(crate) fn single_base_table(&self) -> Option<&ReadTable<C::Metadata>> {
        match self.tables.as_slice() {
            [table] if self.views.is_empty() => Some(table),
            _ => None,
        }
    }
}

struct SelectCatalog<'a, C: ReadCatalog> {
    binder: Binder<'a>,
    returning: bool,
    sources: RefCell<ReadSources<C>>,
}

struct ReadSources<C: ReadCatalog> {
    catalog: C,
    tables: Vec<ReadTable<C::Metadata>>,
    views: BTreeSet<catalog_types::Oid>,
    checks: ColumnChecks,
}

impl<C: ReadCatalog> StatementCatalog for SelectCatalog<'_, C> {
    fn binder(&self) -> &Binder<'_> {
        &self.binder
    }

    fn lookup_source(&self, name: &TableName<'_>) -> error::Result<RelationLookup> {
        let mut sources = self.sources.borrow_mut();
        let ReadSources { catalog, tables, views, checks } = &mut *sources;
        let reference = TableReference {
            schema: name.schema_explicit.then_some(name.schema),
            name: name.name,
        };
        let Some(source) = catalog.lookup_source(reference, checks)? else {
            return Ok(RelationLookup::Missing);
        };
        let schema = match source {
            ReadSource::Base(mut table) => {
                if self.returning {
                    table.columns.columns.push(catalog_types::Column {
                        id: catalog::XMAX_COLUMN,
                        name: b"xmax".to_vec(),
                        visibility: catalog_types::ColumnVisibility::Hidden,
                        width: catalog_types::ColumnWidth::Default,
                        not_null_for_read: true,
                        auto_increment: false,
                        generated: false,
                        column_type: binding::column_type(sql_types::Oid::XID.sql_type(), false)?,
                    });
                    table.slots.push(catalog::XMAX_COLUMN);
                }
                let schema = table.columns.clone();
                tables.push(table);
                schema
            }
            ReadSource::View(schema) => {
                views.insert(schema.id);
                schema
            }
        };
        Ok(RelationLookup::Table(schema))
    }
}

mod inline;

/// Resolve and authorize one SELECT. A view stores this tree before rewrite.
pub(crate) fn analyze_select<'sql, C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>,
    schema: &'sql [u8],
    query: QuerySource<'sql>,
    purpose: SelectPurpose<'_>,
    catalog: impl FnOnce() -> error::Result<C>,
) -> error::Result<AnalyzedSelect<'sql, C>> {
    let QuerySource {
        node,
        source: sql,
        settings,
    } = query;
    let query = node.as_query().ok_or_else(sql_error::unsupported)?;
    let (parallel, timeout_hint_us) =
        binding::native_read_options(query).ok_or_else(sql_error::unsupported)?;
    let mut context = settings.binding(schema, parallel);
    context.retain_column_labels = matches!(purpose, SelectPurpose::Explain(_));
    let parameters = match purpose {
        SelectPurpose::Returning { parameters, .. } | SelectPurpose::Execute(parameters)
        | SelectPurpose::Explain(parameters) | SelectPurpose::WriteSource(parameters)
        | SelectPurpose::JoinedWrite(parameters) => parameters,
        SelectPurpose::View => {
            context.view_definition = true;
            binding::state::Parameters::Simple
        }
    };
    let catalog = catalog()?;
    let input = match parameters {
        binding::state::Parameters::Bound(_, _) => None,
        _ => catalog.input_settings().zip(catalog.transaction_micros())
            .map(|(settings, transaction)| crate::temporal::Input::new(settings, transaction)),
    };
    let languages = catalog.languages();
    let statement = SelectCatalog {
        binder: Binder::new(resolver, parameters)
            .with_temporal_input(input.as_ref().map(|i| i as &dyn binding::TemporalConverter))
            .with_language_errors(move |call, name, ty| {
                match languages.handler(call.language) {
                    Ok(handler) => handler.unresolved_argument(name, ty),
                    Err(error) => error,
                }
            }),
        returning: matches!(purpose, SelectPurpose::Returning { .. }),
        sources: RefCell::new(ReadSources {
            catalog,
            tables: Vec::new(),
            views: BTreeSet::new(),
            checks: ColumnChecks {
                definition: matches!(purpose, SelectPurpose::View),
                returning: matches!(purpose, SelectPurpose::Returning { insert: true, .. } | SelectPurpose::JoinedWrite(_)),
                ..ColumnChecks::default()
            },
        }),
    };
    let bound = if matches!(purpose, SelectPurpose::WriteSource(_) | SelectPurpose::JoinedWrite(_)) {
        binding::bind_write_source(node, sql, context, &statement)
    } else {
        binding::bind_native_read(node, sql, context, &statement)
    };
    let ReadSources { mut catalog, tables, views, checks } = statement.sources.into_inner();
    // Check privilege even when binding rejected a column on a table it resolved.
    for table in &tables {
        catalog.authorize_select(&table.handle)?;
    }
    let bound = bound?.ok_or_else(sql_error::unsupported)?;
    let clause = if matches!(purpose, SelectPurpose::Returning { .. }) {
        Some("RETURNING")
    } else if query.values_list() && !matches!(purpose, SelectPurpose::WriteSource(_)) {
        Some("VALUES")
    } else {
        None
    };
    if let Some(clause) = clause {
        for (source, target) in query.projections().zip(&bound.projection) {
            binding::srf::Placement::Clause(clause)
                .check(&target.expression, Some(source.expression().span().start))?;
        }
    }
    checks.enforce(&bound)?;
    Ok(AnalyzedSelect {
        function_settings: matches!(purpose, SelectPurpose::Execute(_) | SelectPurpose::Explain(_))
            .then_some(settings),
        query: bound,
        write_input: None, guard_write: false, write_action: None,
        stored_access: None,
        views,
        catalog,
        tables,
        parallel: parallel && settings.parallel_scan,
        index_scan: settings.index_scan,
        joins: settings.joins,
        collapse: settings.collapse,
        timeout_hint_us,
    })
}

/// Admit the SQL clauses implemented by the native read pipeline.
/// Compile a SELECT against catalog metadata and the caller's SELECT privileges.
pub fn prepare_select<C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>,
    schema: &[u8],
    query: QuerySource<'_>,
    parameters: binding::state::Parameters<'_>,
    scans: ScanParameters<'_>,
    catalog: impl FnOnce() -> error::Result<C>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    let analyzed = analyze_select(resolver, schema, query, SelectPurpose::Execute(parameters), catalog)?;
    plan_observing_rewrite(resolver, analyzed, scans, |_| Ok(()))
}

impl<C: ReadCatalog> AnalyzedSelect<'_, C> {
    pub(crate) fn plan(self, resolver: ::catalog::Resolver<'_, '_>) -> error::Result<CompiledQuery<C::Table, C::Index>> {
        plan_observing_rewrite(resolver, self, ScanParameters::Execute(&[]), |_| Ok(()))
    }
}

/// Stored rules have no live table handles. Reopen all referenced relations
/// using the rule owner's permissions before planning the refresh.
pub(crate) fn plan_stored<C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>, catalog: C, owner: catalog_types::Oid, query: query::Query<'static>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    stored_definition(resolver, catalog, owner, query)?.plan(resolver)
}

pub(crate) fn stored_definition<'q, C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>, catalog: C, owner: catalog_types::Oid, query: query::Query<'q>,
) -> error::Result<AnalyzedSelect<'q, C>> {
    plan_definition(resolver, catalog, StoredAccess::Owner(owner), query)
}

pub(crate) fn plan_policy<C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>, catalog: C, query: query::Query<'static>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    plan_definition(resolver, catalog, StoredAccess::Caller, query)?.plan(resolver)
}

fn plan_definition<'q, C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>, catalog: C, access: StoredAccess, query: query::Query<'q>,
) -> error::Result<AnalyzedSelect<'q, C>> {
    for oid in query.called_functions() {
        resolver.require_execute(oid)?;
    }
    Ok(AnalyzedSelect {
        query, catalog, write_input: None, guard_write: false, write_action: None, function_settings: None, stored_access: Some(access), views: Default::default(), tables: Vec::new(),
        parallel: false, index_scan: true, joins: plan_builder::JoinMethods::default(), collapse: Default::default(), timeout_hint_us: None,
    })
}

/// Locking clauses require UPDATE on at least one column of each
/// named target, and the same right through each view owner.
fn authorize_row_locks(
    resolver: ::catalog::Resolver<'_, '_>, query: &mut query::Query<'_>, via: Option<catalog_types::Oid>,
) -> error::Result<()> {
    use query::RangeTableEntry;
    if query.lock.is_some() {
        for (slot, source) in query.relations.iter().enumerate() {
            if !query.lock_targets.is_empty() && !query.lock_targets.contains(&query::RelationIndex(slot)) { continue; }
            let table = match source {
                RangeTableEntry::Table(table) | RangeTableEntry::View { table, .. } => table,
                _ => continue,
            };
            if table.id == catalog_types::Oid::INVALID { continue; }
            let relation = resolver.relation(::catalog::TableName {
                schema: std::str::from_utf8(&table.schema)?, table: std::str::from_utf8(&table.name)?,
            })?.ok_or(::catalog::Error::TableNotFound)?;
            relation.column_access(resolver.current_role()?, via,
                sql_types::postgres::acl::Privileges::UPDATE, false)?;
        }
        // Move a single unfiltered lock into the view's scan. Never lock
        // the entire inner relation on behalf of a filtered outer query.
        if query.filter.is_empty() && query.limit.is_none() {
            if let [RangeTableEntry::View { query: child, .. }] = &mut query.relations[..] {
                if child.lock.is_none() {
                    child.lock = query.lock.take();
                    query.lock_targets.clear();
                }
            }
        }
    }
    for child in &mut query.subqueries { authorize_row_locks(resolver, child, via)?; }
    for cte in &mut query.common_tables { authorize_row_locks(resolver, &mut cte.query, via)?; }
    for source in &mut query.relations {
        match source {
            RangeTableEntry::Derived { query, .. } => authorize_row_locks(resolver, query, via)?,
            RangeTableEntry::View { table, query } => authorize_row_locks(resolver, query, Some(table.id))?,
            _ => (),
        }
    }
    Ok(())
}

/// A direct call on simple attributes can be cheaper than one operator.
/// Never move an untrusted expression ahead of a security barrier.
/// EXPLAIN can inspect the actual expanded tree before optimization consumes it.
pub(crate) fn plan_observing_rewrite<C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>,
    analyzed: AnalyzedSelect<'_, C>,
    scans: ScanParameters<'_>,
    observe: impl FnOnce(&query::Query<'_>) -> error::Result<()>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    plan_with_origins(resolver, analyzed, scans, None, observe)
}

/// Only EXPLAIN observes the input boundaries erased by lowering.
pub(crate) trait PlanOrigins<T, I> {
    fn target_observer(&self) -> plan_builder::TargetObserver;
    fn retained_definitions(&mut self, names: Vec<String>);
    fn partition(&self, parent: &T, leaf: &T);
    fn write_partitions(&mut self, parent: &T, leaves: &[T]) -> error::Result<()>;
    fn complete_parent(&self, leaves: &[&T], parent: &T);
    fn partition_pairs(&self, parents: [&T; 2], pairs: &[[(T, f32); 2]]) {
        for pair in pairs {
            for (parent, (leaf, _)) in parents.into_iter().zip(pair) {
                self.partition(parent, leaf);
            }
        }
    }
    fn work_table(&mut self, key: &std::sync::Arc<physical_expr::PhysicalExpr>,
        work: &optimizer::WorkTable<'_>, columns: &[query::TargetEntry<'_>]);
    fn function(&mut self, function: &std::sync::Arc<physical_expr::PhysicalExpr>, argument: &query::Expr,
        alias: &[u8], columns: &[Vec<u8>]);
    fn rebind_function(&mut self, old: &std::sync::Arc<physical_expr::PhysicalExpr>,
        new: &std::sync::Arc<physical_expr::PhysicalExpr>);
    fn root(&mut self, replaced_aggregate: bool);
    fn rejection_labels(&mut self, query: &query::Query<'_>, resolver: catalog::Resolver<'_, '_>);
    fn bind_rejection(&mut self, gate: &std::sync::Arc<physical_expr::PhysicalExpr>);
    fn empty_join(&mut self, gate: &std::sync::Arc<physical_expr::PhysicalExpr>, input: &physical_plan::Operator<T, I>,
        lateral: Option<&physical_plan::Projection>);
    fn expanded(&mut self, query: &query::Query<'_>, resolver: catalog::Resolver<'_, '_>) -> error::Result<()>;
    fn scan(&mut self, scan: &ScanTable<T>, labels: Option<&query::ColumnLabels<'_>>);
    fn inline(&mut self, origin: &ColumnOrigin, input: &physical_plan::Inner<T, I>,
        columns: &[query::TargetEntry<'_>], aliases: &[std::borrow::Cow<'_, [u8]>]);
}


pub(crate) fn plan_with_origins<'sql, C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>,
    analyzed: AnalyzedSelect<'sql, C>,
    scans: ScanParameters<'_>,
    origins_observer: Option<&mut dyn PlanOrigins<C::Table, C::Index>>,
    observe: impl FnOnce(&query::Query<'_>) -> error::Result<()>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    plan_with_sample(resolver, analyzed, scans, origins_observer, observe, None)
        .map(|(plan, _)| plan)
}

type SampledQuery<T, I> = (CompiledQuery<T, I>, Option<f64>);
type ScanSampler<'a, M> = dyn Fn(
    &M, &prepared::Equality, &std::collections::BTreeSet<u64>,
) -> error::Result<Option<prepared::Estimate>> + 'a;

pub(crate) struct PreparedScan<'a, M> {
    pub parameters: optimizer::logical_optimizer::Parameters<'a>,
    pub equality: &'a ScanSampler<'a, M>,
}

pub(crate) fn plan_with_sample<'sql, C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>,
    analyzed: AnalyzedSelect<'sql, C>,
    scans: ScanParameters<'_>,
    origins_observer: Option<&mut dyn PlanOrigins<C::Table, C::Index>>,
    observe: impl FnOnce(&query::Query<'_>) -> error::Result<()>,
    prepared: Option<PreparedScan<'_, C::Metadata>>,
) -> error::Result<SampledQuery<C::Table, C::Index>> {
    let input=prepare_read(resolver,analyzed,scans,origins_observer,observe,prepared)?;
    let ReadInput {plan,rules,purpose, mut context}=input;
    let plan=optimizer::optimize(plan,&mut context.storage,rules,purpose)?;
    context.generate(plan)
}

/// A statement owns its authorized inputs until the entire logical plan
/// has been selected. A materialized CTE and its consumer can therefore
/// be planned together while keeping independent authorization scopes.
pub(crate) struct ReadInput<'sql,'a,'b,C:ReadCatalog>{
    plan: optimizer::LogicalPlan<'sql>,
    rules:&'static optimizer::Optimizer,
    purpose:optimizer::Purpose<'a>,
    context:ReadContext<'a,'b,C>,
}

impl<'sql,'a,'b,C:ReadCatalog> ReadInput<'sql,'a,'b,C> {
    pub(crate) fn command(resolver: ::catalog::Resolver<'a,'a>, analyzed:AnalyzedSelect<'sql,C>,
        observer:Option<&'b mut dyn PlanOrigins<C::Table,C::Index>>) ->error::Result<Self>{
        prepare_read(resolver,analyzed,ScanParameters::Execute(&[]),observer, |_|Ok(()),None)
    }
    pub(crate) fn membership<P:ReadCatalog<Table=C::Table,Index=C::Index>>(mut self,source:Option<ReadInput<'_,'_,'_,P>>)->error::Result<(Option<CompiledQuery<C::Table,C::Index>>,CompiledQuery<C::Table,C::Index>)>{
        let (source,mut context)=source.map(|input|((input.plan,input.purpose),input.context)).unzip();
        let producer=source.zip(context.as_mut())
            .map(|((plan,purpose),context)|(plan,&mut context.storage,purpose));
        let (first,main)=optimizer::optimize_membership(producer,(self.plan,&mut self.context.storage,self.purpose),self.rules)?;
        let first=first.zip(context).map(|(plan,context)|context.generate(plan).map(|(plan,_)|plan)).transpose()?;
        Ok((first,self.context.generate(main)?.0))
    }
}

struct ReadContext<'a,'b,C:ReadCatalog>{
    storage:StorageCatalog<'a,'b,C>,
    records:Vec<RecordReference>,
    requires_transaction:bool,
    scalar_safety:Option<query::ParallelSafety>,
    expanded:bool,
    timeout_hint_us:Option<u64>,
}

fn prepare_read<'sql,'a,'b, C: ReadCatalog>(
    resolver: ::catalog::Resolver<'a,'a>,
    analyzed: AnalyzedSelect<'sql, C>,
    scans: ScanParameters<'a>,
    mut origins_observer: Option<&'b mut dyn PlanOrigins<C::Table, C::Index>>,
    observe: impl FnOnce(&query::Query<'_>) -> error::Result<()>,
    prepared: Option<PreparedScan<'a, C::Metadata>>,
) -> error::Result<ReadInput<'sql,'a,'b,C>> {
    let AnalyzedSelect {
        query: mut bound,
        write_input,
        guard_write, write_action,
        function_settings,
        stored_access,
        views,
        mut catalog,
        mut tables,
        parallel,
        index_scan,
        joins,
        collapse,
        timeout_hint_us,
    } = analyzed;
    let stored_owner = match stored_access { Some(StoredAccess::Owner(oid)) => Some(oid), _ => None };
    let expanded = stored_access.is_some() || !views.is_empty();
    if expanded {
        let mut checks = ColumnChecks::default();
        rewrite::expand_views::<error::Error>(
            &mut bound,
            stored_access.is_none().then_some(&views),
            |reference, owner| match catalog.stored_source(reference, owner.or(stored_owner), &mut checks)? {
                ReadSource::Base(table) => {
                    catalog.authorize_select(&table.handle)?;
                    tables.push(table);
                    Ok(None)
                }
                ReadSource::View(query) => Ok(Some(query)),
            },
            |failure| {
                use sql_error::{Diagnostic, SqlState};
                match failure {
                    rewrite::ViewError::Recursion => Diagnostic::error(
                        SqlState::INVALID_RECURSION,
                        "infinite recursion detected in rules for relation",
                    ),
                    rewrite::ViewError::Limit => {
                        Diagnostic::error(SqlState::PROGRAM_LIMIT_EXCEEDED, "view nesting limit exceeded")
                    }
                }.into()
            },
        )?;
        checks.enforce(&bound)?;
        if let Some(observer) = &mut origins_observer { observer.expanded(&bound, resolver)?; }
    }
    authorize_row_locks(resolver, &mut bound, stored_owner)?;
    let has_write_target = write_input.is_some();
    if let Some(input) = write_input {
        input.project(&mut bound)?;
    }
    rewrite::expand_virtuals(&mut bound, tables.iter().filter(|table| !table.virtuals.is_empty()).map(|table| {
        // A physical key (or tableoid on a keyless source) is never NULL
        // on a real tuple, even if every user column can be NULL.
        let columns = &table.columns.columns;
        let presence = columns.iter().find(|c| Some(&c.id) == table.row_key.first())
            .or_else(|| columns.iter().find(|c| c.id == catalog::TABLE_OID_COLUMN))
            .map(|column| query::Var {
                relation: query::RelationIndex(0),
                identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(column.id)),
                column_type: column.column_type.clone(),
                generated: false, width: column.width,
            });
        (table.columns.id, (&table.virtuals, presence))
    }));
    let records = record_references(&bound);
    rewrite::normalize(&mut bound);
    observe(&bound)?;
    presence::guard(&mut bound, &tables);
    // Resolve names while EXPLAIN can still see the original scope. The
    // observer associates them with a gate only for a proven empty plan.
    if let Some(observer) = &mut origins_observer {
        if !bound.filter.is_empty() || bound.relations.len() > 1 {
            observer.rejection_labels(&bound, resolver);
        }
    }
    let scalar_safety = scalar_function_safety(&bound);
    let requires_transaction = bound.requires_transaction();
    let locks_rows = bound.locks_rows();
    let search = (!has_write_target).then_some(join::Search {
        collapse_limit: collapse.join, geqo_threshold: collapse.geqo_threshold,
    });
    let (rules, purpose) = if has_write_target {
        (&*WRITE_OPTIMIZER, optimizer::Purpose::WriteSource { guard: guard_write })
    } else {
        (&*OPTIMIZER, optimizer::Purpose::Read {
            parameters: prepared.as_ref().map(|request| request.parameters),
            allow_worker: !locks_rows && !requires_transaction,
        })
    };
    let plan = optimizer::logical_plan::build(bound)?.for_action(write_action);
    let tables = AuthorizedInputs::bind(tables, plan.sources())?;
    let storage = StorageCatalog { function_settings, sampler: prepared.as_ref().map(|request| request.equality), parallel, search, collapse, resolver, scans, locks_rows, origins_observer, catalog, tables, index_scan, joins };
    Ok(ReadInput{plan,rules,purpose,context:ReadContext{
        storage,records,requires_transaction,scalar_safety,expanded,timeout_hint_us,
    }})
}

impl<C:ReadCatalog> ReadContext<'_, '_, C>{
    fn generate(self,mut plan:optimizer::LogicalPlan<'_,AuthorizedInputs<C::Metadata,C::Table>>)->error::Result<SampledQuery<C::Table,C::Index>>{
        let Self{mut storage,records,requires_transaction,scalar_safety,expanded,timeout_hint_us}=self;
        let parallel=storage.parallel;
        let locks_rows=storage.locks_rows;
        let mut init_plans = None;
        if let Some(retained) = plan.take_initializers() {
            if let Some(observer) = &mut storage.origins_observer {
                observer.retained_definitions(retained.names);
            }
            let mut plans = Vec::new();
            for (i, plan) in retained.definitions {
                let init = plan_builder::build_init(plan, &mut storage, parallel)?;
                plans.push((i, init));
            }
            plans.reverse();
            init_plans = Some(plans);
        }
        let scan_cost = plan.scan_cost();
        let action_filter = plan.action_filter();
        let options = plan_builder::QueryOptions {
            parallel,
        };
        let built = plan_builder::build_query(plan, &mut storage, options)?;
        let mut plan = make_plan(built);
        plan.retained_ctes = init_plans;
        plan.action_filter = action_filter;
        plan.scalar_safety = scalar_safety;
        plan.records = records;
        plan.requires_transaction = requires_transaction;
        plan.locks_rows = locks_rows;
        plan.expanded = expanded;
        plan.timeout_hint_us = timeout_hint_us;
        Ok((plan, scan_cost))
    }
}

/// Match the snapshot's original handles before any join or CTE rewrite.
/// The selected and discarded scans share this single-use registry.
struct AuthorizedInputs<M,T> {
    entries: Vec<Option<ReadTable<InputHandle<M,T>>>>,
    // Leaf handles are bound to the same authorized scan as their parent.
    groups: std::collections::BTreeMap<usize,Vec<Vec<(T,f32)>>>,
    remaining: usize,
}

impl<M,T> AuthorizedInputs<M,T> {
    fn bind(mut tables: Vec<ReadTable<M>>, sources: &[optimizer::SourceIdentity]) -> error::Result<Self> {
        if tables.len() != sources.len() { return Err(sql_error::invalid_row()); }
        for (slot, source) in sources.iter().enumerate() {
            let index = tables[slot..].iter().position(|table| {
                table.columns.id == source.table && table.columns.version == source.version
            }).ok_or_else(sql_error::invalid_row)?;
            tables[slot..=slot+index].rotate_right(1);
        }
        Ok(Self { groups:Default::default(), remaining: tables.len(), entries: tables.into_iter().map(|table| table.map_handle(|handle| Ok(InputHandle::Source(handle))).map(Some))
            .collect::<error::Result<Vec<_>>>()? })
    }

    fn take(&mut self, source: &optimizer::ScanBinding<'_>) -> error::Result<ReadTable<InputHandle<M,T>>> {
        let entry = self.entries.get_mut(source.instance()).ok_or_else(sql_error::invalid_row)?;
        if !entry.as_ref().is_some_and(|table| table.columns.id == source.id && table.columns.version == source.version) {
            return Err(sql_error::invalid_row());
        }
        self.remaining -= 1;
        entry.take().ok_or_else(sql_error::invalid_row)
    }

    fn get(&self, source: &optimizer::ScanBinding<'_>) -> error::Result<&ReadTable<InputHandle<M,T>>> {
        self.entries.get(source.instance()).and_then(Option::as_ref).ok_or_else(sql_error::invalid_row)
    }

    fn iter(&self) -> impl Iterator<Item = &ReadTable<InputHandle<M,T>>> {
        self.entries.iter().flatten()
    }

    fn single(&self) -> Option<&ReadTable<InputHandle<M,T>>> {
        if self.remaining == 1 { self.iter().next() } else { None }
    }
}

struct StorageCatalog<'a, 'b, C: ReadCatalog> {
    function_settings: Option<crate::CompileSettings>,
    sampler: Option<&'a ScanSampler<'a, C::Metadata>>,
    parallel: bool,
    search: Option<join::Search>,
    collapse: crate::settings::CollapseLimits,
    locks_rows: bool,
    origins_observer: Option<&'b mut dyn PlanOrigins<C::Table, C::Index>>,
    scans: ScanParameters<'a>,
    resolver: ::catalog::Resolver<'a, 'a>,
    index_scan: bool,
    joins: plan_builder::JoinMethods,
    catalog: C,
    tables: AuthorizedInputs<C::Metadata,C::Table>,
}

enum InputHandle<M, T> {
    Source(M),
    Ready(T),
}

impl<T> ReadTable<T> {
    fn map_handle<U>(self, map: impl FnOnce(T) -> error::Result<U>) -> error::Result<ReadTable<U>> {
        let Self { handle, virtuals, name, columns, slots, primary_key, row_key,
            base_only, ordinary_columns, fulltext_columns } = self;
        Ok(ReadTable { handle: map(handle)?, virtuals, name, columns, slots, primary_key,
            row_key, base_only, ordinary_columns, fulltext_columns })
    }
}

impl<C: ReadCatalog> StorageCatalog<'_, '_, C> {
    fn ready(&self, source: &optimizer::ScanBinding<'_>) -> error::Result<&C::Table> {
        match &self.tables.get(source)?.handle {
            InputHandle::Ready(handle) => Ok(handle),
            _ => Err(sql_error::invalid_row()),
        }
    }
}

impl<C: ReadCatalog> optimizer::physical_planner::scan::AccessCatalog for StorageCatalog<'_, '_, C> {
    type AccessError = error::Error;

    fn prepare_access(&mut self, source: &optimizer::ScanBinding<'_>, predicates: &[query::Predicate]) -> error::Result<()> {
        let entry = self.tables.entries.get_mut(source.instance()).ok_or_else(sql_error::invalid_row)?;
        // Several access methods can share the same unrestricted instance.
        if predicates.is_empty() && matches!(entry.as_ref().map(|table| &table.handle), Some(InputHandle::Ready(_))) {
            return Ok(());
        }
        let mut table = entry.take().ok_or_else(sql_error::invalid_row)?;
        let virtuals = std::mem::take(&mut table.virtuals);
        *entry = Some(table.map_handle(|handle| {
            let InputHandle::Source(metadata) = handle else { return Err(sql_error::invalid_row()) };
            let handle = self.catalog.prepare_scan(metadata, source.instance(), source.only, predicates, virtuals, self.scans)?;
            Ok(InputHandle::Ready(handle))
        })?);
        Ok(())
    }

    fn scan_metadata(&self, source: &optimizer::ScanBinding<'_>) -> error::Result<optimizer::physical_planner::scan::ScanMetadata<'_>> {
        let table = self.tables.get(source)?;
        Ok(optimizer::physical_planner::scan::ScanMetadata {
            primary: table.primary_key, row_key: &table.row_key,
            columns: &table.columns.columns, width: table.slots.len(), ordinary: table.ordinary_columns, fulltext: table.fulltext_columns,
        })
    }

    fn probe_leaves(&self,outer:&optimizer::ScanBinding<'_>,inner:&optimizer::ScanBinding<'_>)
        -> error::Result<Vec<(usize, f32)>> {
        self.catalog.probe_leaves(self.ready(outer)?, self.ready(inner)?)
    }
    fn parallel_safe(&self, oid: sql_types::Oid) -> error::Result<bool> {
        Ok(self.resolver.routine_parallel_safe(oid)?)
    }
    fn parallel_aggregate_access(&self,source:&optimizer::ScanBinding<'_>,column:u64,scan:&mut plan_builder::ParallelScan)
        ->error::Result<Option<sql_types::Oid>>{
        let slot=self.tables.get(source)?.slots.iter().position(|id|*id==column).ok_or_else(sql_error::invalid_row)?;
        Ok(self.catalog.parallel_aggregate_index(self.ready(source)?,slot,scan)?.map(Into::into))
    }
    fn parallel_access(&self, source:&optimizer::ScanBinding<'_>, index:bool, first:bool, branches:usize) -> error::Result<Option<plan_builder::ParallelScan>> {
        self.catalog.parallel_scan(self.ready(source)?, index, first, branches)
    }
    fn common_input(&self,source:&optimizer::ScanBinding<'_>,ordinal:usize)->error::Result<bool> {
        Ok(matches!(&self.tables.get(source)?.handle, InputHandle::Source(meta) if self.catalog.common_input(meta,ordinal)))
    }
    fn debug_worker(&self)->bool { self.catalog.debug_worker() }
    fn worker_source(&self, source:&optimizer::ScanBinding<'_>)->bool {
        self.ready(source).is_ok_and(|table| self.catalog.worker_source(table))
    }
    fn catalog_access(&self, source:&optimizer::ScanBinding<'_>, key:optimizer::physical_planner::join::catalog::CatalogKey, columns:&[u64])
        ->error::Result<Option<sql_types::Oid>>{
        use optimizer::physical_planner::join::catalog::CatalogKey;
        let metadata = self.tables.get(source)?;
        let slots=columns.iter().map(|id|metadata.slots.iter().position(|item|item==id)
            .ok_or_else(sql_error::invalid_row)).collect::<error::Result<Vec<_>>>()?;
        let encoding=match key {
            CatalogKey::NamePrefix=>row_store::IndexEncoding::NamePrefix,
            CatalogKey::PackedColumn=>row_store::IndexEncoding::PackedColumn,
        };
        Ok(self.catalog.catalog_index(self.ready(source)?,encoding,&slots)?.map(Into::into))
    }
    fn join_groups(&self,tables:[&optimizer::ScanBinding<'_>;2],keys:&[[u64;2]],filters:[&[query::Predicate];2],bounds:Option<query::PartitionJoinBounds>)
        ->error::Result<optimizer::physical_planner::partition::LeafGroups>{
        self.catalog.join_groups([self.ready(tables[0])?,self.ready(tables[1])?],keys,filters,bounds)
    }
    fn aligned_leaves(&self,tables:[&optimizer::ScanBinding<'_>;2],keys:optimizer::physical_planner::partition::Keys<'_>,bounds:std::ops::RangeInclusive<i64>)
        ->error::Result<Vec<optimizer::physical_planner::partition::Leaves>> {
        self.catalog.aligned_leaves([self.ready(tables[0])?,self.ready(tables[1])?],keys,bounds)
    }
    fn leaf_fraction(&self,table:&optimizer::ScanBinding<'_>,position:usize,column:u64,ranges:&[(i64,i64)])
        ->error::Result<Option<f32>>{
        self.catalog.leaf_fraction(self.ready(table)?,position,column,ranges)
    }
    fn covering_scans_enabled(&self)->bool{self.catalog.covering_scans_enabled()}
    fn leaf_covering(&self,table:&optimizer::ScanBinding<'_>,position:usize,keys:&[u64])
        ->error::Result<Option<optimizer::physical_planner::scan::OrderedIndex>>{
        self.catalog.leaf_covering(self.ready(table)?,position,keys)
    }
    fn leaf_bitmap(&self,table:&optimizer::ScanBinding<'_>,position:usize,key:u64,range:bool)
        ->error::Result<Option<catalog::Oid>>{
        self.catalog.leaf_bitmap(self.ready(table)?,position,key,range)
    }
    fn leaf_parameter(&self,table:&optimizer::ScanBinding<'_>,position:usize,key:&Expr)->error::Result<Option<catalog::Oid>>{
        self.catalog.leaf_parameter(self.ready(table)?,position,key)
    }
    fn leaf_statistics(&self,table:&optimizer::ScanBinding<'_>,position:usize,column:u64)->error::Result<(Option<f32>,Option<catalog::Oid>)>{
        self.catalog.leaf_statistics_at(self.ready(table)?,position,column)
    }
    fn leaf_frequencies(&self,table:&optimizer::ScanBinding<'_>,position:usize,column:u64)->error::Result<Vec<(i64,f32)>>{
        self.catalog.leaf_frequencies(self.ready(table)?,position,column)
    }
    fn join_leaves(&self, tables:[&optimizer::ScanBinding<'_>;2], keys:[u64;2], inner:&Expr, ordered:bool)
        ->error::Result<Vec<optimizer::physical_planner::join::fractional::Leaf>>{
        self.catalog.join_leaves([self.ready(tables[0])?,self.ready(tables[1])?],keys,inner,ordered)
    }
    fn null_partitions(&self, source:&optimizer::ScanBinding<'_>, column:&Expr) -> error::Result<Vec<usize>> {
        self.catalog.null_partitions(self.ready(source)?,column)
    }
    fn record_access(&self,source:&optimizer::ScanBinding<'_>,column:u64)
        ->error::Result<Option<(sql_types::Oid,Vec<sql_types::SqlType>)>>{
        let slot=self.tables.get(source)?.slots.iter().position(|id|*id==column).ok_or_else(sql_error::invalid_row)?;
        Ok(self.catalog.record_equality_index(self.ready(source)?,slot)?
            .map(|(index,fields)|(index.into(),fields)))
    }
    fn strict_lookup(&self,source:&optimizer::ScanBinding<'_>,column:u64)
        ->error::Result<Option<sql_types::Oid>>{
        Ok(self.catalog.strict_point_index(self.ready(source)?,column)?
            .filter(|path|path.positions==[0]).map(|path|path.storage.into()))
    }
    fn strict_point_access(&self,source:&optimizer::ScanBinding<'_>,column:u64)
        -> error::Result<Option<sql_types::Oid>> {
        Ok(self.catalog.strict_point_index(self.ready(source)?,column)?
            .filter(|path| !path.fetch_heap && path.positions == [0])
            .map(|path|path.storage.into()))
    }
    fn positive_access(&self, source:&optimizer::ScanBinding<'_>, column:u64)
        -> error::Result<Option<sql_types::Oid>> {
        let slots = &self.tables.get(source)?.slots;
        let position = slots.iter().position(|&id| id == column).ok_or_else(sql_error::invalid_row)?;
        Ok(self.catalog.positive_key_index(self.ready(source)?,position)?.map(Into::into))
    }
    fn parameter_access(&self, source: &optimizer::ScanBinding<'_>, key: &query::Expr)
        -> error::Result<Option<(sql_types::Oid, usize)>> {
        Ok(self.catalog.parameter_index(self.ready(source)?, key)?.map(|(index, position)| (index.into(), position)))
    }
    fn pair_indexes(&self,sources:[&optimizer::ScanBinding<'_>;3],columns:[u64;3])
        ->error::Result<Vec<optimizer::physical_planner::membership::PartitionIndex>>{
        let [keys,left,right]=sources;
        self.catalog.pair_indexes([self.ready(keys)?,self.ready(left)?,self.ready(right)?],columns)
    }
    fn bitmap_path(&self,source:&optimizer::ScanBinding<'_>,column:u64,range:bool)->error::Result<Option<sql_types::Oid>>{
        Ok(self.catalog.bitmap_key(self.ready(source)?,column,range)?.map(Into::into))
    }
    fn endpoint_indexes(&self,source:&optimizer::ScanBinding<'_>,column:u64)->error::Result<Vec<optimizer::physical_planner::scan::LeafIndex>>{
        self.catalog.extremum_leaves(self.ready(source)?,column)
    }
    fn fulltext_access(&self, source: &optimizer::ScanBinding<'_>) -> error::Result<Vec<FulltextIndex>> {
        self.catalog.fulltext_indexes(self.ready(source)?)
    }
    fn required_column(&self,source:&optimizer::ScanBinding<'_>,column:u64)->error::Result<bool>{
        let table=self.tables.get(source)?;
        let slot=table.slots.iter().position(|id|*id==column).ok_or_else(sql_error::invalid_row)?;
        self.catalog.required_input(self.ready(source)?,slot)
    }
    fn working_table(&self,source:&optimizer::ScanBinding<'_>)->error::Result<bool>{
        Ok(self.catalog.is_working_table(self.ready(source)?))
    }
    fn forced_parallel(&self) -> bool { self.parallel }
    fn index_scans_enabled(&self) -> bool { self.index_scan }
    fn seqscan_enabled(&self) -> bool { self.catalog.seqscan_enabled() }

    fn ordered_access(
        &self, source: &optimizer::ScanBinding<'_>, keys: &[u64], columns: &[u64], covering: bool,
    ) -> error::Result<Option<optimizer::physical_planner::scan::OrderedIndex>> {
        let table = self.ready(source)?;
        let index = if covering {
            self.catalog.covering_index(table, keys, columns)?
        } else {
            self.catalog.distinct_index(table, keys, columns)?
        };
        Ok(index.map(|path| optimizer::physical_planner::scan::OrderedIndex {
            index: path.storage.into(), positions: path.positions, fetch_heap: path.fetch_heap,
        }))
    }

    fn tuple_access(
        &self, source: &optimizer::ScanBinding<'_>, predicates: &[query::Predicate], order: &[u64], bounded: bool,
    ) -> error::Result<Option<(catalog::Oid, values::TupleSearch)>> {
        Ok(self.catalog.tuple_index(self.ready(source)?, predicates, order, bounded)?
            .map(|(id, key)| (id.into(), key)))
    }

    fn index_access<V>(
        &self, source: &optimizer::ScanBinding<'_>, allowed: impl Fn(&[u8]) -> bool, key: impl FnMut(u64, bool) -> Option<V>,
    ) -> error::Result<Option<(catalog::Oid, V)>> {
        if !self.index_scan { return Ok(None); }
        Ok(self.catalog.find_index(self.ready(source)?, allowed, key)?
            .map(|(id, key)| (id.into(), key)))
    }
}

impl<'a, C: ReadCatalog> Statistics for StorageCatalog<'a, '_, C> {
    type Error = error::Error;
    type ScopeCatalog = QueryCatalog<'a, 'a>;
    type Bindings=AuthorizedInputs<C::Metadata,C::Table>;

    fn take_bindings(&mut self,instances:Option<&[usize]>)->error::Result<Self::Bindings>{
        let Some(instances)=instances else{
            return Ok(std::mem::replace(&mut self.tables,AuthorizedInputs{groups:Default::default(),entries:Vec::new(),remaining:0}));
        };
        let mut entries=Vec::new();
        for &instance in instances{
            let table=self.tables.entries.get_mut(instance)
                .and_then(Option::take).ok_or_else(sql_error::invalid_row)?;
            self.tables.remaining-=1;
            if entries.len()<=instance {entries.resize_with(instance+1,||None);}
            entries[instance]=Some(table);
        }
        let groups=instances.iter().filter_map(|&instance| self.tables.groups.remove(&instance).map(|groups|(instance,groups))).collect();
        Ok(AuthorizedInputs{groups,entries,remaining:instances.len()})
    }

    fn aggregate(
        &self,
        function: query::ProcedureRef,
    ) -> error::Result<sql_types::postgres::routines::AggregateDefinition> {
        if function.operator.is_some() {
            return Err(sql_error::unsupported());
        }
        Ok(self.resolver.aggregate(function.oid)?)
    }
    fn memoize_enabled(&self) -> bool { self.catalog.memoize_enabled() }
    fn scope_catalog(&self) -> Self::ScopeCatalog { QueryCatalog(self.resolver) }
    fn collapse_limits(&self) -> (usize, usize) { (self.collapse.from, self.collapse.join) }

    fn hashable_group_column(&self, column: &sql_types::SqlType) -> bool {
        physical_plan::hashable_group_column(column)
    }
    fn hashable_record(&self, oid: sql_types::Oid) -> error::Result<bool> {
        Ok(self.resolver.composite_fields(oid)?.iter().all(|(_, ty)|
            physical_plan::hashable_group_column(ty) && ty.oid().array_element().is_none()))
    }
    fn incremental_sort_enabled(&self) -> bool { self.catalog.incremental_sort_enabled() }
    fn partition_aggregation_enabled(&self)->bool {self.catalog.partition_aggregation_enabled()}
    fn aggregate_leaves(&self,source:&optimizer::ScanBinding<'_>)->error::Result<Vec<(usize,f32)>>{
        self.catalog.aggregate_leaves(self.ready(source)?)
    }
    fn partition_combine(&self,function:query::ProcedureRef,arity:usize)->error::Result<bool>{
        if function.oid.0 >= sql_types::Oid::FIRST_USER.0 {return Ok(false);}
        let definition=self.aggregate(function)?;
        Ok(sql_function::FunctionManager::prepare_aggregate_inputs(definition,arity)
            .and_then(|info|info.split_moments(arity==2)).is_some())
    }
    fn partition_groups(&mut self,source:&optimizer::ScanBinding<'_>,keys:&[query::Expr])
        ->error::Result<Option<optimizer::physical_planner::aggregate::partition::Groups>>{
        let table=self.ready(source)?;
        let Some(groups)=self.catalog.grouping_partitions(table,keys)? else{return Ok(None)};
        let parallel=self.catalog.partition_parallelism(table,&groups)?;
        let rows=groups.iter().map(|group|group.iter().map(|(_,rows)|*rows).collect()).collect();
        self.tables.groups.insert(source.instance(),groups);
        Ok(Some(optimizer::physical_planner::aggregate::partition::Groups{rows,parallel}))
    }

    fn hash_aggregation_enabled(&self) -> bool {
        self.catalog.hash_aggregation_enabled()
    }
    fn sort_enabled(&self) -> bool { self.catalog.sort_enabled() }

    fn comparison_function(&self, oid: sql_types::Oid) -> error::Result<Option<std::sync::Arc<query::SqlFunction>>> {
        Ok(Some(self.resolver.comparison_function(oid)?))
    }

    fn function_source(&self, function: &query::SqlFunction)
        -> Option<optimizer::logical_optimizer::FunctionSource>
    {
        inline::bind(self.resolver, self.function_settings?, function)
    }

    fn custom_integer(&self,index:usize)->Option<i64>{
        let ScanParameters::Custom(parameters)=self.scans else{return None};
        parameters.get(index)?.as_i64().ok().flatten()
    }
    fn sample_parameters(&self) -> bool {
        self.sampler.is_some() && !self.parallel && !self.locks_rows
    }

    fn equality_sample(
        &self, source: &RelationRef<'_>, key: &prepared::Equality,
        columns: &std::collections::BTreeSet<u64>,
    ) -> error::Result<Option<prepared::Estimate>> {
        let (Some(sample), Some(table)) = (self.sampler, self.tables.single()) else { return Ok(None) };
        if table.columns.id != source.id || table.columns.version != source.version
            || self.index_scan && table.row_key.contains(&key.column)
        {
            return Ok(None);
        }
        let InputHandle::Source(metadata) = &table.handle else { return Ok(None) };
        sample(metadata, key, columns)
    }

    fn base_scan(&self, source: &RelationRef<'_>) -> Option<optimizer::physical_planner::scan::BaseScan> {
        let input = self.tables.single()?;
        if self.parallel || self.locks_rows || !input.base_only
            || input.columns.id != source.id || input.columns.version != source.version
            || !input.ordinary_columns || input.primary_key.is_none() && !input.row_key.is_empty()
        {
            return None;
        }
        Some(optimizer::physical_planner::scan::BaseScan {
            key: input.primary_key,
            allow_lookup: self.index_scan,
        })
    }

    fn join_search(&self) -> Option<join::Search> { self.search }

    fn security_barrier(&self, view: catalog::Oid) -> error::Result<bool> {
        Ok(self.resolver.security_barrier(view)?)
    }

    fn has_probe_index(&self, table: catalog::Oid, column: &query::Var) -> error::Result<bool> {
        let id = column.catalog_id().ok_or_else(sql_error::invalid_row)?;
        Ok(self.resolver.has_probe_index(table, id.0)?)
    }

    fn scalar_selectivity(
        &self, table: &RelationRef<'_>, via: Option<catalog::Oid>, operator: catalog::Oid,
        expression: &Expr, limit: i64,
    ) -> error::Result<Option<f64>> {
        Ok(self.resolver.scalar_selectivity(table, via, operator, expression, limit)?)
    }

    fn constant_integer(&self, expression: &Expr) -> Option<i64> {
        constant_integer(expression)
    }

    fn foreign_join(&self, child: &RelationRef<'_>, parent: &RelationRef<'_>, pairs: &[(u64,u64)])
        -> error::Result<bool> {
        Ok(self.resolver.foreign_join(child.id, parent.id, pairs)?)
    }

    fn estimated_join_keys(&self, source:&RelationRef<'_>,column:u64) -> error::Result<Option<f32>> {
        Ok(self.resolver.estimated_join_keys(source.id,column)?)
    }

    fn estimated_groups(&self, source: &RelationRef<'_>, column: u64) -> error::Result<Option<f32>> {
        Ok(self.resolver.estimated_groups(source.id, column)?)
    }

    fn product_rows(&self, source: &RelationRef<'_>) -> error::Result<Option<f32>> {
        if let Some(rows) = self.estimated_rows(source)? { return Ok(Some(rows)); }
        // A product needs a relative size even when a heap has variable
        // length columns. Estimate 32 bytes per unmeasured varlena.
        let Some(table) = self.tables.iter().find(|t| t.columns.id == source.id) else {
            return Ok(None);
        };
        let mut bytes = 28;
        for column in &table.columns.columns {
            if column.visibility == catalog_types::ColumnVisibility::Hidden { continue; }
            let width = column.column_type.sql_type.oid().len_bytes();
            bytes += if width > 0 { i32::from(width) } else { 32 };
        }
        Ok(Some((10 * ((8192 - 24) / bytes).max(1)) as f32))
    }

    fn analyzed_rows(&self, source: &RelationRef<'_>) -> error::Result<Option<f32>> {
        Ok(self.resolver.estimated_rows(source.id)?)
    }

    fn count_star_equivalent(&self) -> error::Result<bool> {
        use sql_types::postgres::builtins::procedure as proc;
        let input = self.resolver.aggregate(proc::COUNT_ANY)?;
        let star = self.resolver.aggregate(proc::COUNT_STAR)?;
        Ok(
            self.resolver.routine_support(proc::COUNT_ANY)? == proc::INT8INC_SUPPORT
                && input.transition == proc::INT8INC_ANY
                && star.transition == proc::INT8INC
                && input.initial_value == star.initial_value
                && input.final_function == star.final_function,
        )
    }
    fn routine_support(&self, oid: sql_types::Oid) -> error::Result<sql_types::Oid> {
        Ok(self.resolver.routine_support(oid)?)
    }

    fn presorted_aggregate_enabled(&self) -> bool {
        self.catalog.presorted_aggregate_enabled()
    }

    fn join_methods(&self) -> plan_builder::JoinMethods {
        self.joins
    }
    fn strict_join_columns(&self, source: &RelationRef<'_>, columns: &[u64]) -> error::Result<bool> {
        Ok(self.resolver.strict_join_key(source.id, source.only, columns)?)
    }
    fn strict_join_key(&self, source: &RelationRef<'_>, column: u64) -> error::Result<bool> {
        self.strict_join_columns(source, &[column])
    }
    fn grouping_key(&self, source: &RelationRef<'_>, columns: &[u64]) -> error::Result<Option<Vec<u64>>> {
        Ok(self.resolver.grouping_key(source.id, source.only, columns)?)
    }
    fn estimated_payload(&self, source: &RelationRef<'_>) -> error::Result<i64> {
        Ok(self.resolver.estimated_payload(source.id)?)
    }
    fn scan_width(&self, source: &RelationRef<'_>) -> Option<usize> {
        self.tables.iter().find(|t| t.columns.id == source.id && t.columns.version == source.version)
            .map(|table| table.slots.len())
    }
    fn nonnull_fraction(&self, source: &RelationRef<'_>, column: u64) -> error::Result<Option<f32>> {
        Ok(self.resolver.nonnull_fraction(source.id, column)?)
    }

    fn estimated_rows(&self, source: &RelationRef<'_>) -> error::Result<Option<f32>> {
        if let Some(rows) = self.analyzed_rows(source)? {
            return Ok(Some(rows));
        }
        // Without ANALYZE, estimate heap density over ten initial pages.
        // Leave variable-length layouts to the default join order.
        let Some(table) = self.tables.iter().find(|t| t.columns.id == source.id) else {
            return Ok(None);
        };
        let mut bytes = 24 + 4; // aligned heap tuple header and item pointer
        for column in &table.columns.columns {
            if column.visibility == catalog_types::ColumnVisibility::Hidden { continue; }
            let width = column.column_type.sql_type.oid().len_bytes();
            if width <= 0 { return Ok(None); }
            bytes += i32::from(width);
        }
        Ok(Some((10 * ((8192 - 24) / bytes).max(1)) as f32))
    }
    fn work_mem_bytes(&self) -> Option<usize> { self.catalog.work_mem_bytes() }

    fn join_buffer_bytes(&self) -> usize {
        physical_plan::InnerReuse::buffer_limit(sql_function::DEFAULT_MEMORY_BUDGET_BYTES)
    }
}

impl<C: ReadCatalog> PlanCatalog for StorageCatalog<'_, '_, C> {
    fn function_type(&self, oid: sql_types::Oid) -> error::Result<SqlType> { Ok(self.resolver.function_type(oid)?) }
    type Table = C::Table;
    fn install_bindings(&mut self,bindings:Self::Bindings)->error::Result<()>{
        self.finish_bindings()?;
        self.tables=bindings;
        Ok(())
    }
    fn finish_bindings(&self)->error::Result<()>{
        if self.tables.remaining!=0{return Err(sql_error::invalid_row())}
        Ok(())
    }
    type Index = C::Index;
    fn observe_work_table(&mut self, key: &std::sync::Arc<physical_expr::PhysicalExpr>,
        work: &optimizer::WorkTable<'_>, columns: &[query::TargetEntry<'_>]) {
        if let Some(observer) = &mut self.origins_observer { observer.work_table(key, work, columns); }
    }

    fn observe_function(&mut self, function: &std::sync::Arc<physical_expr::PhysicalExpr>,
        argument: &query::Expr, alias: &[u8], columns: &[Vec<u8>]) {
        if let Some(observer) = &mut self.origins_observer { observer.function(function, argument, alias, columns); }
    }

    fn rebind_function(&mut self, old: &std::sync::Arc<physical_expr::PhysicalExpr>,
        new: &std::sync::Arc<physical_expr::PhysicalExpr>) {
        if let Some(observer) = &mut self.origins_observer { observer.rebind_function(old, new); }
    }

    fn observe_rejection(&mut self, gate: &std::sync::Arc<physical_expr::PhysicalExpr>,
        input: &physical_plan::Operator<Self::Table, Self::Index>) {
        if let Some(observer) = &mut self.origins_observer {
            observer.bind_rejection(gate);
            observer.empty_join(gate, input, None);
        }
    }

    fn observe_empty_join(&mut self, gate: &std::sync::Arc<physical_expr::PhysicalExpr>,
        input: &physical_plan::Operator<Self::Table, Self::Index>,
        lateral: Option<&physical_plan::Projection>) {
        if let Some(observer) = &mut self.origins_observer { observer.empty_join(gate, input, lateral); }
    }

    fn retain_probe_layouts(&self) -> bool {
        self.origins_observer.is_some()
    }

    fn target_observer(&self) -> Option<plan_builder::TargetObserver> {
        self.origins_observer.as_ref().map(|observer| observer.target_observer())
    }

    fn observe_root(&mut self, replaced_aggregate: bool) {
        if let Some(observer) = &mut self.origins_observer { observer.root(replaced_aggregate); }
    }

    fn observe_inline(&mut self, origin: &ColumnOrigin, input: &physical_plan::Inner<Self::Table, Self::Index>,
        columns: &[query::TargetEntry<'_>], aliases: &[std::borrow::Cow<'_, [u8]>]) {
        if let Some(observer) = &mut self.origins_observer { observer.inline(origin, input, columns, aliases); }
    }


    fn user_aggregate(
        &self, oid: sql_types::Oid, inputs: &[sql_types::SqlType], moving: bool,
    ) -> error::Result<std::sync::Arc<physical_plan::Transition>> {
        use binding::state::{Binder, Parameters};
        use sql_types::Oid;
        let def = self.resolver.user_aggregate(oid, moving, inputs)?;
        let state = match def.state {
            Oid::ANYELEMENT | Oid::ANYARRAY => inputs.first().ok_or_else(sql_error::unsupported)?.clone(),
            oid => self.resolver.aggregate_type(oid)?,
        };
        let binder = Binder::new(self.resolver, Parameters::Simple);
        let program = |oid, types: &[sql_types::SqlType]| -> error::Result<_> {
            use sql_types::postgres::builtins::procedure;
            if procedure::signature(oid).is_some_and(|s| s.support_only) {
                // Support-only functions have pg_proc rows but no scalar SQL routine.
                let sig = self.resolver.aggregate_support_signature(oid)?;
                self.resolver.require_execute(oid)?;
                let [state, input] = types else { return Err(sql_error::unsupported()) };
                if sig.args() != [Oid::ANYARRAY, Oid::ANYARRAY] || sig.result != Oid::ANYARRAY
                    || !sig.null_behavior.is_strict() || state.oid() != input.oid()
                {
                    return Err(sql_error::unsupported());
                }
                let greatest = procedure::extremum(oid).ok_or_else(sql_error::unsupported)?;
                if !sql_types::postgres::Array::supports_order(state.oid()) && state.oid() != Oid::RECORD_ARRAY {
                    return Err(sql_error::unsupported());
                }
                // Strict transition processing already excluded NULLs. PostgreSQL
                // chooses the second argument on ties, MinMax retains its first.
                use physical_expr::{InputSlot, PhysicalExpr, PhysicalExprKind};
                let inputs = vec![
                    PhysicalExpr::input(InputSlot(1), input.clone()),
                    PhysicalExpr::input(InputSlot(0), state.clone()),
                ];
                return Ok(PhysicalExpr::try_new(
                    PhysicalExprKind::MinMax { inputs, greatest, collation: None }, state.clone(),
                )?);
            }
            let callback = self.resolver.aggregate_callback(oid)?;
            let expr = binding::aggregate_callback(&binder, callback, types)?;
            let ids = (1..=types.len() as u64).collect::<Vec<_>>();
            Ok(plan_builder::build_session_expression(&expr, &ids)?)
        };
        let mut args = vec![state.clone()];
        args.extend_from_slice(inputs);
        use physical_plan::{Transition, TransitionPhase};
        let mut transition = Transition {
            phase: TransitionPhase::Serial,
            step_oid: def.step,
            state_oid: state.oid(),
            arity: inputs.len(),
            step: program(def.step, &args)?,
            strict: self.resolver.routine_strict(def.step)?,
            inverse: (def.inverse != Oid::INVALID).then(|| program(def.inverse, &args)).transpose()?,
            finish: (def.finish != Oid::INVALID).then(|| program(def.finish, &args[..1])).transpose()?,
            initial: match def.initial {
                Some(s) if state.oid() == Oid::RECORD_ARRAY => physical_expr::record::anonymous_array_input(&s)?,
                Some(s) if state.record_element().is_some() || state.is_composite() => {
                    let expr = binding::aggregate_seed(&binder, s, state)?;
                    plan_builder::build_row_expression(&expr, &[])?.evaluate(&[])?
                }
                Some(s) => crate::postgres_input(s, state.oid(), -1)?,
                None => values::ScalarValue::NULL,
            },
        };
        // Worker calls must be independent of session state. A by-value
        // integer state can cross Gather directly, without a serializer.
        // Combination and finalization both run on the leader.
        if !moving && def.combine != Oid::INVALID && args[0].is_signed_integer()
            && self.resolver.routine_parallel_safe(oid)? && def.step.0 < Oid::FIRST_USER.0
        {
            let combine = Transition {
                phase: TransitionPhase::Combine,
                step_oid: def.combine,
                state_oid: transition.state_oid,
                arity: 1,
                step: program(def.combine, &[args[0].clone(), args[0].clone()])?,
                strict: self.resolver.routine_strict(def.combine)?,
                inverse: None,
                finish: transition.finish.clone(),
                initial: transition.initial.clone(),
            };
            transition.phase = TransitionPhase::Splittable(std::sync::Arc::new(combine));
        }
        Ok(std::sync::Arc::new(transition))
    }





    fn scan_slot(&self, source: &RelationRef<'_>, column: u64) -> Option<usize> {
        self.tables.iter().find(|t| t.columns.id == source.id && t.columns.version == source.version)?
            .slots.iter().position(|&id| id == column)
    }

    fn scan_layout(&self, source: &RelationRef<'_>) -> Option<Vec<sql_types::ColumnDesc>> {
        let t = self.tables.iter().find(|t| t.columns.id == source.id && t.columns.version == source.version)?;
        t.slots.iter().map(|id| Some(t.columns.columns.iter().find(|c| c.id == *id)?.column_type.clone())).collect()
    }

    fn covering_index(&self, table: &Self::Table, keys: &[u64], required: &[u64])
        -> error::Result<Option<plan_builder::OrderedIndex<Self::Index>>> {
        self.catalog.covering_index(table, keys, required)
    }
    fn strict_point_index(&self, table: &Self::Table, key: u64)
        -> error::Result<Option<plan_builder::OrderedIndex<Self::Index>>> {
        self.catalog.strict_point_index(table, key)
    }
    fn required_input(&self, table: &Self::Table, slot: usize) -> error::Result<bool> {
        self.catalog.required_input(table, slot)
    }
    fn partial_join_index(&self, table: &Self::Table, key: u64, filters: &[query::Predicate])
        -> error::Result<Option<(Self::Index, physical_plan::IndexSearch)>> {
        self.catalog.partial_join_index(table, key, filters)
    }

    fn positive_key_index(&self, table: &Self::Table, slot: usize)
        -> error::Result<Option<Self::Index>> {
        self.catalog.positive_key_index(table, slot)
    }

    fn probe_partitions(&self, table: &Self::Table, probe: &Self::Table)
        -> error::Result<Vec<(Self::Table, Self::Table, f32)>> {
        let probes = self.catalog.probe_partitions(table, probe)?;
        if let Some(observer) = &self.origins_observer {
            for (leaf, _, _) in &probes {
                observer.partition(table, leaf);
            }
        }
        Ok(probes)
    }
    fn stored_column(&self, table: &Self::Table, slot: usize) -> error::Result<Option<u64>> {
        self.catalog.stored_column(table, slot)
    }
    fn complete_parent(&self, leaves: &[&Self::Table]) -> error::Result<Option<Self::Table>> {
        let table = self.catalog.complete_parent(leaves)?;
        if let (Some(observer), Some(parent)) = (&self.origins_observer, &table) {
            observer.complete_parent(leaves, parent);
        }
        Ok(table)
    }
    fn leaf_covering_index(&self, table: &Self::Table, keys: &[u64])
        -> error::Result<Option<plan_builder::OrderedIndex<Self::Index>>> {
        self.catalog.leaf_covering_index(table, keys)
    }
    fn leaf_key(&self, table: &Self::Table, column: u64)
        -> error::Result<(Option<f32>, Option<Self::Index>)> {
        self.catalog.leaf_key(table, column)
    }
    fn expression_partitions(&self, tables: [&Self::Table; 2], expressions: &[[&query::Expr; 2]])
        -> error::Result<Vec<[(Self::Table, f32); 2]>> {
        let pairs = self.catalog.expression_partitions(tables, expressions)?;
        if let Some(observer) = &self.origins_observer {
            observer.partition_pairs(tables, &pairs);
        }
        Ok(pairs)
    }
    fn join_subtrees(&self, tables: [&Self::Table; 2], keys: &[[u64; 2]],
        filters: [&[query::Predicate]; 2], bounds: Option<query::PartitionJoinBounds>) -> error::Result<Vec<[Vec<(Self::Table, f32)>; 2]>> {
        let groups = self.catalog.join_subtrees(tables, keys, filters, bounds)?;
        if let Some(observer) = &self.origins_observer {
            for pair in &groups {
                for (parent, members) in tables.into_iter().zip(pair) {
                    for (leaf, _) in members {
                        observer.partition(parent, leaf);
                    }
                }
            }
        }
        Ok(groups)
    }
    fn aligned_partitions(&self, tables: [&Self::Table; 2], columns: [u64; 2],
        keys: std::ops::RangeInclusive<i64>)
        -> error::Result<Vec<[(Self::Table, f32); 2]>> {
        let pairs = self.catalog.aligned_partitions(tables, columns, keys)?;
        if let Some(observer) = &self.origins_observer {
            observer.partition_pairs(tables, &pairs);
        }
        Ok(pairs)
    }
    fn bind_groups(&mut self,table:&Self::Table,instance:usize)->error::Result<Vec<Vec<(Self::Table,f32)>>>{
        let groups=self.tables.groups.remove(&instance).ok_or_else(sql_error::invalid_row)?;
        if let Some(observer)=&self.origins_observer{
            for (leaf,_) in groups.iter().flatten(){
                observer.partition(table,leaf);
            }
        }
        Ok(groups)
    }

    fn observe_leaf(&self, parent:&Self::Table, leaf:&Self::Table) {
        if let Some(observer)=self.origins_observer.as_deref(){observer.partition(parent,leaf);}
    }
    fn observe_write_partitions(&mut self, parent:&Self::Table, leaves:&[Self::Table]) -> error::Result<()> {
        if let Some(observer)=self.origins_observer.as_deref_mut() {
            observer.write_partitions(parent,leaves)?;
        }
        Ok(())
    }
    fn bind_probe(&self, table:&Self::Table)->error::Result<Self::Table>{
        self.catalog.bind_probe(table)
    }
    fn bind_leaf(&self,table:&Self::Table,position:usize)->error::Result<Self::Table>{
        let leaf=self.catalog.bind_leaf(table,position)?;
        if let Some(observer)=&self.origins_observer {observer.partition(table,&leaf);}
        Ok(leaf)
    }

    fn ordered_leaves(&self, table: &Self::Table, key: &query::Expr)
        -> error::Result<Vec<(Self::Table, Option<Self::Index>)>> {
        let paths = self.catalog.ordered_leaves(table, key)?;
        if let Some(observer) = &self.origins_observer {
            for (leaf, _) in &paths {
                observer.partition(table, leaf);
            }
        }
        Ok(paths)
    }

    fn parameter_index(&self, table: &Self::Table, key: &query::Expr)
        -> error::Result<Option<(Self::Index, usize)>> {
        self.catalog.parameter_index(table, key)
    }

    fn distinct_index(&self, table: &Self::Table, keys: &[u64], required: &[u64])
        -> error::Result<Option<plan_builder::OrderedIndex<Self::Index>>> {
        self.catalog.distinct_index(table, keys, required)
    }

    fn eager_aggregate_enabled(&self) -> bool { self.catalog.eager_aggregate_enabled() }

    fn full_bitmap_index(&self, table: &Self::Table) -> error::Result<Option<Self::Index>> {
        self.catalog.full_bitmap_index(table)
    }

    fn bitmap_key(&self, table: &Self::Table, key: u64, range: bool) -> error::Result<Option<Self::Index>> {
        self.catalog.bitmap_key(table, key, range)
    }
    fn has_binding(&self,source:&optimizer::ScanBinding<'_>)->bool{
        self.tables.get(source).is_ok_and(|table|table.columns.id==source.id && table.columns.version==source.version)
    }
    fn discard(&mut self, source: &optimizer::ScanBinding<'_>) -> error::Result<()> {
        self.tables.take(source)?;
        Ok(())
    }

    fn take_table(&mut self, source: &optimizer::ScanBinding<'_>, filters: &[query::Predicate]) -> error::Result<ScanTable<C::Table>> {
        let table = self.tables.take(source)?;
        let handle = match table.handle {
            InputHandle::Source(metadata) => self.catalog.prepare_scan(metadata, source.instance(), source.only, filters, table.virtuals, self.scans)?,
            InputHandle::Ready(handle) => handle,
        };
        let partition_key = if self.locks_rows { self.catalog.partition_lock_columns(&handle)? } else { None };
        let row_key = partition_key.unwrap_or(table.row_key).into_iter().map(|id| {
            let column = table.columns.columns.iter().find(|c| c.id == id).ok_or_else(sql_error::invalid_row)?;
            Ok((id, column.column_type.sql_type.clone()))
        }).collect::<error::Result<_>>()?;
        let scan = ScanTable {
            handle, slots: table.slots, ordinary: table.ordinary_columns,
            columns: table.columns.columns,
            origin: ColumnOrigin {
                schema: table.columns.schema, table: table.name, primary_key: table.primary_key, row_key,
                alias: source.alias.as_deref().unwrap_or(&source.name).to_vec(),
            },
        };
        if let Some(observer) = &mut self.origins_observer { observer.scan(&scan, source.column_labels.as_deref()); }
        Ok(scan)
    }

    fn bind_index(&self, table: &C::Table, oid: catalog::Oid) -> error::Result<C::Index> {
        self.catalog.bind_index(table, oid)
    }

    fn require_base(&mut self, table: &C::Table) -> error::Result<()> {
        self.catalog.require_base_storage(table)
    }


    fn tuple_index(
        &mut self, table: &C::Table, filter: &[query::Predicate], order: &[u64], bounded: bool,
    ) -> error::Result<Option<(C::Index, physical_plan::TupleSearch)>> {
        self.catalog.tuple_index(table, filter, order, bounded)
    }

    fn index<V>(&mut self, table: &C::Table, allowed: impl Fn(&[u8]) -> bool,
        key: impl FnMut(u64, bool) -> Option<V>) -> error::Result<Option<(C::Index, V)>> {
        if !self.index_scan { return Ok(None); }
        self.catalog.find_index(table, allowed, key)
    }
}

fn make_plan<T, I>(built: plan_builder::BuiltQuery<T, I>) -> CompiledQuery<T, I> {
    let plan_builder::BuiltQuery { plan, startup, parameter_types, columns, origins } = built;
    let columns = columns.into_iter().map(|column| {
        let empty = ColumnOrigin::default();
        let ColumnOrigin { schema, alias, table, row_key, .. } =
            origins.get(column.source).unwrap_or(&empty);
        SelectColumn {
            procedure_labels: None,
            descriptor: column.descriptor,
            display_length: column.display_length,
            computed: column.computed,
            primary_key: !matches!(row_key.first(), Some((catalog::TABLE_OID_COLUMN, _)))
                && column.id.is_some_and(|CatalogColumnId(id)| row_key.iter().any(|(key, _)| id == *key)),
            schema: schema.clone(),
            table: alias.clone(),
            original_table: table.clone(),
            name: column.name,
            original_name: column.original_name,
        }
    }).collect();
    CompiledQuery { startup, action_filter:false, records: Vec::new(), scalar_safety: None, requires_transaction: false, locks_rows: false, expanded: false, retained_ctes: None, plan, parameter_types, columns, timeout_hint_us: None }
}

// Only a single, uncorrelated routine projection can use the debug worker.
// Unclassified expressions stay on the ordinary execution path.
pub(crate) fn scalar_function_safety(query: &query::Query<'_>) -> Option<query::ParallelSafety> {
    use query::{Function, ParallelSafety};

    fn inspect(expr: &Expr, safety: &mut Option<ParallelSafety>) -> Option<()> {
        let operands = match expr {
            Expr::Null | Expr::Boolean(_) | Expr::Literal(_) | Expr::Parameter(_)
                | Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. } => return Some(()),
            Expr::Call { function: Function::Sql { .. }, sql: Some(def), operands, .. }
                if def.uses_block() && !def.returns_set && !def.result.is_composite()
                    && !def.result.is_domain() && def.result.oid() != sql_types::Oid::RECORD => {
                *safety = Some(safety.map_or(def.parallel, |other| other.max(def.parallel)));
                operands
            }
            Expr::Call { function: Function::Cast | Function::AssignmentCast, operands, .. } => operands,
            _ => return None,
        };
        operands.iter().try_for_each(|operand| inspect(operand, safety))
    }

    if !query.relations.is_empty() || query.lock.is_some()
        || !query.filter.is_empty() || !query.order.is_empty() || query.limit.is_some()
        || !query.subqueries.is_empty() || !query.common_tables.is_empty() || query.set.is_some()
        || query.options.distinct || query.grouping.is_some() || !query.having.is_empty()
    {
        return None;
    }
    let mut safety = None;
    for target in &query.projection {
        inspect(&target.expression, &mut safety)?;
    }
    safety
}

pub(crate) struct RecordReference {
    pub ty: SqlType,
    pub constant: bool,
    pub argument_of: Option<sql_types::Oid>,
    pub field: Option<usize>,
}

fn record_references(query: &query::Query<'_>) -> Vec<RecordReference> {
    use query::{Expr, Function};
    fn inspect(expr: &Expr, argument: Option<sql_types::Oid>, records: &mut Vec<RecordReference>) {
        let mut callee = argument;
        if let Expr::Call { sql: Some(def), .. } = expr {
            if def.language.is_procedural() {
                callee = Some(def.oid);
            }
        }
        if matches!(expr, Expr::Literal(_) | Expr::Call { .. }) {
            if let Some(ty) = expr.try_return_type().map(SqlType::base_type) {
                if ty.is_composite() || ty.record_element().is_some() {
                    records.push(RecordReference {
                        ty: ty.clone(),
                        constant: !expr.references_input() && !expr.uses_parameter() && !expr.is_volatile(),
                        argument_of: argument,
                        field: None,
                    });
                }
            }
        }
        expr.for_each_child(|child| inspect(child, callee, records));
    }
    let mut records = Vec::new();
    query.visit_expressions(&mut |expr| inspect(expr, None, &mut records));
    for column in &query.projection {
        if let Expr::Call { function: Function::Field(slot), operands, .. } = &column.expression {
            if let Some(ty) = operands.first().and_then(Expr::sql_type) {
                if ty.base_type().is_composite() {
                    records.push(RecordReference {
                        ty: ty.base_type().clone(), constant: false, argument_of: None, field: Some(*slot),
                    });
                }
            }
        }
    }
    records
}
