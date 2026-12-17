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

use catalog_types::Table;
use executor::{ExecContext, StatementReader};
pub use executor::QueryBatches;
use query::{ColumnRef, Expr, RelationRef, CatalogColumnId};
use catalog_types::FulltextIndex;
use codegen::{self, ColumnOrigin, ColumnOrigins, PlanCatalog, ScanTable};
use executor::plan::{PrimaryKeySelection, PhysicalNode, PhysicalPlan, PrimaryScan, Projection, ScanAccess};
use sql_types::{ColumnDesc, SqlType};
use values::ScalarValue;
use std::collections::BTreeMap;
use std::fmt::Write;

use crate::{catalog::Snapshot, QuerySource, TableReference};

pub(crate) fn constant_value(expr: &query::Expr) -> Option<ScalarValue> {
    if expr.depends_on_row() || expr.uses_parameter()
        || expr.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable) {
        return None;
    }
    codegen::row_expression(expr, &[]).ok()?.evaluate(&[]).ok()
}

pub(crate) enum ReadSource<T, V = Table> {
    Base(ReadTable<T>),
    View(V),
}

/// A relation can occur both directly and through a view in one statement.
/// Its effective role, and therefore its allowed columns, can differ.
#[derive(Default)]
pub(crate) struct ColumnChecks(
    BTreeMap<(Option<catalog_types::Oid>, catalog_types::Oid), ::catalog::ColumnAccess>,
);

impl ColumnChecks {
    pub fn add(&mut self, relation: &::catalog::ResolvedRelation<'_, '_>, actor: catalog_types::Oid,
        via: Option<catalog_types::Oid>) -> error::Result<()> {
        if let Some(access) = relation.column_access(actor, via, sql_types::postgres::acl::Privileges::SELECT, false)? {
            self.0.insert((via, relation.oid()), access);
        }
        Ok(())
    }

    fn enforce(self, query: &query::Query<'_>) -> error::Result<()> {
        if self.0.is_empty() { return Ok(()); }
        let mut denied = None;
        let stopped = query.visit_selected_columns(|via, oid, id| {
            if let Some(access) = self.0.get(&(via, oid)) {
                denied = access.require_select(id).err();
            }
            denied.is_some()
        });
        if let Some(error) = denied { return Err(error.into()); }
        if stopped { return Err(sql_error::invalid_row()); }
        Ok(())
    }
}

/// Schema lookup and explicit authorization against one statement catalog.
pub(crate) trait ReadCatalog {
    type Metadata;
    type Table;
    type Index;

