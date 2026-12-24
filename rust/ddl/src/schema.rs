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

use crate::command::Command;
use crate::Ddl;
use crate::notices::Notices;
use crate::host::Queries;
use crate::index::Binding;
use parser::{Node, NodeKind};
use sql_error::{Diagnostic, SqlState};

pub(crate) fn create<'sql, Q>(
    runtime: &mut (impl Binding + Queries<'sql, Q>),
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    name: &str,
    optional: bool,
    elements: &'sql [Node],
    source: &'sql [u8],
    notices: &mut Notices,
) -> error::Result<()> {
    if let Some(first) = elements.first().filter(|_| optional) {
        return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
            "CREATE SCHEMA IF NOT EXISTS cannot include schema elements")
            .at_offset(first.span().start).into());
    }
    let mut ordered = Vec::with_capacity(elements.len());
    for node in elements {
        let target = node.schema_element_target().ok_or_else(sql_error::unsupported)?;
        if node.view_definition().is_some_and(|view| view.temporary) {
            return Err(Diagnostic::error(SqlState::INVALID_TABLE_DEFINITION,
                "cannot create temporary relation in non-temporary schema")
                .at_offset(target.table.span().start).into());
        }
        if let Some(other) = target.schema.filter(|s| s.as_text() != name.as_bytes()) {
            return Err(Diagnostic::error(SqlState::INVALID_SCHEMA_DEFINITION, format!(
                "CREATE specifies a schema ({}) different from the one being created ({name})",
                String::from_utf8_lossy(other.as_text()),
            )).at_offset(other.span().start).into());
        }
        let order = match node.kind() {
            NodeKind::CreateSequence => 0,
            NodeKind::CreateTable | NodeKind::CreatePartition => 1,
            NodeKind::CreateView => 2,
            NodeKind::CreateIndex => 3,
            NodeKind::CreateStatementTrigger => 4,
            _ => return Err(sql_error::unsupported()),
        };
        ordered.push((order, node));
    }
    match ddl.create_schema(name, false) {
        Err(e) if matches!(e.downcast_ref(), Some(catalog::Error::SchemaExists)) => {
            let message = format!(r#"schema "{name}" already exists"#);
            if !optional {
                return Err(Diagnostic::error(SqlState::DUPLICATE_SCHEMA, message).into());
            }
            notices.push((SqlState::DUPLICATE_SCHEMA, format!("{message}, skipping")));
            return Ok(());
        }
        other => other?,
    }
    ordered.sort_by_key(|(order, _)| *order);
    let mut references = Vec::new();
    for (_, node) in ordered {
        let command = crate::command::prepare(node, source, |node| runtime.query_source(node, source))?
            .ok_or_else(sql_error::unsupported)?;
        if matches!(&command, Command::CreateIndex(index) if index.concurrently) {
            return Err(Diagnostic::error(SqlState::ACTIVE_SQL_TRANSACTION,
                "CREATE INDEX CONCURRENTLY cannot run inside a transaction block").into());
        }
        if let Command::CreateTable(table) = command {
            let child = table.target;
            if child.schema == Some(b"pg_temp") {
                return Err(Diagnostic::error(SqlState::INVALID_TABLE_DEFINITION,
                    "cannot create temporary relation in non-temporary schema").into());
            }
            let mut keys = Vec::new();
            crate::table::create_table(runtime, ddl, table, notices, Some(&mut keys))?;
            if !keys.is_empty() {
                references.push((child, keys));
            }
        } else {
            runtime.nested(command, notices)?;
        }
    }
    // Both ends of a foreign key (including cycles) and all referenced
    // unique indexes now exist in this command's transaction.
    for (child, keys) in references {
        ddl.add_foreign_keys(ddl.lookup_name(child)?, keys)?;
    }
    Ok(())
}
