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

use binding::{catalog::CatalogSnapshot, ParameterFacts, QueryContext, StatementContext};
use executor::StatementWriter;
use parser::{query::NamedTable, Node};
use physical_plan::write::PhysicalWrite;

use crate::QueryError;

pub use binding::WriteKind;
pub use codegen::{ColumnDefault, WriteColumn};

pub struct WriteTable<T, C> {
    pub handle: T,
    pub catalog: C,
    pub database: Vec<u8>,
    pub columns: Vec<WriteColumn>,
}

pub struct MutationPlan<T> {
    pub table: T,
    pub kind: WriteKind,
    write: PhysicalWrite,
}

pub fn prepare_write<T, C>(
    node: &Node, source: &[u8],
    resolve: impl FnOnce(&NamedTable<'_>, &WriteKind) -> Result<WriteTable<T, C>, QueryError<C::Error>>,
) -> Result<MutationPlan<T>, QueryError<C::Error>>
where
    C: CatalogSnapshot + ParameterFacts,
{
    let target = binding::write_target(node).ok_or(QueryError::Unsupported)?;
    let table = resolve(&target.source, &target.kind)?;
    let context = StatementContext {
        query: QueryContext::for_session(&table.database, false),
        safe_updates: false,
    };
    let bound = target.bind(node, source, context, &table.catalog)?.ok_or(QueryError::Unsupported)?;
    let write = codegen::generate_write(bound, &table.columns)?;
    Ok(MutationPlan { table: table.handle, kind: target.kind, write })
}

impl<T> MutationPlan<T> {
    pub fn execute<W: StatementWriter>(
        self, writer: &mut W, storage: &W::Storage,
    ) -> Result<(u64, u64), W::Error> {
        executor::execute_write(self.write, writer, storage)
    }
}
