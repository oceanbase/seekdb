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
use physical_plan::write::WriteOperation;

use crate::{catalog::Snapshot, StatementError, TableReference, WriteSource};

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
    let snapshot = Snapshot::new(|name: &catalog_metadata::TableName<'_>| {
        let matches = catalog_metadata::name_matches(false, &table.database, name.database)
            && catalog_metadata::name_matches(false, &table.name, name.name);
        Ok::<_, E>(if matches {
            catalog_metadata::RelationLookup::Table(table.catalog.clone())
        } else {
            catalog_metadata::RelationLookup::Missing
        })
    }, parameters);
    let bound = target.bind(node, source, context, &snapshot)?.ok_or(StatementError::Unsupported)?;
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
