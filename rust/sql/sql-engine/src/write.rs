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

use binding::StatementContext;
use catalog_metadata::Table;
use executor::StatementWriter;
use physical_plan::write::{DuplicateAction, WriteOperation};

use crate::{CompiledQuery, ReadCatalog, catalog::Snapshot, statement::InsertSelectSource,
    StatementError, TableReference, WriteSource};

pub use binding::WriteKind;
pub use codegen::{ColumnDefault, WriteColumn};

pub struct WriteTable<T> {
    pub handle: T,
    pub catalog: Table,
    pub name: Vec<u8>,
    pub database: Vec<u8>,
    pub columns: Vec<WriteColumn>,
    pub primary_key: Option<u64>,
    pub fulltext: Vec<catalog_metadata::FulltextIndex>,
}

pub struct CompiledWrite<T> {
    pub table: T,
    pub kind: WriteKind,
    operation: WriteOperation,
    parameter_types: std::collections::BTreeMap<usize, sql_types::SqlType>,
    timeout_hint_us: Option<u64>,
    column_names: Vec<(u64, Vec<u8>)>,
}

pub struct CompiledInsertSelect<T, I> {
    pub table: T,
    select: CompiledQuery<T, I>,
    assignments: Vec<physical_plan::write::Assignment>,
    duplicate: DuplicateAction,
    duplicate_parameters: std::collections::BTreeMap<usize, sql_types::SqlType>,
}

pub fn prepare_insert_select<C: ReadCatalog>(
    database: &[u8], source: InsertSelectSource<'_>,
    target: WriteTable<C::Table>,
    parameters: bool,
    catalog: impl FnOnce() -> Result<C, C::Error>,
) -> Result<CompiledInsertSelect<C::Table, C::Index>, StatementError<C::Error>> {
    use catalog_metadata::{ColumnVisibility, name_matches};

    let visible = |column: &&catalog_metadata::Column| column.visibility == ColumnVisibility::Visible;
    let mut targets = Vec::new();
    if source.columns.is_empty() {
        targets.extend(target.catalog.columns.iter().filter(visible).map(|column| column.id));
    } else {
        for name in source.columns {
            let [name] = parser::name_parts(name) else {
                return Err(StatementError::UnknownColumn);
            };
            let column = target.catalog.columns.iter().filter(visible)
                .find(|column| name_matches(false, &column.name, name.as_text()))
                .ok_or(StatementError::UnknownColumn)?;
            if targets.contains(&column.id) {
                return Err(StatementError::InvalidArgument);
            }
            targets.push(column.id);
        }
    }
    let select = crate::prepare_select(database, source.query, parameters, catalog)?;
    if targets.len() != select.columns().len() {
        return Err(StatementError::InvalidArgument);
    }
    let statement = source.statement;
    let context = StatementContext {
        query: statement.settings.binding(&target.database, false),
        safe_updates: false,
    };
    let duplicate = binding::bind_insert_select_duplicate(
        statement.node, statement.source, context, &write_snapshot::<_, C::Error>(&target, parameters), source.replace,
    )?.ok_or(StatementError::Unsupported)?;
    let codegen::LoweredInsertSelect { assignments, duplicate, parameter_types: duplicate_parameters } =
        codegen::generate_insert_select(&target.columns, &targets, duplicate)?;
    Ok(CompiledInsertSelect { table: target.handle, select, assignments, duplicate, duplicate_parameters })
}

impl<T, I> CompiledInsertSelect<T, I> {
    pub fn parameter_types(&self, count: usize) -> Vec<Option<sql_types::SqlType>> {
        let mut types = self.select.parameter_types(count);
        for (&slot, &ty) in &self.duplicate_parameters {
            if let Some(target) = types.get_mut(slot) {
                *target = Some(ty);
            }
        }
        types
    }

    pub fn execute<R, W>(
        &self, reader: &R, writer: &mut W, storage: &W::Storage,
        parameters: &[row_data::Value], control: executor::ExecContext<'_>,
    ) -> Result<u64, W::Error>
    where
        W: executor::StatementWriter,
        R: executor::StatementReader<Table = T, Index = I, Error = W::Error>,
    {
        let mut rows = 0u64;
        let mut changed = 0u64;
        let eval = scalar::EvalContext { control: control.execution(), ..Default::default() };
        self.select.execute(parameters, reader, control, eval, |mut batches| {
            while let Some(batch) = batches.next_batch(std::num::NonZeroUsize::MIN)? {
                for row in batch {
                    control.check()?;
                    rows = rows.checked_add(1).ok_or(executor::MemoryLimit)?;
                    let affected = executor::insert_projected_row(
                        writer, storage, &self.assignments, &self.duplicate, &row, parameters, eval, rows,
                    )?;
                    changed = changed.checked_add(affected).ok_or(executor::MemoryLimit)?;
                }
            }
            Ok(())
        })?;
        Ok(changed)
    }
}

pub fn prepare_write<T, E>(
    statement: WriteSource<'_>, parameters: bool,
    resolve: impl FnOnce(TableReference<'_>, &WriteKind) -> Result<WriteTable<T>, StatementError<E>>,
) -> Result<CompiledWrite<T>, StatementError<E>> {
    let WriteSource { node, source, settings } = statement;
    let target = binding::write_target(node).ok_or(StatementError::Unsupported)?;
    let table = resolve((&target.source).into(), &target.kind)?;
    let context = StatementContext {
        query: settings.binding(&table.database, false),
        safe_updates: false,
    };
    let bound = target.bind(node, source, context, &write_snapshot::<_, E>(&table, parameters))?
        .ok_or(StatementError::Unsupported)?;
    let codegen::LoweredWrite { operation, parameter_types } = codegen::plan_write(bound, &table.columns, table.primary_key, &table.fulltext)?;
    Ok(CompiledWrite {
        table: table.handle,
        kind: target.kind,
        operation,
        parameter_types,
        timeout_hint_us: node.write_timeout_us(),
        column_names: table.catalog.columns.into_iter().map(|column| (column.id, column.name)).collect(),
    })
}

fn write_snapshot<T, E>(
    table: &WriteTable<T>, parameters: bool,
) -> Snapshot<impl FnMut(&catalog_metadata::TableName<'_>) -> Result<catalog_metadata::RelationLookup, E> + use<'_, T, E>> {
    Snapshot::new(move |name: &catalog_metadata::TableName<'_>| {
        let matches = catalog_metadata::name_matches(false, &table.database, name.database)
            && catalog_metadata::name_matches(false, &table.name, name.name);
        Ok(if matches {
            catalog_metadata::RelationLookup::Table(table.catalog.clone())
        } else {
            catalog_metadata::RelationLookup::Missing
        })
    }, parameters)
}

impl<T> CompiledWrite<T> {
    pub fn timeout_hint_us(&self) -> Option<u64> {
        self.timeout_hint_us
    }

    pub fn column_name(&self, id: u64) -> Option<&[u8]> {
        self.column_names.iter().find(|(column, _)| *column == id)
            .map(|(_, name)| name.as_slice())
    }

    pub fn parameter_types(&self, count: usize) -> Vec<Option<sql_types::SqlType>> {
        (0..count).map(|slot| self.parameter_types.get(&slot).copied()).collect()
    }

    pub fn execute<W: StatementWriter>(
        &self, writer: &mut W, storage: &W::Storage, parameters: &[row_data::Value],
        eval: scalar::EvalContext<'_>, control: executor::ExecContext<'_>,
    ) -> Result<(u64, u64), W::Error> {
        executor::execute_write(&self.operation, parameters, writer, storage, eval, control)
    }
}
