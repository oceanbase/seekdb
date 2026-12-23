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

pub(crate) mod joins;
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
    fn lookup_source(&mut self, source: TableReference<'_>, _checks: Option<&mut ColumnChecks>) -> error::Result<Option<ReadSource<Self::Metadata>>> {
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
    fn for_update(&mut self, _table: &Self::Table) -> error::Result<()> {
        Err(sql_error::unsupported())
    }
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
    pub(crate) scalar_safety: Option<query::ParallelSafety>,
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
    pub(crate) fn materialized(columns: Vec<SelectColumn>, values: Vec<Vec<ScalarValue>>) -> error::Result<Self> {
        let mut rows = Vec::with_capacity(values.len());
        for row in values {
            if row.len() != columns.len() {
                return Err(sql_error::invalid_row());
            }
            rows.push(row.into_iter().zip(&columns).map(|(value, column)| {
                scalar::PhysicalExpr::constant(value, column.descriptor.sql_type.clone())
            }).collect());
        }
        let output = sql_types::RowLayout::new(columns.iter().map(|c| c.descriptor.clone()).collect());
        Ok(Self {
            plan: PhysicalPlan { root: PhysicalNode::Values { rows }, output },
            columns, requires_transaction: false, expanded: false, scalar_safety: None,
            parameter_types: BTreeMap::new(), timeout_hint_us: None,
        })
    }

    pub(crate) fn full_hash_join(&self) -> Option<((&T, usize), (&T, usize))> {
        let mut node = &self.plan.root;
        while let PhysicalNode::Projection { input, .. } = node {
            node = input;
        }
        let PhysicalNode::NestedLoop {
            outer, inner: executor::plan::Inner::Table(right), condition, ..
        } = node else { return None };
        let PhysicalNode::Scan { table: left, .. } = outer.as_ref() else { return None };
        let (a, b) = condition.full_hash_keys()?;
        (condition.predicates.len() == 1).then_some(((left, a.0), (right, b.0)))
    }

    pub(crate) fn into_physical(self) -> PhysicalPlan<T, I> {
        self.plan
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

    pub(crate) fn supports_backward_scan(&self) -> bool {
        let mut node = &self.plan.root;
        while let PhysicalNode::Projection { input, .. }
            | PhysicalNode::Filter { input, .. }
            | PhysicalNode::Limit { input, .. } = node
        {
            node = input;
        }
        matches!(node, PhysicalNode::Scan { .. } | PhysicalNode::FunctionScan { .. }
            | PhysicalNode::Values { .. } | PhysicalNode::Sort { .. })
    }

    pub fn primary_point_table(&self) -> Option<&T> {
        if self.expanded {
            return None;
        }
        let (table, access) = self.scan()?;
        matches!(access, ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Point(_))))
            .then_some(table)
    }

    pub(crate) fn join_path(&self) -> Option<(Option<&I>, bool)> {
        let mut node = &self.plan.root;
        while matches!(node, PhysicalNode::Projection { .. } | PhysicalNode::Filter { .. }) {
            node = node.unary_input()?;
        }
        match node {
            PhysicalNode::IndexNestedLoopJoin(join) => Some((Some(&join.inner.index), false)),
            PhysicalNode::NestedLoop { condition, .. } => Some((None, !condition.hash_filter.is_empty())),
            _ => None,
        }
    }

    pub(crate) fn root(&self) -> &PhysicalNode<T, I> {
        &self.plan.root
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
        PhysicalNode::Values { rows } => write!(description, "Values ({} rows)", rows.len()),
        PhysicalNode::BindOuter { .. } => write!(description, "Correlated input"),
        PhysicalNode::FunctionScan { .. } => write!(description, "Function scan"),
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
        PhysicalNode::RowNumber { partition, output, .. } => write!(description, "Row number into slot {} by {partition:?}", output.0),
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
        PhysicalNode::NestedLoop { outer, inner, probe, condition } => {
            if condition.full_hash_keys().is_some() {
                writeln!(description, "Hash Full Join")?;
            } else {
                writeln!(description, "Nested loop join")?;
            }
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
    Execute(crate::catalog::Parameters<'a>),
    View,
}

pub(crate) struct AnalyzedSelect<'sql, C: ReadCatalog> {
    pub(crate) query: query::Query<'sql>,
    views: std::collections::BTreeSet<catalog_types::Oid>,
    catalog: C,
    tables: Vec<ReadTable<C::Table>>,
    parallel: bool,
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
        SelectPurpose::Execute(parameters) => parameters,
        SelectPurpose::View => {
            context.view_definition = true;
            crate::catalog::Parameters::Simple
        }
    };
    let mut catalog = catalog()?;
    let mut tables = Vec::new();
    let mut views = std::collections::BTreeSet::new();
    // CREATE VIEW binds object identities and column types. Access to its
    // sources is checked on expansion with the effective definer/invoker.
    let mut checks = (!context.view_definition).then(ColumnChecks::default);
    let bound = {
        let snapshot = Snapshot::new(
            |name: &catalog_types::TableName<'_>| {
                let Some(source) = catalog.lookup_source(TableReference {
                    schema: name.schema_explicit.then_some(name.schema),
                    name: name.name,
                }, checks.as_mut())?
                else {
                    return Ok(catalog_types::RelationLookup::Missing);
                };
                let schema = match source {
                    ReadSource::Base(table) => {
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
        binding::bind_native_read(node, sql, context, &snapshot)
    };
    // Check privilege even when binding rejected a column on a table it resolved.
    let tables = tables
        .into_iter()
        .map(|table| table.authorize(&mut catalog))
        .collect::<Result<Vec<_>, _>>()?;
    let bound = bound?.ok_or_else(sql_error::unsupported)?;
    if let Some(checks) = checks {
        checks.enforce(&bound)?;
    }
    Ok(AnalyzedSelect {
        query: bound,
        views,
        catalog,
        tables,
        parallel,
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

impl AnalyzedSelect<'_, &crate::rows::Access<'_>> {
    pub(crate) fn cursor_locator(&mut self) -> error::Result<Option<::catalog::RelationVersion>> {
        let [table] = self.tables.as_slice() else { return Ok(None) };
        let query = &mut self.query;
        if table.handle.is_virtual() || table.primary_key.is_none()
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
        let relation = self.catalog.resolve(&table.handle)?;
        let column = &relation.codec().columns()[relation.codec().primary_slot()];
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
        Ok(Some(table.handle.version))
    }
}

impl<C: ReadCatalog> AnalyzedSelect<'_, C> {
    pub(crate) fn plan(self, resolver: ::catalog::Resolver<'_, '_>) -> error::Result<CompiledQuery<C::Table, C::Index>> {
        plan_observing_rewrite(resolver, self, |_, _| Ok(()))
    }
}

/// Bind a stored rule by object identity. Its range table has not yet been
/// opened in the refreshing transaction, so even base sources need resolution.
pub(crate) fn plan_stored<C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>, query: query::Query<'static>, catalog: C,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    for function in query.called_functions() {
        resolver.require_execute(function)?;
    }
    let analyzed = AnalyzedSelect {
        query, catalog, views: Default::default(), tables: Vec::new(), parallel: false, timeout_hint_us: None,
    };
    plan_sources(resolver, analyzed, true, |_, _| Ok(()))
    }

// Only a single, uncorrelated PL projection can use the debug worker.
// Unclassified expressions stay on the ordinary execution path.
pub(crate) fn scalar_function_safety(query: &query::Query<'_>) -> Option<query::ParallelSafety> {
    use query::{Function, ParallelSafety};

    fn inspect(expr: &Expr, safety: &mut Option<ParallelSafety>) -> Option<()> {
        let operands = match expr {
            Expr::Null | Expr::Boolean(_) | Expr::Literal(_) | Expr::Parameter(_)
                | Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. } => return Some(()),
            Expr::Call { function: Function::Sql { .. }, sql: Some(def), operands, .. }
                if def.plpgsql && !def.returns_set && !def.result.is_composite()
                    && !def.result.is_domain() && def.result.oid() != sql_types::Oid::RECORD => {
                *safety = Some(safety.map_or(def.parallel, |other| other.max(def.parallel)));
                operands
            }
            Expr::Call { function: Function::Cast | Function::AssignmentCast, operands, .. } => operands,
            _ => return None,
        };
        operands.iter().try_for_each(|operand| inspect(operand, safety))
    }

    if !query.relations.is_empty() || query.lock.is_some() || query.output_target.is_some()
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

/// EXPLAIN can inspect the actual expanded tree before optimization consumes it.
pub(crate) fn plan_observing_rewrite<C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>,
    analyzed: AnalyzedSelect<'_, C>,
    observe: impl FnOnce(&query::Query<'_>, Option<joins::Join>) -> error::Result<()>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    plan_sources(resolver, analyzed, false, observe)
}

fn plan_sources<C: ReadCatalog>(
    resolver: ::catalog::Resolver<'_, '_>,
    analyzed: AnalyzedSelect<'_, C>,
    stored: bool,
    observe: impl FnOnce(&query::Query<'_>, Option<joins::Join>) -> error::Result<()>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    let AnalyzedSelect {
        query: mut bound,
        views,
        mut catalog,
        mut tables,
        parallel,
        timeout_hint_us,
    } = analyzed;
    if let [table] = tables.as_slice() {
        if views.is_empty() && bound.relations.len() == 1 && bound.subqueries.is_empty()
            && bound.common_tables.is_empty() && bound.set.is_none() && !bound.filter.is_empty() {
            catalog.restrict_scan(&table.handle, &bound.filter)?;
        }
    }
    let expanded = stored || !views.is_empty();
    if expanded {
        let mut references = 0usize;
        let mut checks = ColumnChecks::default();
        rewrite::expand::<error::Error>(&mut bound, &mut |reference, stack| {
            if !stored && stack.is_empty() && !views.contains(&reference.id) {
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
    let join = joins::reorder(resolver, &mut bound)?;
    observe(&bound, join)?;
    let requires_transaction = bound.lock.is_some() || bound.requires_transaction();
    if matches!(bound.lock, Some(query::QueryLock::DefaultWait)) {
        // Only a complete base scan can lock rows at the cursor. Filters and
        // limits need a LockRows step after the executor selects the tuples.
        let [table] = tables.as_slice() else { return Err(sql_error::unsupported()) };
        if expanded || bound.relations.len() != 1 || bound.options.distinct
            || !bound.filter.is_empty() || !bound.order.is_empty() || bound.limit.is_some()
            || bound.grouping.is_some() || !bound.having.is_empty() || bound.set.is_some()
            || !bound.subqueries.is_empty() || !bound.common_tables.is_empty()
            || bound.projection.iter().any(|p| p.expression.contains_aggregate() || p.expression.contains_window())
        {
            return Err(sql_error::unsupported());
        }
        catalog.for_update(&table.handle)?;
        bound.lock = None;
    }
    let scalar_safety = scalar_function_safety(&bound);
    let logical = optimizer::optimize(bound)?;
    let mut storage = StorageCatalog { resolver, catalog: &mut catalog, tables };
    let (physical, origins) = codegen::generate(logical, &mut storage, parallel)?;
    if !storage.tables.is_empty() { return Err(sql_error::unsupported()); }
    let mut plan = make_plan(physical, origins)?;
    plan.requires_transaction = requires_transaction;
    if matches!(&plan.plan.root, PhysicalNode::Projection { input, .. } if matches!(&**input, PhysicalNode::OneRow)) {
        plan.scalar_safety = scalar_safety;
    }
    plan.expanded = expanded;
    plan.timeout_hint_us = timeout_hint_us;
    Ok(plan)
}

struct StorageCatalog<'a, C: ReadCatalog> {
    resolver: ::catalog::Resolver<'a, 'a>,
    catalog: &'a mut C,
    tables: Vec<ReadTable<C::Table>>,
}

impl<C: ReadCatalog> PlanCatalog for StorageCatalog<'_, C> {
    type Table = C::Table;
    type Index = C::Index;
    type Error = error::Error;

    fn function_type(&self, oid: sql_types::Oid) -> error::Result<SqlType> {
        Ok(self.resolver.function_type(oid)?)
    }

    fn aggregate(
        &self,
        call: &query::Aggregate,
    ) -> error::Result<sql_types::postgres::routines::AggregateDefinition> {
        if call.function.operator.is_some() {
            return Err(sql_error::unsupported());
        }
        Ok(self.resolver.aggregate(call.function.oid)?)
    }

    fn take_table(&mut self, source: &RelationRef<'_>) -> error::Result<ScanTable<C::Table>> {
        // Both transition tables retain the triggering relation's version.
        // Prefer the bound name even if the planner visits inputs in a different order.
        let matches = |t: &ReadTable<_>| t.columns.id == source.id && t.columns.version == source.version;
        let index = self.tables.iter().position(|t| matches(t) && t.name == source.name)
            .or_else(|| self.tables.iter().position(matches))
            .ok_or_else(sql_error::unsupported)?;
        let table = self.tables.remove(index);
        self.catalog.scan_scope(&table.handle, source.only)?;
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
        self.catalog.find_index(table, primary, allowed, key)
    }
}

pub(crate) fn output_column(
    item: query::TargetEntry<'_>, descriptor: ColumnDesc, origins: &ColumnOrigins,
) -> SelectColumn {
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
    SelectColumn {
        procedure_labels: None,
        descriptor,
        display_length,
        computed,
        primary_key: catalog_id.is_some() && catalog_id == primary_key.map(CatalogColumnId),
        schema,
        table: alias,
        original_table: table,
        name: item.display_name.into_owned(),
        original_name,
    }
}

fn make_plan<T, I>(
    codegen::LoweredQuery { plan, parameter_types, output_columns }: codegen::LoweredQuery<'_, T, I>,
    origins: ColumnOrigins,
) -> error::Result<CompiledQuery<T, I>> {
    let columns = output_columns.into_iter().enumerate().map(|(slot, item)| {
        let descriptor = plan.output.column(slot).ok_or_else(sql_error::unsupported)?;
        Ok(output_column(item, descriptor.clone(), &origins))
    }).collect::<error::Result<_>>()?;
    Ok(CompiledQuery { requires_transaction: false, scalar_safety: None, expanded: false, plan, parameter_types, columns, timeout_hint_us: None })
}
