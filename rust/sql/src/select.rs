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

use catalog_metadata::Table;
use executor::{ExecContext, QueryBatches, StatementReader};
use binding::bound::{BoundColumnRef, BoundExpr, BoundTable, CatalogColumnId};
use catalog_metadata::{FulltextIndex};
use codegen::{ ColumnOrigin, ColumnOrigins, PlanCatalog, ScanTable};
use executor::plan::{PrimaryKeySelection, PhysicalNode, PhysicalPlan, PrimaryScan, Projection, ScanAccess};
use types::ColumnDesc;
use values::ScalarValue;
use types::LogicalType;
use std::collections::BTreeMap;
use std::fmt::Write;

use crate::{catalog::Snapshot, QuerySource, TableReference};

/// Schema lookup and explicit authorization against one statement catalog.
pub trait ReadCatalog {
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
pub struct ReadTable<T> {
    pub handle: T,
    pub database: Vec<u8>,
    pub name: Vec<u8>,
    pub columns: Table,
    pub slots: Vec<u64>,
    pub primary_key: Option<u64>,
    pub ordinary_columns: bool,
    pub fulltext_columns: bool,
}

impl<M> ReadTable<M> {
    fn authorize<C: ReadCatalog<Metadata = M>>(self, catalog: &mut C) -> error::Result<ReadTable<C::Table>> {
        let Self { handle, database, name, columns, slots, primary_key, ordinary_columns, fulltext_columns } = self;
        Ok(ReadTable {
            handle: catalog.authorize_select(handle)?, database, name, columns, slots, primary_key,
            ordinary_columns, fulltext_columns,
        })
    }
}

#[derive(Clone)]
pub struct SelectColumn {
    pub descriptor: ColumnDesc,
    pub computed: bool,
    pub primary_key: bool,
    pub database: Vec<u8>,
    pub table: Vec<u8>,
    pub original_table: Vec<u8>,
    pub name: Vec<u8>,
    pub original_name: Vec<u8>,
}

pub struct CompiledQuery<T, I> {
    plan: PhysicalPlan<T, I>,
    parameter_types: BTreeMap<usize, LogicalType>,
    columns: Vec<SelectColumn>,
    timeout_hint_us: Option<u64>,
}

pub struct SelectExplanation<'a, T> {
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

    pub fn parameter_types(&self, count: usize) -> Vec<Option<LogicalType>> {
        (0..count).map(|slot| self.parameter_types.get(&slot).cloned()).collect()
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
        executor::execute(&self.plan, parameters, reader, control, eval, consume)
    }
}

fn scan_explanation<'a, I>(
    access: &'a ScanAccess<I>, index_name: impl FnOnce(&'a I) -> &'a [u8],
) -> (&'static [u8], Option<&'a [u8]>) {
    match access {
        ScanAccess::Fulltext(search) => (b"FULLTEXT INDEX SEARCH", Some(&search.index_name)),
        ScanAccess::Ann(search) => (b"HNSW INDEX SEARCH", Some(&search.index_name)),
        ScanAccess::Table(PrimaryScan::Partitioned(_)) => (b"PARALLEL TABLE SCAN", None),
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

/// Admit the SQL clauses implemented by the native read pipeline.
/// Compile a SELECT against catalog metadata and the caller's SELECT privileges.
pub fn prepare_select<C: ReadCatalog>(
    database: &[u8], query: QuerySource<'_>, parameters: bool,
    catalog: impl FnOnce() -> error::Result<C>,
) -> error::Result<CompiledQuery<C::Table, C::Index>> {
    let QuerySource { node, source: sql, settings } = query;
    let query = node.as_query().ok_or_else(sql_error::unsupported)?;
    let (parallel, timeout_hint_us) = binding::native_read_options(query).ok_or_else(sql_error::unsupported)?;
    let context = settings.binding(database, parallel);
    let mut catalog = catalog()?;
    let mut tables = Vec::new();
    let bound = {
        let snapshot = Snapshot::new(|name: &catalog_metadata::TableName<'_>| {
            let table = catalog.lookup_table(TableReference {
                database: (!name.database.is_empty()).then_some(name.database), name: name.name,
            })?;
            let schema = table.columns.clone();
            tables.push(table);
            Ok::<_, error::Error>(catalog_metadata::RelationLookup::Table(schema))
        }, parameters);
        binding::bind_native_read(node, sql, context, &snapshot)
    };
    // Check privilege even when binding rejected a column on a table it resolved.
    let tables = tables.into_iter().map(|table| table.authorize(&mut catalog))
        .collect::<Result<Vec<_>, _>>()?;
    let mut bound = bound?
        .ok_or_else(sql_error::unsupported)?;
    rewrite::query(&mut bound);
    let logical = optimizer::optimize(bound)?;
    let mut storage = StorageCatalog { catalog: &mut catalog, tables };
    let (physical, origins) = codegen::generate(logical, &mut storage, parallel)?;
    if !storage.tables.is_empty() { return Err(sql_error::unsupported()); }
    let mut plan = make_plan(physical, origins)?;
    plan.timeout_hint_us = timeout_hint_us;
    Ok(plan)
}

struct StorageCatalog<'a, C: ReadCatalog> {
    catalog: &'a mut C,
    tables: Vec<ReadTable<C::Table>>,
}

impl<C: ReadCatalog> PlanCatalog for StorageCatalog<'_, C> {
    type Table = C::Table;
    type Index = C::Index;
    type Error = error::Error;

    fn take_table(&mut self, source: &BoundTable<'_>) -> error::Result<ScanTable<C::Table>> {
        let index = self.tables.iter().position(|t| t.columns.id == source.id && t.columns.version == source.version)
            .ok_or_else(sql_error::unsupported)?;
        let table = self.tables.remove(index);
        Ok(ScanTable {
            handle: table.handle, slots: table.slots, ordinary: table.ordinary_columns,
            fulltext: table.fulltext_columns,
            origin: ColumnOrigin {
                database: table.database, table: table.name, primary_key: table.primary_key,
                alias: source.alias.unwrap_or(&source.name).to_vec(),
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
    codegen::LoweredQuery {
        plan,
        parameter_types,
        output_columns,
    }: codegen::LoweredQuery<'_, T, I>,
    origins: ColumnOrigins,
) -> error::Result<CompiledQuery<T, I>> {
    let columns = output_columns
        .into_iter()
        .enumerate()
        .map(|(slot, item)| {
            let descriptor = plan
                .output
                .column(slot)
                .ok_or_else(sql_error::unsupported)?;
            let ColumnOrigin {
                database,
                alias,
                table,
                primary_key,
            } = origins
                .get(item.source_relation())
                .cloned()
                .unwrap_or_default();
            let catalog_id = match &item.expression {
                BoundExpr::Column(BoundColumnRef::Column(column)) => column.catalog_id(),
                _ => None,
            };
            Ok(SelectColumn {
                descriptor: descriptor.clone(),
                computed: !matches!(
                    item.expression,
                    BoundExpr::Column(_) | BoundExpr::OutputColumn { .. }
                ),
                primary_key: catalog_id.is_some() && catalog_id == primary_key.map(CatalogColumnId),
                database,
                table: alias,
                original_table: table,
                name: item.display_name.into_owned(),
                original_name: item
                    .original_name
                    .map_or_else(Vec::new, |name| name.into_owned()),
            })
        })
        .collect::<error::Result<_>>()?;
    Ok(CompiledQuery {
        plan,
        parameter_types,
        columns,
        timeout_hint_us: None,
    })
}