    fn lookup_table(&mut self, source: TableReference<'_>) -> error::Result<ReadTable<Self::Metadata>>;
    fn lookup_source(&mut self, source: TableReference<'_>, _checks: &mut ColumnChecks) -> error::Result<Option<ReadSource<Self::Metadata>>> {
        self.lookup_table(source).map(ReadSource::Base).map(Some)
    }
    fn stored_source(
        &mut self,
        _: &RelationRef<'_>,
        _via: Option<catalog_types::Oid>,
        _checks: &mut ColumnChecks,
    ) -> error::Result<ReadSource<Self::Metadata, Box<query::Query<'static>>>> {
        Err(sql_error::unsupported())
    }
    fn authorize_select(&mut self, metadata: Self::Metadata) -> error::Result<Self::Table>;
    fn scan_scope(&mut self, _table: &Self::Table, _only: bool) -> error::Result<()> { Ok(()) }
    fn restrict_scan(&mut self, _table: &Self::Table, _filters: &[query::Predicate]) -> error::Result<()> {
        Ok(())
    }
    fn require_base_storage(&mut self, table: &Self::Table) -> error::Result<()>;
    fn fulltext_indexes(&mut self, table: &Self::Table) -> error::Result<Vec<FulltextIndex>>;
    fn tuple_index(
        &mut self, _table: &Self::Table, _filter: &[query::Predicate],
    ) -> error::Result<Option<(Self::Index, executor::plan::TupleSearch)>> { Ok(None) }
    fn find_index<V>(
        &mut self, table: &Self::Table, primary: u64,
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
    pub ordinary_columns: bool,
    pub fulltext_columns: bool,
}

impl<M> ReadTable<M> {
    fn authorize<C: ReadCatalog<Metadata = M>>(self, catalog: &mut C) -> error::Result<ReadTable<C::Table>> {
        let Self { handle, name, columns, virtuals, slots, primary_key, ordinary_columns, fulltext_columns } =
            self;
        Ok(ReadTable {
            handle: catalog.authorize_select(handle)?, name, columns, virtuals, slots, primary_key,
            ordinary_columns, fulltext_columns,
        })
    }
}

#[derive(Clone)]
pub struct SelectColumn {
    pub(crate) procedure_labels: Option<std::sync::Arc<crate::catalog::ProcedureLabels>>,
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
    pub(crate) requires_transaction: bool,
    expanded: bool,
    plan: PhysicalPlan<T, I>,
    parameter_types: BTreeMap<usize, SqlType>,
    columns: Vec<SelectColumn>,
    timeout_hint_us: Option<u64>,
}

pub(crate) struct SelectExplanation<'a, T> {
    pub table: &'a T,
    pub access: &'static [u8],
    pub key: Option<&'a [u8]>,
}

impl<T, I> CompiledQuery<T, I> {
    pub(crate) fn root(&self) -> &PhysicalNode<T, I> {
        &self.plan.root
    }

    pub fn timeout_hint_us(&self) -> Option<u64> {
        self.timeout_hint_us
    }

    pub fn columns(&self) -> &[SelectColumn] {
        &self.columns
    }

    pub(crate) fn parameter_type(&self, slot: usize) -> Option<&SqlType> {
        self.parameter_types.get(&slot)
    }

    pub fn parameter_types(&self, count: usize) -> Vec<Option<SqlType>> {
        (0..count).map(|slot| self.parameter_type(slot).cloned()).collect()
    }

