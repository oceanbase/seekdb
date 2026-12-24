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

use crate::command::{Command, Operation};
use crate::Ddl;
use crate::notices::Notices;
use crate::host::Effects;
use crate::index::Binding;
use parser::{Node, NodeKind};
use sql_error::{Diagnostic, SqlState};

pub(crate) fn create<'sql>(
    runtime: &mut (impl Binding + Effects),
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
        let command = crate::command::lower(node, source)?
            .ok_or_else(sql_error::unsupported)?;
        if matches!(&command, Operation::CreateIndex(index) if index.concurrently) {
            return Err(Diagnostic::error(SqlState::ACTIVE_SQL_TRANSACTION,
                "CREATE INDEX CONCURRENTLY cannot run inside a transaction block").into());
        }
        if let Operation::CreateTable(table) = command {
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
            runtime.nested(Command(command), notices)?;
        }
    }
    // Both ends of a foreign key (including cycles) and all referenced
    // unique indexes now exist in this command's transaction.
    for (child, keys) in references {
        ddl.add_foreign_keys(ddl.lookup_name(child)?, keys)?;
    }
    Ok(())
}

pub(crate) fn drop(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    names: Vec<&str>,
    behavior: catalog::DropBehavior,
    if_exists: bool,
    notices: &mut Notices,
) -> error::Result<()> {
    let (missing, dropped) = ddl.drop_schemas(names, behavior, if_exists)?;
    for name in missing {
        crate::notices::missing_object("schema", name, SqlState::INVALID_SCHEMA_NAME, if_exists, notices)?;
    }
    crate::notices::report_dropped(dropped, notices);
    Ok(())
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(crate) fn transfer(&self, object: catalog::SchemaObject<'_>, schema: &str) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.transfer(object, schema)?))
    }

    fn create_schema(&self, name: &str, if_absent: bool) -> error::Result<()> {
        self.execute(|catalog| {
            catalog
                .create_schema(name, if_absent)
                .map_err(error::Error::from)
        })
    }

    pub(crate) fn change_schema_owner(&self, name: &str, owner: &str) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.change_schema_owner(name, owner)?))
    }

    pub(crate) fn rename_schema(&self, name: &str, dest: &str) -> error::Result<()> {
        self.execute(|catalog| {
            catalog
                .rename_schema(name, dest)
                .map_err(error::Error::from)
        })
    }

    fn drop_schemas<'a>(
        &self,
        mut names: Vec<&'a str>,
        behavior: catalog::DropBehavior,
        if_exists: bool,
    ) -> error::Result<(Vec<&'a str>, Vec<String>)> {
        let mut ordered = names.clone();
        ordered.sort_unstable();
        ordered.dedup();
        self.execute(|catalog| {
            let mut locked = std::collections::BTreeMap::new();
            let mut missing = std::collections::BTreeSet::new();
            for name in ordered {
                match catalog.lock_schema_for_drop(name) {
                    Err(catalog::Error::SchemaNotFound) => { missing.insert(name); }
                    value => { locked.insert(name, value?); }
                }
            }
            // Locks are acquired by name. Dependency traversal follows
            // the original target list, including for unsorted names.
            let roots = names.iter().filter_map(|name| locked.remove(name)).collect::<Vec<_>>();
            names.retain(|name| missing.contains(name));
            if let Some(name) = names.first().filter(|_| !if_exists) {
                return Err(catalog::Error::MissingSchema((*name).into()).into());
            }
            let dropped = self.delete_with_notices(&catalog, &roots, behavior, &mut [], self.path)?;
            Ok((names, dropped))
        })
    }
}
