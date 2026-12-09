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

use catalog_metadata::{name_matches, Table};
use executor::{ReadControl, StatementReader};
pub use executor::QueryBatches;
use bound_statement::{BoundColumnRef, BoundExpr, BoundQuery, BoundRelation, CatalogColumnId, RelationId, Source};
use catalog_metadata::{AnnIndex, FulltextIndex};
use planner::{IndexPolicy, TableIndexes};
use parser::{query::{index_hint_kind, index_hint_names, NamedTable}, IndexHintKind, JoinKind, Node};
use physical_plan::{PrimaryKeySelection, PhysicalNode, PrimaryScan, Projection, ScanAccess};
use row_data::{ColumnDesc, RowLayout, Value};
use sql_types::SqlType;
use std::collections::BTreeMap;
use std::fmt::Write;

use crate::{catalog::Snapshot, StatementError, QuerySource, TableReference};

/// Access to tables and indexes authorized for this statement.
pub trait ReadCatalog {
    type Table;
    type Index;
    type Error;

    fn resolve(&mut self, source: TableReference<'_>) -> Result<ReadTable<Self::Table>, StatementError<Self::Error>>;
    fn require_base_storage(&mut self, table: &Self::Table) -> Result<(), Self::Error>;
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

struct Input<T> {
    table: ReadTable<T>,
    alias: Vec<u8>,
}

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
    plan: PhysicalNode<T, I>,
    layout: RowLayout,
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
        let mut node = &self.plan;
        while let Some(input) = node.unary_input() {
            node = input;
        }
        let PhysicalNode::Scan { table, access } = node else { return None };
        let (access, key) = scan_explanation(access, index_name);
        Some(SelectExplanation { table, access, key })
    }

