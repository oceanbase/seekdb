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
use executor::{ExecContext, StatementReader};
pub use executor::QueryBatches;
use bound_statement::{BoundColumnRef, BoundExpr, BoundTable, CatalogColumnId};
use catalog_metadata::{AnnIndex, FulltextIndex};
use codegen::{ColumnOrigin, ColumnOrigins, PlanCatalog, ScanTable};
use physical_plan::{FulltextOutput, FulltextSearch, PrimaryKeySelection, PhysicalNode, PhysicalPlan, PrimaryScan, Projection, ScanAccess};
use row_data::{ColumnDesc, Value};
use sql_types::SqlType;
use std::{cell::RefCell, collections::BTreeMap};
use std::fmt::Write;

use crate::{catalog::Snapshot, StatementError, QuerySource, TableReference};

/// Schema lookup and explicit authorization against one statement catalog.
pub trait ReadCatalog {
    type Metadata;
    type Table: Clone;
    type Index;
    type Error;

    fn lookup_table(&mut self, source: TableReference<'_>) -> Result<ReadTable<Self::Metadata>, StatementError<Self::Error>>;
    fn authorize_select(&mut self, metadata: Self::Metadata) -> Result<Self::Table, Self::Error>;
    fn require_base_storage(&mut self, table: &Self::Table) -> Result<(), Self::Error>;
    fn partition_ids(&self, _table: &Self::Metadata, _name: &[u8]) -> Option<Vec<u64>> {
        None
    }
    fn select_partitions(&mut self, _table: &mut Self::Table, _ids: &[u64]) -> Result<(), StatementError<Self::Error>> {
        Err(StatementError::Unsupported)
    }
    fn fulltext_indexes(&mut self, table: &Self::Table) -> Result<Vec<FulltextIndex>, Self::Error>;
    fn find_index<V>(
        &mut self, table: &Self::Table, primary: u64,
        allowed: impl Fn(&[u8]) -> bool,
        match_column: impl FnMut(u64) -> Option<V>,
    ) -> Result<Option<(Self::Index, V)>, Self::Error>;
}

/// Resolved table and the snapshot offered to the binder.
pub struct ReadTable<T> {
    pub handle: T,
    pub database: Vec<u8>,
    pub name: Vec<u8>,
    pub columns: Table,
    pub slots: Vec<u64>,
    pub primary_key: Option<u64>,
    pub ann_indexes: Vec<AnnIndex>,
    pub ordinary_columns: bool,
    pub fulltext_columns: bool,
}

impl<M> ReadTable<M> {
    fn authorize<C: ReadCatalog<Metadata = M>>(self, catalog: &mut C) -> Result<ReadTable<C::Table>, C::Error> {
        let Self { handle, database, name, columns, slots, primary_key, ann_indexes, ordinary_columns, fulltext_columns } = self;
        Ok(ReadTable {
            handle: catalog.authorize_select(handle)?, database, name, columns, slots, primary_key,
            ann_indexes, ordinary_columns, fulltext_columns,
        })
    }
}

#[derive(Clone)]
pub struct SelectColumn {
    pub descriptor: ColumnDesc,
    pub display_length: Option<u32>,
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
    parameter_types: BTreeMap<usize, SqlType>,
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

    pub fn parameter_types(&self, count: usize) -> Vec<Option<SqlType>> {
        (0..count).map(|slot| self.parameter_types.get(&slot).copied()).collect()
    }

