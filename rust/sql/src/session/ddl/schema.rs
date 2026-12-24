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

use super::{Ddl, Notices, Session};
use crate::DdlStatement;
use parser::{Node, NodeKind};
use sql_error::{Diagnostic, SqlState};
use variables::{Key, SessionSettings};

impl Session {
    // Schema elements resolve unqualified references in the new namespace
    // first. Scope both the role and the path to this command, even on error.
    pub(super) fn enter_schema(&mut self, name: &str, owner: Option<&str>) -> error::Result<SessionSettings> {
        // CREATE is checked as the invoker before AUTHORIZATION switches
        // the identity for the schema and its contained statements.
        let actor = catalog::Oid(self.execution_settings().current_role());
        self.read_access()?.resolver()?.require_database(actor, sql_types::postgres::acl::Privileges::CREATE)?;
        let mut scoped = self.settings.clone();
        if let Some(owner) = owner {
            let (role, superuser) = self.read_access()?.resolver()?.role_identity(owner)?;
            if !self.read_access()?.resolver()?.has_role_id(actor, role, "SET")? {
                return Err(Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
                    format!(r#"must be able to SET ROLE "{owner}""#)).into());
            }
            scoped.set_identity(false, Some((role.0, owner.to_owned(), superuser)), false, false);
        }
        let name = if name.is_empty() { scoped.current_user() } else { name };
        let path = std::iter::once(name)
            .chain(scoped.search_path().iter().map(String::as_str))
            .map(|part| format!("\"{}\"", part.replace('"', "\"\"")))
            .collect::<Vec<_>>().join(", ");
        let value = scoped.parse(Key::SearchPath, &path)?;
        scoped.assign(Key::SearchPath, Some(value), false, false);
        Ok(std::mem::replace(&mut self.settings, scoped))
    }

    pub(super) fn create_schema(
        &self,
        ddl: &Ddl<'_>,
        name: &str,
        optional: bool,
        elements: &[Node],
        source: &[u8],
        notices: &mut Notices,
        pending: &mut crate::rows::DeferredChecks,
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
        let tx = ddl.storage().transaction();
        let notice = |message| self.function_notice(message);
        let mut references = Vec::new();
        for (_, node) in ordered {
            let command = ddl::command::prepare(node, source, |node| crate::QuerySource { node, source, settings: self.compile_settings() })?
                .ok_or_else(sql_error::unsupported)?;
            if matches!(&command, DdlStatement::CreateIndex(index) if index.concurrently) {
                return Err(Diagnostic::error(SqlState::ACTIVE_SQL_TRANSACTION,
                    "CREATE INDEX CONCURRENTLY cannot run inside a transaction block").into());
            }
            let context = self.ddl_context(tx)?.with_notice(&notice);
            if let DdlStatement::CreateTable(table) = command {
                let child = table.target;
                if child.schema == Some(b"pg_temp") {
                    return Err(Diagnostic::error(SqlState::INVALID_TABLE_DEFINITION,
                        "cannot create temporary relation in non-temporary schema").into());
                }
                let mut keys = Vec::new();
                self.create_table(&context, tx, table, notices, Some(&mut keys))?;
                if !keys.is_empty() {
                    references.push((child, keys));
                }
            } else {
                self.stage_utility(&context, command, notices, &mut None, pending, &[])?;
            }
        }
        // Both ends of a foreign key (including cycles) and all referenced
        // unique indexes now exist in this command's transaction.
        for (child, keys) in references {
            self.add_foreign_keys(ddl, self.lookup_name(tx, child)?, keys)?;
        }
        Ok(())
    }
}