    pub fn explain<'a>(
        &'a self, index_name: impl FnOnce(&'a I) -> &'a [u8],
    ) -> Option<SelectExplanation<'a, T>> {
        let (table, access) = self.scan()?;
        let (access, key) = scan_explanation(access, index_name);
        Some(SelectExplanation { table, access, key })
    }

    pub(crate) fn streaming_scan(&self) -> Option<&T> {
        self.plan.streaming_scan()
    }

    /// Specialize a fresh plan only. A NULL key must retain the executor's
    /// empty-scan semantics, and the residual filter still sees the parameter.
    pub(crate) fn specialize_primary_key(&mut self, values: &[ScalarValue]) {
        use executor::plan::PrimaryKeyOperand;
        let mut node = &mut self.plan.root;
        while let PhysicalNode::Projection { input, .. } | PhysicalNode::Filter { input, .. } = node {
            node = input;
        }
        let PhysicalNode::Scan { access: ScanAccess::Table(PrimaryScan::Serial(selection)), .. } = node else { return };
        let specialize = |operand: &mut PrimaryKeyOperand| {
            if let PrimaryKeyOperand::Parameter(index) = *operand {
                if let Some(value) = values.get(index).and_then(|v| v.as_i64().ok().flatten()) {
                    *operand = PrimaryKeyOperand::Signed(value);
                }
            }
        };
        match selection {
            PrimaryKeySelection::Point(key) => specialize(key),
            PrimaryKeySelection::Range { lower, upper } => {
                specialize(lower);
                specialize(upper);
            }
            PrimaryKeySelection::Full => {}
        }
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
        let mut node = &self.plan.root;
        while matches!(node, PhysicalNode::Projection { .. } | PhysicalNode::Filter { .. }) {
            node = node.unary_input()?;
        }
        match node {
            PhysicalNode::Scan { table, access: ScanAccess::Table(
                PrimaryScan::Serial(PrimaryKeySelection::Full)) } => Some(table),
            _ => None,
        }
    }

    pub(crate) fn tuple_scan(&self) -> Option<(&T, &I, &executor::plan::TupleSearch, bool)> {
        let mut node = &self.plan.root;
        let limit = matches!(node, PhysicalNode::Limit { .. });
        if limit { node = node.unary_input()?; }
        while matches!(node, PhysicalNode::Projection { .. } | PhysicalNode::Filter { .. }) {
            node = node.unary_input()?;
        }
        match node {
            PhysicalNode::Scan { table, access: ScanAccess::Secondary {
                index, key: executor::plan::IndexSearch::Tuple(key),
            }} => Some((table, index, key, limit)),
            _ => None,
        }
    }

    fn scan(&self) -> Option<(&T, &ScanAccess<I>)> {
        let mut node = &self.plan.root;
        while let Some(input) = node.unary_input() {
            node = input;
        }
        let PhysicalNode::Scan { table, access } = node else { return None };
        Some((table, access))
    }

    pub fn explain_extended<'a>(
        &'a self, table_name: impl Fn(&'a T) -> &'a [u8], index_name: impl Fn(&'a I) -> &'a [u8],
    ) -> String {
        let mut description = String::new();
        describe_node(&mut description, &self.plan.root, 0, &table_name, &index_name).unwrap();
        description
    }

    /// Only the main scan is supplied by the writer. Nested reads, including
    /// reads of the same relation, retain the original statement snapshot.
    pub(crate) fn returning_input(&mut self) -> error::Result<&mut Vec<Vec<ScalarValue>>> {
        let PhysicalNode::Projection { input, .. } = &mut self.plan.root else {
            return Err(sql_error::unsupported());
        };
        let PhysicalNode::ScalarApply { outer, .. } = input.as_mut() else {
            return Err(sql_error::unsupported());
        };
        if matches!(outer.as_ref(), PhysicalNode::Scan { .. }) {
            **outer = PhysicalNode::Images { rows: Vec::new() };
        }
        let PhysicalNode::Images { rows } = outer.as_mut() else {
            return Err(sql_error::unsupported());
        };
        Ok(rows)
    }

    pub fn execute<R>(
        &self, parameters: &[ScalarValue], reader: &R, control: ExecContext<'_>,
        eval: scalar::EvalContext<'_>,
        consume: impl FnMut(QueryBatches<'_, R::Error>) -> Result<(), R::Error>,
    ) -> Result<(), R::Error>
    where
        R: StatementReader<Table = T, Index = I>,
    {
        executor::execute(&self.plan, parameters, reader, control, eval, consume)
    }
}

fn scan_explanation<'a, I>(
    access: &'a ScanAccess<I>, index_name: impl FnOnce(&'a I) -> &'a [u8],
) -> (&'static [u8], Option<&'a [u8]>) {
    match access {
        ScanAccess::Fulltext(search) => (b"FULLTEXT INDEX SEARCH", Some(&search.index_name)),
        ScanAccess::Ann(search) => (b"HNSW INDEX SEARCH", Some(&search.index_name)),
        ScanAccess::Table(PrimaryScan::ParallelRanges(_)) => (b"PARALLEL TABLE SCAN", None),
        ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Point(_))) => (b"PRIMARY KEY LOOKUP", Some(b"PRIMARY")),
        ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Range { .. })) => (b"PRIMARY KEY RANGE SCAN", Some(b"PRIMARY")),
        ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)) => (b"TABLE SCAN", None),
        ScanAccess::Secondary { index, key: executor::plan::IndexSearch::SignedRange { .. } } =>
            (b"SECONDARY INDEX RANGE SCAN", Some(index_name(index))),
        ScanAccess::Secondary { index, .. } => (b"SECONDARY INDEX LOOKUP", Some(index_name(index))),
    }
}