    pub fn explain<'a>(
        &'a self, index_name: impl FnOnce(&'a I) -> &'a [u8],
    ) -> Option<SelectExplanation<'a, T>> {
        let (table, access) = self.scan()?;
        let (access, key) = scan_explanation(access, index_name);
        Some(SelectExplanation { table, access, key })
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
        &'a self, table_name: impl Fn(&'a T) -> &'a [u8], index_name: impl Fn(&'a T, &'a I) -> &'a [u8],
    ) -> String {
        let mut description = String::new();
        describe_node(&mut description, &self.plan.root, 0, &table_name, &index_name).unwrap();
        description
    }

    pub fn execute<R>(
        &self, parameters: &[Value], reader: &R, control: ExecContext<'_>,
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
    table_name: &impl Fn(&'a T) -> &'a [u8], index_name: &impl Fn(&'a T, &'a I) -> &'a [u8],
) -> std::fmt::Result {
    let name = |bytes| String::from_utf8_lossy(bytes);
    write!(description, "{:indent$}", "")?;
    match node {
        PhysicalNode::OneRow => write!(description, "One row"),
        PhysicalNode::Values { rows } => write!(description, "Values ({} rows)", rows.len()),
        PhysicalNode::ScalarSubquery { .. } => write!(description, "Scalar subquery"),
        PhysicalNode::Scan { table, access } => {
            let (label, key) = scan_explanation(access, |index| index_name(table, index));
            write!(description, "{} on {}", name(label), name(table_name(table)))?;
            if let Some(key) = key {
                write!(description, " using {}", name(key))?;
            }
            if let ScanAccess::Fulltext(FulltextSearch { output: FulltextOutput::TopK(rows), .. }) = access {
                write!(description, " (Top {rows} by relevance)")?;
            }
            Ok(())
        }
        PhysicalNode::Filter { predicates, .. } => write!(description, "Filter {predicates:?}"),
        PhysicalNode::FulltextLookup { searches, .. } => {
            write!(description, "Fulltext score lookup")?;
            for search in searches {
                write!(description, " using {}", name(&search.search.index_name))?;
            }
            Ok(())
        }
        PhysicalNode::Projection { expressions: Projection::Expressions { expressions, .. }, .. } =>
            write!(description, "Projection {expressions:?}"),
        PhysicalNode::Projection { expressions: Projection::Prefix, output, .. } =>
            write!(description, "Projection (first {} columns)", output.len()),
        PhysicalNode::Sort { keys, .. } => write!(description, "Sort {keys:?}"),
        PhysicalNode::Distinct { keys, .. } => write!(description, "Distinct {keys:?}"),
        PhysicalNode::Aggregate { keys, expressions, .. } => write!(description, "Aggregate {expressions:?} by {keys:?}"),
        PhysicalNode::RowNumber { partition, output, .. } => write!(description, "Row number into slot {} by {partition:?}", output.0),
        PhysicalNode::Limit { limit, .. } => {
            write!(description, "Limit {}", limit.count)?;
            if limit.offset != 0 {
                write!(description, " Offset {}", limit.offset)?;
            }
            Ok(())
        },
        PhysicalNode::IndexNestedLoopJoin(join) => {
            writeln!(description, "Index nested loop join (outer slot {})", join.outer_slot.0)?;
            describe_node(description, &join.outer, indent + 2, table_name, index_name)?;
            write!(description, "\n{:width$}INDEX PROBE on {} using {}", "", name(table_name(&join.inner.table)),
                name(index_name(&join.inner.table, &join.inner.index)), width = indent + 2)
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
    catalog: impl FnOnce() -> Result<C, C::Error>,
) -> Result<CompiledQuery<C::Table, C::Index>, StatementError<C::Error>> {
    let QuerySource { node, source: sql, settings } = query;
    let query = node.as_query().ok_or(StatementError::Unsupported)?;
    let (parallel, timeout_hint_us) = binding::native_read_options(query).ok_or(StatementError::Unsupported)?;
    let context = settings.binding(database, parallel);
    let mut catalog = catalog().map_err(StatementError::Catalog)?;
    let mut tables = Vec::new();
    let bound = {
        let catalog = RefCell::new(&mut catalog);
        let tables = RefCell::new(&mut tables);
        let snapshot = Snapshot::with_partitions(
            |name: &catalog_metadata::TableName<'_>| {
                let table = catalog.borrow_mut().lookup_table(TableReference {
                    database: (!name.database.is_empty()).then_some(name.database), name: name.name,
                })?;
                let schema = table.columns.clone();
                tables.borrow_mut().push(table);
                Ok(catalog_metadata::RelationLookup::Table(schema))
            },
            |id: u64, name: &[u8]| {
                let tables = tables.borrow();
                let table = tables.iter().find(|table| table.columns.id == id)?;
                catalog.borrow().partition_ids(&table.handle, name)
            },
            parameters,
        );
        binding::bind_native_read(node, sql, context, &snapshot)
    };
    // Check privilege even when binding rejected a column on a table it resolved.
    let tables = tables.into_iter().map(|table| table.authorize(&mut catalog))
        .collect::<Result<Vec<_>, _>>().map_err(StatementError::Catalog)?;
    let mut bound = bound.map_err(|err| StatementError::binding_error(err, |error| error))?
        .ok_or(StatementError::Unsupported)?;
    rewrite::query(&mut bound);
    let logical = optimizer::optimize(bound)?;
    let mut storage = StorageCatalog { catalog: &mut catalog, tables };
    let (physical, origins) = codegen::generate(logical, &mut storage, parallel)?;
    if !storage.tables.is_empty() { return Err(StatementError::Unsupported); }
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
    type Error = StatementError<C::Error>;

    fn take_table(&mut self, source: &BoundTable<'_>) -> Result<ScanTable<C::Table>, Self::Error> {
        let index = self.tables.iter().position(|t| t.columns.id == source.id && t.columns.version == source.version)
            .ok_or(StatementError::Unsupported)?;
        let mut table = self.tables.remove(index);
        if let Some(partitions) = &source.partitions {
            self.catalog.select_partitions(&mut table.handle, &partitions.ids)?;
        }
        Ok(ScanTable {
            handle: table.handle, slots: table.slots, ordinary: table.ordinary_columns,
            fulltext: table.fulltext_columns, ann_indexes: table.ann_indexes,
            origin: ColumnOrigin {
                database: table.database, table: table.name, primary_key: table.primary_key,
                alias: source.alias.unwrap_or(&source.name).to_vec(),
            },
        })
    }

    fn require_base(&mut self, table: &C::Table) -> Result<(), Self::Error> {
        self.catalog.require_base_storage(table).map_err(StatementError::Catalog)
    }

    fn fulltext(&mut self, table: &C::Table) -> Result<Vec<FulltextIndex>, Self::Error> {
        self.catalog.fulltext_indexes(table).map_err(StatementError::Catalog)
    }

    fn index<V>(&mut self, table: &C::Table, primary: u64, allowed: impl Fn(&[u8]) -> bool,
        key: impl FnMut(u64) -> Option<V>) -> Result<Option<(C::Index, V)>, Self::Error> {
        self.catalog.find_index(table, primary, allowed, key).map_err(StatementError::Catalog)
    }
}

fn make_plan<T, I, E>(
    codegen::LoweredQuery { plan, parameter_types, output_columns }: codegen::LoweredQuery<'_, T, I>,
    origins: ColumnOrigins,
) -> Result<CompiledQuery<T, I>, StatementError<E>> {
    let columns = output_columns.into_iter().enumerate().map(|(slot, item)| {
        let descriptor = plan.output.column(slot).ok_or(StatementError::<E>::Unsupported)?;
        let ColumnOrigin { database, alias, table, primary_key } =
            origins.get(item.source_relation()).cloned().unwrap_or_default();
        let catalog_id = match item.expression {
            BoundExpr::Column(BoundColumnRef::Column(column)) => column.catalog_id(),
            _ => None,
        };
        let display_length = match &item.expression {
            BoundExpr::Predicate(_) | BoundExpr::UnixTimestamp { decimal: None, .. } => {
                item.expression.scalar_type().and_then(|ty| u32::try_from(ty.precision).ok())
            }
            _ => None,
        };
        Ok(SelectColumn {
            descriptor: *descriptor,
            display_length,
            computed: !matches!(item.expression, BoundExpr::Column(_) | BoundExpr::OutputColumn { .. }),
            primary_key: catalog_id.is_some() && catalog_id == primary_key.map(CatalogColumnId),
            database,
            table: alias,
            original_table: table,
            name: item.display_name.into_owned(),
            original_name: item.original_name.map_or_else(Vec::new, |name| name.into_owned()),
        })
    }).collect::<Result<_, StatementError<E>>>()?;
    Ok(CompiledQuery { plan, parameter_types, columns, timeout_hint_us: None })
}
