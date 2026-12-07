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

//! Adapt session catalog and transaction handles to the SQL write pipeline.

use sql_binding::{QueryContext, StatementContext, WriteKind};
use sql_parser::Node;
use sql_types::CollationCoercibility;

use crate::native_catalog::{Access, Session, Table};
use crate::native_query::{binding_column, binding_error, BindingSnapshot, QueryError};
use crate::native_transaction::{storage::logical_type, ExecutionError, Statement};

pub(crate) struct MutationPlan {
    table: Table,
    access: Access,
    write: physical_plan::write::PhysicalWrite,
}

pub(crate) fn bind(session: &Session, sql: &[u8], node: &Node) -> Result<MutationPlan, QueryError> {
    let target = sql_binding::write_target(node).ok_or(QueryError::Unsupported)?;
    let access = match target.kind {
        WriteKind::Insert => Access::Insert,
        WriteKind::Update => Access::Update,
        WriteKind::Delete => Access::Delete,
    };
    let mut catalog = session.catalog()?;
    let source = &target.source;
    let table = catalog.resolve(
        source.database.map(Node::as_text),
        source.name.as_text(),
        access,
    )?;
    let mut columns = catalog.columns(&table)?;
    columns.sort_by_key(|column| (column.key_position == 0, column.key_position, column.id));
    let mut binding = columns
        .iter()
        .map(binding_column)
        .collect::<Result<Vec<_>, _>>()?;
    binding.sort_by_key(|column| column.id);
    let columns = columns
        .iter()
        .map(|column| {
            Some(sql_codegen::WriteColumn {
                id: column.id as u64,
                ty: logical_type(
                    column.data_type,
                    column.size,
                    CollationCoercibility::Implicit,
                )?,
                has_current_default: column.storage.has_current_default,
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(QueryError::Unsupported)?;
    let snapshot = BindingSnapshot {
        table: &table,
        columns: binding,
    };
    let context = StatementContext {
        query: QueryContext::for_session(table.names().0, false),
        safe_updates: false,
    };
    let write = target
        .bind(node, sql, context, &snapshot)
        .map_err(binding_error)?
        .ok_or(QueryError::Unsupported)?;
    let write = sql_codegen::generate_write(write, &columns)?;
    Ok(MutationPlan {
        table,
        access,
        write,
    })
}

impl MutationPlan {
    pub(crate) fn execute(
        self,
        statement: &mut Statement<'_, '_>,
    ) -> Result<(u64, u64), ExecutionError> {
        let storage = statement.prepare_storage(&self.table, self.access)?;
        let result = sql_executor::execute_write(
            self.write,
            &mut crate::native_transaction::writer::WriteStatement(statement),
            &storage,
        );
        statement.record_failure(result)
    }
}