fn describe_node<'a, T, I>(
    description: &mut String, node: &'a PhysicalNode<T, I>, indent: usize,
    table_name: &impl Fn(&'a T) -> &'a [u8], index_name: &impl Fn(&'a I) -> &'a [u8],
) -> std::fmt::Result {
    let inner_plan = |description: &mut String, inner: &'a executor::plan::Inner<T, I>, probe: bool| {
        writeln!(description)?;
        match inner {
            executor::plan::Inner::Table(table) => write!(description, "{:width$}{} on {}", "",
                if probe { "PRIMARY KEY PROBE" } else { "TABLE SCAN" },
                String::from_utf8_lossy(table_name(table)), width = indent + 2),
            executor::plan::Inner::Query(plan) =>
                describe_node(description, &plan.root, indent + 2, table_name, index_name),
        }
    };
    let name = |bytes| String::from_utf8_lossy(bytes);
    write!(description, "{:indent$}", "")?;
    match node {
        PhysicalNode::OneRow => write!(description, "One row"),
        PhysicalNode::Images { .. } => write!(description, "Returning rows"),
        PhysicalNode::Values { rows } => write!(description, "Values ({} rows)", rows.len()),
        PhysicalNode::BindOuter { .. } => write!(description, "Correlated input"),
        PhysicalNode::FunctionScan { .. } => write!(description, "Function scan"),
        PhysicalNode::ProjectSet { .. } => write!(description, "ProjectSet"),
        PhysicalNode::Append { children } => {
            writeln!(description, "Append")?;
            for child in children {
                describe_node(description, child, indent + 2, table_name, index_name)?;
            }
            Ok(())
        }
        PhysicalNode::ScalarApply { outer, probes } => {
            writeln!(description, "Scalar subqueries")?;
            describe_node(description, outer, indent + 2, table_name, index_name)?;
            for probe in probes {
                describe_node(description, &probe.input, indent + 2, table_name, index_name)?;
            }
            Ok(())
        }
        PhysicalNode::ScalarSubquery { .. } => write!(description, "Scalar subquery"),
        PhysicalNode::Scan { table, access } => {
            let (access, key) = scan_explanation(access, index_name);
            write!(description, "{} on {}", name(access), name(table_name(table)))?;
            if let Some(key) = key {
                write!(description, " using {}", name(key))?;
            }
            Ok(())
        }
        PhysicalNode::Filter { predicates, .. } => write!(description, "Filter {predicates:?}"),
        PhysicalNode::Projection { expressions: Projection::Expressions { items, .. }, .. } =>
            write!(description, "Projection {items:?}"),
        PhysicalNode::Projection { expressions: Projection::Prefix(width), .. } =>
            write!(description, "Projection (first {width} columns)"),
        PhysicalNode::Sort { keys, .. } => write!(description, "Sort {keys:?}"),
        PhysicalNode::Distinct { keys, .. } => write!(description, "Distinct {keys:?}"),
        PhysicalNode::Aggregate { keys, expressions, .. } => write!(description, "Aggregate {expressions:?} by {keys:?}"),
        PhysicalNode::WindowAggregates { partition, expressions, outputs, .. } => write!(description, "Window aggregates {expressions:?} into {outputs:?} by {partition:?}"),
        PhysicalNode::RowNumber { partition, output, .. } => write!(description, "Row number into slot {} by {partition:?}", output.0),
        PhysicalNode::LockRows { .. } => write!(description, "LockRows"),
        PhysicalNode::Page { count, offset, .. } => match offset {
            Some(offset) => write!(description, "Limit {count} Offset {offset}"),
            None => write!(description, "Limit {count}"),
        },
        PhysicalNode::Limit { count, offset, .. } => match (*count, *offset) {
            (_, 0) => write!(description, "Limit {count}"),
            (u64::MAX, _) => write!(description, "Offset {offset}"),
            _ => write!(description, "Limit {count} Offset {offset}"),
        },
        PhysicalNode::SubqueryFilter { outer, inner, .. } => {
            writeln!(description, "Subquery filter")?;
            describe_node(description, outer, indent + 2, table_name, index_name)?;
            inner_plan(description, inner, false)
        }
        PhysicalNode::NestedLoop { outer, inner, probe, .. } => {
            writeln!(description, "Nested loop join")?;
            describe_node(description, outer, indent + 2, table_name, index_name)?;
            inner_plan(description, inner, probe.is_some())
        }
        PhysicalNode::IndexNestedLoopJoin(join) => {
            writeln!(description, "Index nested loop join (outer slot {})", join.outer_slot.0)?;
            describe_node(description, &join.outer, indent + 2, table_name, index_name)?;
            write!(description, "\n{:width$}INDEX PROBE on {} using {}", "", name(table_name(&join.inner.table)),
                name(index_name(&join.inner.index)), width = indent + 2)
        }
    }?;
    if let Some(input) = node.unary_input() {
        description.push('\n');
        describe_node(description, input, indent + 2, table_name, index_name)?;
    }
    Ok(())
}