    pub fn explain_extended<'a>(
        &'a self, table_name: impl Fn(&'a T) -> &'a [u8], index_name: impl Fn(&'a I) -> &'a [u8],
    ) -> String {
        let mut description = String::new();
        describe_node(&mut description, &self.plan, 0, &table_name, &index_name).unwrap();
        description
    }

    pub fn execute<R>(
        &self, parameters: &[Value], reader: &R, control: ReadControl<'_>,
        eval: scalar::EvalContext<'_>,
        consume: impl FnMut(QueryBatches<'_, R::Error>) -> Result<(), R::Error>,
    ) -> Result<(), R::Error>
    where
        R: StatementReader<Table = T, Index = I>,
    {
        executor::execute(&self.plan, &self.layout, parameters, reader, control, eval, consume)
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
        PhysicalNode::Projection { expressions: Projection::Expressions { expressions, .. }, .. } =>
            write!(description, "Projection {expressions:?}"),
        PhysicalNode::Projection { expressions: Projection::Prefix, output, .. } =>
            write!(description, "Projection (first {} columns)", output.len()),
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
fn native_read_options(query: parser::query::Query<'_>) -> Option<(bool, Option<u64>)> {
    let mut parallel = false;
    let mut timeout = None;
    for hint in query.hints() {
        if !parallel && hint.explicit_parallel_hint_degree() == Some(2) {
            parallel = true;
        } else if hint.kind() == parser::NodeKind::QueryTimeout && timeout.is_none() {
            timeout = Some(hint.positive_timeout_us()?);
        } else {
            return None;
        }
    }
    let limit = match query.limit() {
        None => None,
        Some(limit) if limit.offset.is_none() => Some(limit.count.literal()
            .filter(|value| matches!(value.kind, parser::LiteralKind::Integer | parser::LiteralKind::Unsigned))?
            .integer),
        _ => return None,
    };
    if query.is_approximate() && (parallel || !limit.is_some_and(|count| count <= u64::from(u32::MAX))) {
        return None;
    }
    Some((parallel, timeout))
}

/// Bind and plan a SELECT against the caller's authorized catalog.
pub fn prepare_select<C: ReadCatalog>(
    database: &[u8], query: QuerySource<'_>, parameters: bool,
    catalog: impl FnOnce() -> Result<C, C::Error>,
) -> Result<CompiledQuery<C::Table, C::Index>, StatementError<C::Error>> {
    let QuerySource { node, source: sql, settings } = query;
    let query = node.as_query().ok_or(StatementError::Unsupported)?;
    let (parallel, timeout_hint_us) = native_read_options(query).ok_or(StatementError::Unsupported)?;
    let context = settings.binding(database, parallel);
    let mut catalog = catalog().map_err(StatementError::Catalog)?;
    let mut inputs = Vec::new();
    let mut index_hints = &[][..];
    match query.sources() {
        [] if !parallel => {}
        [source] => {
            if let Some(join) = source.as_joined_table() {
                if parallel || !matches!(join.kind, JoinKind::Inner | JoinKind::Straight) {
                    return Err(StatementError::Unsupported);
                }
                for node in [join.left, join.right] {
                    let source = node.as_named_query_table().filter(|s| s.index_hints.is_empty())
                        .ok_or(StatementError::Unsupported)?;
                    let input = resolve(&mut catalog, &source)?;
                    if input.table.primary_key.is_none() || !input.table.ordinary_columns {
                        return Err(StatementError::Unsupported);
                    }
                    inputs.push(input);
                }
            } else if let Some(source) = source.as_named_query_table() {
                let with = node.with_clause();
                let common_table = source.database.is_none() && with.definitions()
                    .any(|cte| binding::table_name_matches(cte.name.as_text(), source.name.as_text(), context));
                if common_table {
                    if parallel || with.is_recursive() {
                        return Err(StatementError::Unsupported);
                    }
                } else {
                    index_hints = source.index_hints;
                    inputs.push(resolve(&mut catalog, &source)?);
                }
            } else if parallel || source.as_derived_table().is_none() {
                return Err(StatementError::Unsupported);
            }
        }
        _ => return Err(StatementError::Unsupported),
    }

    let snapshot = Snapshot::<_, C::Error>::new(inputs.iter().map(|input| {
        let table = &input.table;
        (table.database.as_slice(), table.name.as_slice(), &table.columns)
    }), parameters);
    let bound = binding::bind_native_read(node, sql, context, &snapshot)?
        .ok_or(StatementError::Unsupported)?;
    let mut plan = match bound.sources.single_root() {
        Some(Source::Table(_)) if inputs.is_empty() => {
            let (alias, name) = match bound.relations.as_slice() {
                [BoundRelation::CommonTable { name, alias, .. }] => (alias.unwrap_or(name), *name),
                [BoundRelation::Derived { alias, .. }] => (alias.as_ref(), alias.as_ref()),
                _ => return Err(StatementError::Unsupported),
            };
            let origin = ColumnOrigin { database: Vec::new(), alias: alias.to_vec(), table: name.to_vec(), primary_key: None };
            make_plan(planner::plan_inline::<_, _, StatementError<C::Error>>(bound)?, |relation| {
                (relation == Some(RelationId(0))).then_some(&origin)
            })
        }
        Some(Source::Table(_)) => {
            let [input] = inputs.try_into().map_err(|_| StatementError::Unsupported)?;
            plan_table(&mut catalog, input, index_hints, bound, parallel)
        }
        Some(Source::Join { .. }) => {
            let pair: [Input<C::Table>; 2] = inputs.try_into().map_err(|_| StatementError::Unsupported)?;
            for input in &pair {
                catalog.require_base_storage(&input.table.handle).map_err(StatementError::Catalog)?;
            }
            plan_join(&mut catalog, pair, bound)
        }
        None if inputs.is_empty() => make_plan(planner::plan_singleton::<_, _, StatementError<C::Error>>(bound)?, |_| None),
        None => Err(StatementError::Unsupported),
    }?;
    plan.timeout_hint_us = timeout_hint_us;
    Ok(plan)
}

fn resolve<C: ReadCatalog>(
    catalog: &mut C, source: &NamedTable<'_>,
) -> Result<Input<C::Table>, StatementError<C::Error>> {
    if source.snapshot.is_some() || source.sampling.is_some() || !source.partitions.is_empty() {
        return Err(StatementError::Unsupported);
    }
    let table = catalog.resolve(source.into())?;
    let alias = source.alias.unwrap_or(source.name).as_text().to_vec();
    Ok(Input { table, alias })
}

struct AuthorizedIndexes<'a, C: ReadCatalog, F> {
    catalog: &'a mut C,
    ann_indexes: Vec<AnnIndex>,
    ordinary_columns: bool,
    fulltext_columns: bool,
    allowed: F,
}

impl<C: ReadCatalog, F: Fn(&[u8]) -> bool> TableIndexes for AuthorizedIndexes<'_, C, F> {
    type Table = C::Table;
    type Storage = C::Index;
    type Error = StatementError<C::Error>;

    fn ann(&mut self) -> Result<Vec<AnnIndex>, Self::Error> {
        Ok(std::mem::take(&mut self.ann_indexes))
    }

    fn fulltext(&mut self, table: &Self::Table) -> Result<Vec<FulltextIndex>, Self::Error> {
        if !self.fulltext_columns {
            return Err(StatementError::Unsupported);
        }
        self.catalog.fulltext_indexes(table).map_err(StatementError::Catalog)
    }

    fn ordinary(&mut self, table: &Self::Table) -> Result<(), Self::Error> {
        if !self.ordinary_columns {
            return Err(StatementError::Unsupported);
        }
        self.catalog.require_base_storage(table).map_err(StatementError::Catalog)
    }

    fn secondary(
        &mut self, table: &Self::Table, primary: u64, match_column: impl FnMut(u64) -> Option<Value>,
    ) -> Result<Option<(Self::Storage, Value)>, Self::Error> {
        self.catalog.find_index(table, primary, &self.allowed, match_column).map_err(StatementError::Catalog)
    }
}

