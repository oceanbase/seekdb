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
use catalog_types::Table;
use executor::StatementWriter;
use sql_types::SqlType;

use crate::{catalog::Snapshot, TableReference, WriteSource};

pub use binding::WriteKind;
pub use codegen::{ColumnDefault, WriteColumn};

pub(crate) struct WriteTable<T> {
    pub handle: T,
    pub catalog: Table,
    pub name: Vec<u8>,
    pub columns: Vec<WriteColumn>,
}

pub(crate) struct CompiledWrite<T, I> {
    pub table: T,
    pub kind: WriteKind,
    input: WriteInput<T, I>,
}

enum WriteInput<T, I> {
    Direct(codegen::LoweredWrite),
    Query {
        source: Box<crate::CompiledQuery<T, I>>,
        assignments: Vec<executor::plan::write::Assignment>,
    },
}

pub fn prepare_write<'sql, T, I>(
    resolver: ::catalog::Resolver<'_, '_>,
    statement: WriteSource<'sql>, parameters: crate::catalog::Parameters<'_>,
    resolve: impl FnOnce(TableReference<'_>, &WriteKind) -> error::Result<WriteTable<T>>,
    read: impl FnOnce(crate::QuerySource<'sql>, &[binding::WriteColumn]) -> error::Result<crate::CompiledQuery<T, I>>,
) -> error::Result<CompiledWrite<T, I>> {
    let WriteSource { node, source, settings } = statement;
    let target = binding::write_target(node).ok_or_else(sql_error::unsupported)?;
    let table = resolve((&target.source).into(), &target.kind)?;
    let context = StatementContext {
        query: settings.binding(&table.catalog.schema, false),
        safe_updates: false,
    };
    let snapshot = Snapshot::new(|name: &catalog_types::TableName<'_>| {
        let matches = catalog_types::name_matches(true, &table.catalog.schema, name.schema)
            && catalog_types::name_matches(true, &table.name, name.name);
        Ok::<_, error::Error>(if matches {
            binding::catalog::RelationLookup::Table(table.catalog.clone())
        } else {
            binding::catalog::RelationLookup::Missing
        })
    }, parameters, resolver);
    if let Some(query) = node.insert_select() {
        let insert = target.bind_insert_select(node, source, context, &snapshot)?;
        let plan = read(crate::QuerySource { node: query, source, settings }, &insert.columns)?;
        let outputs = plan.columns().iter().map(|column| column.descriptor.clone()).collect::<Vec<_>>();
        let assignments = insert.bind_outputs(&snapshot, &outputs)?;
        let assignments = codegen::plan_insert_select(assignments, &table.columns)?;
        return Ok(CompiledWrite {
            table: table.handle,
            kind: target.kind,
            input: WriteInput::Query { source: Box::new(plan), assignments },
        });
    }
    let bound = target.bind(node, source, context, &snapshot)?.ok_or_else(sql_error::unsupported)?;
    // Binding preserves assignment order. PostgreSQL rejects a second
    // assignment to the same column once the full statement is resolved.
    if let query::BoundWrite::Update { assignments, .. } = &bound {
        let mut seen = std::collections::HashSet::new();
        for assignment in assignments {
            let id = assignment.column.0;
            if !seen.insert(id) {
                let column = table.catalog.columns.iter().find(|c| c.id == id)
                    .ok_or_else(sql_error::invalid_row)?;
                let name = String::from_utf8_lossy(&column.name);
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::SYNTAX_ERROR,
                    format!("multiple assignments to same column \"{name}\""),
                ).into());
            }
        }
    }
    Ok(CompiledWrite {
        table: table.handle,
        kind: target.kind,
        input: WriteInput::Direct(codegen::plan_write(bound, &table.columns)?),
    })
}

impl<T, I> CompiledWrite<T, I> {
    pub fn parameter_types(&self, count: usize) -> Vec<Option<SqlType>> {
        match &self.input {
            WriteInput::Direct(plan) => (0..count).map(|slot| plan.parameter_types.get(&slot).cloned()).collect(),
            WriteInput::Query { source, .. } => source.parameter_types(count),
        }
    }

    pub fn execute<W: StatementWriter>(
        &self, reader: &impl executor::StatementReader<Table = T, Index = I, Error = W::Error>,
        writer: &mut W, storage: &W::Storage, parameters: &[values::ScalarValue],
        eval: scalar::EvalContext<'_>, control: executor::ExecContext<'_>,
    ) -> Result<u64, W::Error> {
        match &self.input {
            WriteInput::Direct(plan) => executor::execute_write(&plan.operation, parameters, writer, storage, eval, control)
                .map(|(_, changed)| changed),
            WriteInput::Query { source, assignments } => {
                let mut count = 0;
                source.execute(parameters, reader, control, eval, |batches| {
                    count += executor::insert_from_query(writer, storage, assignments, batches, eval, control)?;
                    Ok(())
                })?;
                Ok(count)
            }
        }
    }
}