pub(crate) enum SelectPurpose<'a> {
    InsertReturning(crate::catalog::Parameters<'a>),
    WriteSource(crate::catalog::Parameters<'a>),
    Execute(crate::catalog::Parameters<'a>),
    View,
}

pub(crate) struct AnalyzedSelect<'sql, C: ReadCatalog> {
    pub(crate) query: query::Query<'sql>,
    views: std::collections::BTreeSet<catalog_types::Oid>,
    catalog: C,
    tables: Vec<ReadTable<C::Table>>,
    parallel: bool,
    index_scan: bool,
    timeout_hint_us: Option<u64>,
}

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
    let parameters = match purpose {
        SelectPurpose::InsertReturning(parameters) | SelectPurpose::Execute(parameters)
        | SelectPurpose::WriteSource(parameters) => parameters,
        SelectPurpose::View => {
            context.view_definition = true;
            crate::catalog::Parameters::Simple
        }
    };
    let mut catalog = catalog()?;
    let mut tables = Vec::new();
    let mut views = std::collections::BTreeSet::new();
    let mut checks = ColumnChecks::default();
    let bound = {
        let snapshot = Snapshot::new(
            |name: &catalog_types::TableName<'_>| {
                let Some(source) = catalog.lookup_source(TableReference {
                    schema: name.schema_explicit.then_some(name.schema),
                    name: name.name,
                }, &mut checks)?
                else {
                    return Ok(catalog_types::RelationLookup::Missing);
                };
                let schema = match source {
                    ReadSource::Base(mut table) => {
                        if matches!(purpose, SelectPurpose::InsertReturning(_)) {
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
                Ok(catalog_types::RelationLookup::Table(schema))
            },
            parameters,
            resolver,
        );
        if matches!(purpose, SelectPurpose::WriteSource(_)) {
            binding::bind_write_source(node, sql, context, &snapshot)
        } else {
            binding::bind_native_read(node, sql, context, &snapshot)
        }
    };
    // Check privilege even when binding rejected a column on a table it resolved.
    let tables = tables
        .into_iter()
        .map(|table| table.authorize(&mut catalog))
        .collect::<Result<Vec<_>, _>>()?;
    let bound = bound?.ok_or_else(sql_error::unsupported)?;
    checks.enforce(&bound)?;
    Ok(AnalyzedSelect {
        query: bound,
        views,
        catalog,
        tables,
        parallel: parallel && settings.parallel_scan,
        index_scan: settings.index_scan,
        timeout_hint_us,
    })
}

/// Admit the SQL clauses implemented by the native read pipeline.
/// Compile a SELECT against catalog metadata and the caller's SELECT privileges.
pub fn prepare_select<C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>,
    schema: &[u8],
    query: QuerySource<'_>,
    parameters: crate::catalog::Parameters<'_>,
    catalog: impl FnOnce() -> error::Result<C>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    analyze_select(resolver, schema, query, SelectPurpose::Execute(parameters), catalog)?.plan(resolver)
}

impl<C: ReadCatalog> AnalyzedSelect<'_, C> {
    pub(crate) fn plan(self, resolver: ::catalog::Resolver<'_, '_>) -> error::Result<CompiledQuery<C::Table, C::Index>> {
        plan_observing_rewrite(resolver, self, |_| Ok(()))
    }
}

