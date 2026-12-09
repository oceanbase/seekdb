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

use binding::{QueryContext, StatementContext};
use catalog_metadata::Table;
use executor::StatementWriter;
use physical_plan::write::PhysicalWrite;

use crate::{catalog::Snapshot, QueryError, TableReference, WriteSource};

pub use binding::WriteKind;
pub use planner::{ColumnDefault, WriteColumn};

pub struct WriteTable<T> {
    pub handle: T,
    pub catalog: Table,
    pub name: Vec<u8>,
    pub database: Vec<u8>,
    pub columns: Vec<WriteColumn>,
}

pub struct MutationPlan<T> {
    pub table: T,
    pub kind: WriteKind,
    write: PhysicalWrite,
}

pub fn prepare_write<T, E>(
    statement: WriteSource<'_>, parameters: bool,
    resolve: impl FnOnce(TableReference<'_>, &WriteKind) -> Result<WriteTable<T>, QueryError<E>>,
) -> Result<MutationPlan<T>, QueryError<E>> {
    let WriteSource { node, source } = statement;
    let target = binding::write_target(node).ok_or(QueryError::Unsupported)?;
    let table = resolve((&target.source).into(), &target.kind)?;
    let context = StatementContext {
        query: QueryContext::for_session(&table.database, false),
        safe_updates: false,
    };
    let snapshot = Snapshot::<_, E>::new(std::iter::once((
        table.database.as_slice(), table.name.as_slice(), &table.catalog,
    )), parameters);
    let bound = target.bind(node, source, context, &snapshot)?.ok_or(QueryError::Unsupported)?;
    let write = planner::plan_write(bound, &table.columns)?;
    Ok(MutationPlan { table: table.handle, kind: target.kind, write })
}

impl<T> MutationPlan<T> {
    pub fn parameter_types(&self, count: usize) -> Vec<Option<sql_types::SqlType>> {
        (0..count).map(|slot| self.write.parameter_types.get(&slot).copied()).collect()
    }

    pub fn execute<W: StatementWriter>(
        &self, writer: &mut W, storage: &W::Storage, parameters: &[row_data::Value],
    ) -> Result<(u64, u64), W::Error> {
        executor::execute_write(&self.write, parameters, writer, storage)
    }
}
