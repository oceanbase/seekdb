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
use executor::plan::write::WriteOperation;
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

pub(crate) struct CompiledWrite<T> {
    pub table: T,
    pub kind: WriteKind,
    operation: WriteOperation,
    procedure_labels: Option<crate::catalog::ProcedureLabels>,
    parameter_types: std::collections::BTreeMap<usize, SqlType>,
}

pub fn prepare_write<T>(
    resolver: ::catalog::Resolver<'_, '_>,
    statement: WriteSource<'_>, parameters: crate::catalog::Parameters<'_>,
    resolve: impl FnOnce(TableReference<'_>, &WriteKind) -> error::Result<WriteTable<T>>,
) -> error::Result<CompiledWrite<T>> {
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
            catalog_types::RelationLookup::Table(table.catalog.clone())
        } else {
            catalog_types::RelationLookup::Missing
        })
    }, parameters, Some(resolver));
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
    let codegen::LoweredWrite { operation, parameter_types } = codegen::plan_write(bound, &table.columns)?;
    Ok(CompiledWrite {
        table: table.handle,
        kind: target.kind,
        operation,
        procedure_labels: snapshot.needs_procedure_labels.get()
            .then(|| crate::catalog::ProcedureLabels::load(resolver)).transpose()?,
        parameter_types,
    })
}

impl<T> CompiledWrite<T> {
    pub fn parameter_types(&self, count: usize) -> Vec<Option<SqlType>> {
        (0..count).map(|slot| self.parameter_types.get(&slot).cloned()).collect()
    }

    pub fn execute<W: StatementWriter>(
        &self, writer: &mut W, storage: &W::Storage, parameters: &[values::ScalarValue],
        eval: scalar::EvalContext<'_>, control: executor::ExecContext<'_>,
    ) -> Result<(u64, u64), W::Error> {
        let eval = scalar::EvalContext {
            procedure_labels: self.procedure_labels.as_ref().map(|labels| labels as _),
            ..eval
        };
        executor::execute_write(&self.operation, parameters, writer, storage, eval, control)
    }
}