/// EXPLAIN can inspect the actual expanded tree before optimization consumes it.
pub(crate) fn plan_observing_rewrite<C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>,
    analyzed: AnalyzedSelect<'_, C>,
    observe: impl FnOnce(&query::Query<'_>) -> error::Result<()>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    let AnalyzedSelect {
        query: mut bound,
        views,
        mut catalog,
        mut tables,
        parallel,
        index_scan,
        timeout_hint_us,
    } = analyzed;
    if let [table] = tables.as_slice() {
        if views.is_empty() && bound.relations.len() == 1 && bound.subqueries.is_empty()
            && bound.common_tables.is_empty() && bound.set.is_none() && !bound.filter.is_empty() {
            catalog.restrict_scan(&table.handle, &bound.filter)?;
        }
    }
    let expanded = !views.is_empty();
    if expanded {
        let mut references = 0usize;
        let mut checks = ColumnChecks::default();
        rewrite::expand::<error::Error>(&mut bound, &mut |reference, stack| {
            if stack.is_empty() && !views.contains(&reference.id) {
                return Ok(None);
            }
            if stack.contains(&reference.id) {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_RECURSION,
                    "infinite recursion detected in rules for relation",
                )
                .into());
            }
            references += 1;
            if stack.len() >= 32 || references > 4096 {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED,
                    "view nesting limit exceeded",
                )
                .into());
            }
            match catalog.stored_source(reference, stack.last().copied(), &mut checks)? {
                ReadSource::Base(table) => {
                    tables.push(table.authorize(&mut catalog)?);
                    Ok(None)
                }
                ReadSource::View(query) => Ok(Some(query)),
            }
        })?;
        checks.enforce(&bound)?;
    }
    rewrite::expand_virtuals(&mut bound, tables.iter().map(|table| (table.columns.id, &table.virtuals)));
    rewrite::query(&mut bound);
    observe(&bound)?;
    let requires_transaction = bound.requires_transaction();
    let optimizer::OptimizedQuery { plan: logical, unused_sources } = optimizer::optimize(bound)?;
    let mut storage = StorageCatalog { resolver, catalog: &mut catalog, tables, index_scan };
    for source in unused_sources {
        storage.take_handle(&source)?;
    }
    let (physical, origins) = codegen::generate(logical, &mut storage, parallel)?;
    if !storage.tables.is_empty() { return Err(sql_error::unsupported()); }
    let mut plan = make_plan(physical, origins)?;
    plan.requires_transaction = requires_transaction;
    plan.expanded = expanded;
    plan.timeout_hint_us = timeout_hint_us;
    Ok(plan)
}

struct StorageCatalog<'a, C: ReadCatalog> {
    resolver: ::catalog::Resolver<'a, 'a>,
    index_scan: bool,
    catalog: &'a mut C,
    tables: Vec<ReadTable<C::Table>>,
}

impl<C: ReadCatalog> StorageCatalog<'_, C> {
    fn take_handle(&mut self, source: &RelationRef<'_>) -> error::Result<ReadTable<C::Table>> {
        let index = self.tables.iter().position(|t| t.columns.id == source.id && t.columns.version == source.version)
            .ok_or_else(sql_error::unsupported)?;
        Ok(self.tables.remove(index))
    }
}

