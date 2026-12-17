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
use scalar::ProcedureLabels as _;
use values::ScalarValue;
use std::collections::BTreeMap;
use std::fmt::Write;

use crate::{catalog::Snapshot, QuerySource, TableReference};

/// Schema lookup and explicit authorization against one statement catalog.
pub(crate) trait ReadCatalog {
    type Metadata;
    type Table;
    type Index;

    fn lookup_table(&mut self, source: TableReference<'_>) -> error::Result<ReadTable<Self::Metadata>>;
    fn authorize_select(&mut self, metadata: Self::Metadata) -> error::Result<Self::Table>;
    fn require_base_storage(&mut self, table: &Self::Table) -> error::Result<()>;
    fn fulltext_indexes(&mut self, table: &Self::Table) -> error::Result<Vec<FulltextIndex>>;
    fn find_index<V>(
        &mut self, table: &Self::Table, primary: u64,
        allowed: impl Fn(&[u8]) -> bool,
        match_column: impl FnMut(u64) -> Option<V>,
    ) -> error::Result<Option<(Self::Index, V)>>;
}

/// Resolved table and the snapshot offered to the binder.
pub(crate) struct ReadTable<T> {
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
        let Self { handle, name, columns, slots, primary_key, ordinary_columns, fulltext_columns } = self;
        Ok(ReadTable {
            handle: catalog.authorize_select(handle)?, name, columns, slots, primary_key,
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
    plan: PhysicalPlan<T, I>,
    procedure_labels: Option<std::sync::Arc<crate::catalog::ProcedureLabels>>,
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

    pub fn primary_point_table(&self) -> Option<&T> {
        let (table, access) = self.scan()?;
        matches!(access, ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Point(_))))
            .then_some(table)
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
        let eval = scalar::EvalContext {
            procedure_labels: self.procedure_labels.as_deref().map(|labels| labels as _),
            ..eval
        };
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
        ScanAccess::Secondary { index, .. } => (b"SECONDARY INDEX LOOKUP", Some(index_name(index))),
    }
}

fn describe_node<'a, T, I>(
    description: &mut String, node: &'a PhysicalNode<T, I>, indent: usize,
    table_name: &impl Fn(&'a T) -> &'a [u8], index_name: &impl Fn(&'a I) -> &'a [u8],
) -> std::fmt::Result {
    let name = |bytes| String::from_utf8_lossy(bytes);
    write!(description, "{:indent$}", "")?;
    match node {
        PhysicalNode::OneRow => write!(description, "One row"),
        PhysicalNode::Values { rows } => write!(description, "Values ({} rows)", rows.len()),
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
        PhysicalNode::Limit { count, .. } => write!(description, "Limit {count}"),
        PhysicalNode::SubqueryFilter { outer, inner, .. } => {
            writeln!(description, "Subquery filter")?;
            describe_node(description, outer, indent + 2, table_name, index_name)?;
            write!(description, "\n{:width$}TABLE SCAN on {}", "", name(table_name(inner)), width = indent+2)
        }
        PhysicalNode::NestedLoop { outer, inner, probe } => {
            writeln!(description, "Nested loop join")?;
            describe_node(description, outer, indent + 2, table_name, index_name)?;
            write!(description, "\n{:width$}{} on {}", "", if probe.is_some() {"PRIMARY KEY PROBE"} else {"TABLE SCAN"},
                name(table_name(inner)), width = indent+2)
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
    needs_procedure_labels: bool,
    catalog: C,
    tables: Vec<ReadTable<C::Table>>,
    parallel: bool,
    timeout_hint_us: Option<u64>,
}

/// Resolve and authorize one SELECT. A view stores this tree before rewrite.
pub(crate) fn analyze_select<'sql, C: ReadCatalog>(
    resolver: Option<::catalog::Resolver<'_, '_>>,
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
    let (bound, needs_procedure_labels) = {
        let snapshot = Snapshot::new(
            |name: &catalog_types::TableName<'_>| {
                let table = catalog.lookup_table(TableReference {
                    schema: name.schema_explicit.then_some(name.schema),
                    name: name.name,
                })?;
                let schema = table.columns.clone();
                tables.push(table);
                Ok(catalog_types::RelationLookup::Table(schema))
            },
            parameters,
            resolver,
        );
        let bound = binding::bind_native_read(node, sql, context, &snapshot);
        (bound, snapshot.needs_procedure_labels.get())
    };
    // Check privilege even when binding rejected a column on a table it resolved.
    let tables = tables
        .into_iter()
        .map(|table| table.authorize(&mut catalog))
        .collect::<Result<Vec<_>, _>>()?;
    let bound = bound?.ok_or_else(sql_error::unsupported)?;
    Ok(AnalyzedSelect {
        query: bound,
        needs_procedure_labels,
        catalog,
        tables,
        parallel,
        timeout_hint_us,
    })
}

/// Admit the SQL clauses implemented by the native read pipeline.
/// Compile a SELECT against catalog metadata and the caller's SELECT privileges.
pub fn prepare_select<C: ReadCatalog>(
    resolver: Option<::catalog::Resolver<'_, '_>>,
    schema: &[u8],
    query: QuerySource<'_>,
    parameters: crate::catalog::Parameters<'_>,
    catalog: impl FnOnce() -> error::Result<C>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    let AnalyzedSelect {
        query: mut bound,
        needs_procedure_labels,
        mut catalog,
        tables,
        parallel,
        timeout_hint_us,
    } = analyze_select(resolver, schema, query, SelectPurpose::Execute(parameters), catalog)?;
    rewrite::query(&mut bound);
    let logical = optimizer::optimize(bound)?;
    let mut storage = StorageCatalog { resolver, catalog: &mut catalog, tables };
    let (physical, origins) = codegen::generate(logical, &mut storage, parallel)?;
    if !storage.tables.is_empty() { return Err(sql_error::unsupported()); }
    let mut plan = make_plan(physical, origins)?;
    if needs_procedure_labels || plan.columns.iter().any(|c| c.descriptor.sql_type.oid() == sql_types::Oid::REGPROC) {
        let labels = std::sync::Arc::new(crate::catalog::ProcedureLabels::load(
            resolver.ok_or_else(sql_error::unsupported)?,
        )?);
        for column in &mut plan.columns {
            if column.descriptor.sql_type.oid() == sql_types::Oid::REGPROC {
                column.procedure_labels = Some(labels.clone());
            }
        }
        plan.procedure_labels = Some(labels);
    }
    plan.timeout_hint_us = timeout_hint_us;
    Ok(plan)
}

struct StorageCatalog<'a, C: ReadCatalog> {
    resolver: Option<::catalog::Resolver<'a, 'a>>,
    catalog: &'a mut C,
    tables: Vec<ReadTable<C::Table>>,
}

impl<C: ReadCatalog> PlanCatalog for StorageCatalog<'_, C> {
    type Table = C::Table;
    type Index = C::Index;
    type Error = error::Error;

    fn aggregate(
        &self,
        call: &query::Aggregate,
    ) -> error::Result<sql_types::postgres::routines::AggregateDefinition> {
        if call.function.operator.is_some() {
            return Err(sql_error::unsupported());
        }
        let resolver = self.resolver.ok_or_else(sql_error::unsupported)?;
        Ok(resolver.aggregate(call.function.oid)?)
    }

    fn take_table(&mut self, source: &RelationRef<'_>) -> error::Result<ScanTable<C::Table>> {
        let index = self.tables.iter().position(|t| t.columns.id == source.id && t.columns.version == source.version)
            .ok_or_else(sql_error::unsupported)?;
        let table = self.tables.remove(index);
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

    fn index<V>(&mut self, table: &C::Table, primary: u64, allowed: impl Fn(&[u8]) -> bool,
        key: impl FnMut(u64) -> Option<V>) -> error::Result<Option<(C::Index, V)>> {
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
    Ok(CompiledQuery { plan, parameter_types, columns, timeout_hint_us: None, procedure_labels: None })
}