fn plan_table<C: ReadCatalog>(
    catalog: &mut C, input: Input<C::Table>, index_hints: &[Node], bound: BoundQuery<'_>, parallel: bool,
) -> Result<CompiledQuery<C::Table, C::Index>, StatementError<C::Error>> {
    let Input { table, alias } = input;
    let hint = match index_hints {
        [] => None,
        [hint] => Some((index_hint_kind(hint), index_hint_names(hint))),
        _ => return Err(StatementError::Unsupported),
    };
    let allowed = |name: &[u8]| {
        hint.is_none_or(|(kind, names)| {
            let listed = names.iter().any(|candidate| name_matches(false, candidate.as_text(), name));
            if kind == IndexHintKind::Ignore { !listed } else { listed }
        })
    };
    let policy = match hint {
        None => IndexPolicy::Automatic,
        Some((IndexHintKind::Force, _)) => IndexPolicy::ForceIndex,
        _ if allowed(b"PRIMARY") => IndexPolicy::AllowPrimary,
        _ => IndexPolicy::ExcludePrimary,
    };
    let generated = planner::plan_table(
        bound, (table.handle, &table.slots), table.primary_key, policy, parallel, &mut AuthorizedIndexes {
            catalog, ann_indexes: table.ann_indexes, ordinary_columns: table.ordinary_columns,
            fulltext_columns: table.fulltext_columns, allowed,
        },
    )?;
    let origin = ColumnOrigin { database: table.database, alias, table: table.name, primary_key: table.primary_key };
    make_plan(generated, |_| Some(&origin))
}

fn plan_join<C: ReadCatalog>(
    catalog: &mut C, [outer, inner]: [Input<C::Table>; 2], bound: BoundQuery<'_>,
) -> Result<CompiledQuery<C::Table, C::Index>, StatementError<C::Error>> {
    let origins = [
        ColumnOrigin {
            database: outer.table.database, alias: outer.alias, table: outer.table.name,
            primary_key: outer.table.primary_key,
        },
        ColumnOrigin {
            database: inner.table.database, alias: inner.alias, table: inner.table.name,
            primary_key: inner.table.primary_key,
        },
    ];
    let generated = planner::plan_join(
        bound,
        [(outer.table.handle, &outer.table.slots), (inner.table.handle, &inner.table.slots)],
        inner.table.primary_key.ok_or(StatementError::Unsupported)?,
        |table, primary, column| {
            catalog.find_index(table, primary, |_| true, |key| (key == column).then_some(()))
                .map(|found| found.map(|(index, ())| index))
                .map_err(StatementError::Catalog)
        },
    )?;
    make_plan(generated, |relation| relation.and_then(|RelationId(id)| origins.get(id)))
}

#[derive(Clone, Default)]
struct ColumnOrigin {
    database: Vec<u8>,
    alias: Vec<u8>,
    table: Vec<u8>,
    primary_key: Option<u64>,
}

fn make_plan<'a, T, I, E>(
    planner::LoweredQuery { plan, layout, parameter_types, output_columns }: planner::LoweredQuery<'_, T, I>,
    origin: impl Fn(Option<RelationId>) -> Option<&'a ColumnOrigin>,
) -> Result<CompiledQuery<T, I>, StatementError<E>> {
    let columns = output_columns.into_iter().enumerate().map(|(slot, item)| {
        let descriptor = layout.column(slot).ok_or(StatementError::<E>::Unsupported)?;
        let ColumnOrigin { database, alias, table, primary_key } =
            origin(item.source_relation()).cloned().unwrap_or_default();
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
    Ok(CompiledQuery { plan, layout, parameter_types, columns, timeout_hint_us: None })
}