impl<C: ReadCatalog> PlanCatalog for StorageCatalog<'_, C> {
    type Table = C::Table;
    type Index = C::Index;
    type Error = error::Error;

    fn aggregate(
        &self,
        call: &query::Aggregate,
    ) -> error::Result<sql_types::postgres::routines::AggregateDefinition> {
        let function = call.function.ok_or_else(sql_error::unsupported)?;
        if function.operator.is_some() {
            return Err(sql_error::unsupported());
        }
        Ok(self.resolver.aggregate(function.oid)?)
    }

    fn index_scans_enabled(&self) -> bool {
        self.index_scan
    }

    fn take_table(&mut self, source: &RelationRef<'_>, filters: &[query::Predicate]) -> error::Result<ScanTable<C::Table>> {
        let table = self.take_handle(source)?;
        self.catalog.scan_scope(&table.handle, source.only)?;
        if !source.only && !filters.is_empty() {
            self.catalog.restrict_scan(&table.handle, filters)?;
        }
        Ok(ScanTable {
            handle: table.handle, slots: table.slots, ordinary: table.ordinary_columns,
            fulltext: table.fulltext_columns,
            origin: ColumnOrigin {
                schema: table.columns.schema, table: table.name, primary_key: table.primary_key,
                alias: source.alias.as_deref().unwrap_or(&source.name).to_vec(),
            },
        })
    }

    fn require_base(&mut self, table: &C::Table) -> error::Result<()> {
        self.catalog.require_base_storage(table)
    }

    fn fulltext(&mut self, table: &C::Table) -> error::Result<Vec<FulltextIndex>> {
        self.catalog.fulltext_indexes(table)
    }

    fn tuple_index(
        &mut self, table: &C::Table, filter: &[query::Predicate],
    ) -> error::Result<Option<(C::Index, executor::plan::TupleSearch)>> {
        self.catalog.tuple_index(table, filter)
    }

    fn index<V>(&mut self, table: &C::Table, primary: u64, allowed: impl Fn(&[u8]) -> bool,
        key: impl FnMut(u64, bool) -> Option<V>) -> error::Result<Option<(C::Index, V)>> {
        if !self.index_scan { return Ok(None); }
        self.catalog.find_index(table, primary, allowed, key)
    }
}

fn make_plan<T, I>(
    codegen::LoweredQuery { plan, parameter_types, output_columns }: codegen::LoweredQuery<'_, T, I>,
    origins: ColumnOrigins,
) -> error::Result<CompiledQuery<T, I>> {
    let columns = output_columns.into_iter().enumerate().map(|(slot, item)| {
        let descriptor = plan.output.column(slot).ok_or_else(sql_error::unsupported)?;
        let ColumnOrigin { schema, alias, table, primary_key } =
            origins.get(item.source_relation()).cloned().unwrap_or_default();
        let catalog_id = match &item.expression {
            Expr::Column(ColumnRef::Column(column)) => column.catalog_id(),
            _ => None,
        };
        let display_length = match &item.expression {
            Expr::Predicate(_) => u32::try_from(item.expression.precision()).ok(),
            _ => None,
        };
        let computed = !matches!(item.expression, Expr::Column(_) | Expr::OutputRef { .. });
        let original_name = item.original_name.map_or_else(Vec::new, |name| name.into_owned());
        Ok(SelectColumn {
            procedure_labels: None,
            descriptor: descriptor.clone(),
            display_length,
            computed,
            primary_key: catalog_id.is_some() && catalog_id == primary_key.map(CatalogColumnId),
            schema,
            table: alias,
            original_table: table,
            name: item.display_name.into_owned(),
            original_name,
        })
    }).collect::<error::Result<_>>()?;
    Ok(CompiledQuery { requires_transaction: false, expanded: false, plan, parameter_types, columns, timeout_hint_us: None })
}
