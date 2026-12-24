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

//! Relation drops resolve the whole batch before locking any target.
use super::{Ddl, DropBehavior};
use catalog::{CatalogEdit, ObjectAddress, TableName};
use catalog_storage::SchemaChange;
use parser::{Node, NodeKind, TableMutationSyntax, TableNameSyntax};
use sql_error::{Diagnostic, SqlState};
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
enum Kind {
    Table,
    View,
    MaterializedView,
    Sequence,
    Index { concurrently: bool },
}

pub struct DropRelations<'sql> {
    kind: Kind,
    targets: &'sql [Node],
    if_exists: bool,
    behavior: DropBehavior,
}

impl<'sql> DropRelations<'sql> {
    pub fn parse(node: &'sql Node) -> error::Result<Option<Self>> {
        let (kind, targets, if_exists) = match node.kind() {
            NodeKind::DropNamedIndex | NodeKind::DropSequence => {
                let (targets, optional) = node.drop_targets().ok_or_else(sql_error::unsupported)?;
                let kind = if node.kind() == NodeKind::DropNamedIndex {
                    Kind::Index { concurrently: node.drop_index_concurrently() }
                } else {
                    Kind::Sequence
                };
                (kind, targets, optional)
            }
            NodeKind::DropTable | NodeKind::DropView | NodeKind::DropMaterializedView => {
                let Some(TableMutationSyntax::Drop { relations, view, if_exists }) = node.table_mutation() else {
                    return Err(sql_error::unsupported());
                };
                let kind = if node.kind() == NodeKind::DropMaterializedView {
                    Kind::MaterializedView
                } else if view {
                    Kind::View
                } else if node.drop_foreign_table() {
                    return Err(sql_error::unsupported());
                } else {
                    Kind::Table
                };
                (kind, relations, if_exists)
            }
            _ => return Ok(None),
        };
        let behavior = if node.drop_cascade() { DropBehavior::Cascade } else { DropBehavior::Restrict };
        Ok(Some(Self { kind, targets, if_exists, behavior }))
    }

    pub fn tag(&self) -> &'static str {
        match self.kind {
            Kind::Table => "DROP TABLE",
            Kind::View => "DROP VIEW",
            Kind::MaterializedView => "DROP MATERIALIZED VIEW",
            Kind::Sequence => "DROP SEQUENCE",
            Kind::Index { .. } => "DROP INDEX",
        }
    }

    pub fn read_only_tag(&self) -> Option<&'static str> {
        matches!(self.kind, Kind::Table).then(|| self.tag())
    }

    pub fn check_transaction_block(&self, active: bool) -> error::Result<()> {
        if active && matches!(self.kind, Kind::Index { concurrently: true }) {
            return Err(Diagnostic::error(SqlState::ACTIVE_SQL_TRANSACTION,
                "DROP INDEX CONCURRENTLY cannot run inside a transaction block").into());
        }
        Ok(())
    }

    pub fn execute<S: SchemaChange>(
        &self, ddl: &Ddl<'_, S>, mut notice: impl FnMut(String),
    ) -> error::Result<Vec<String>> {
        if let Kind::Index { concurrently: true } = self.kind {
            if self.targets.len() != 1 {
                return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                    "DROP INDEX CONCURRENTLY does not support dropping multiple objects").into());
            }
            if matches!(self.behavior, DropBehavior::Cascade) {
                return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                    "DROP INDEX CONCURRENTLY does not support CASCADE").into());
            }
        }
        ddl.execute(|catalog| {
            let resolver = catalog.resolver();
            let mut names = Vec::with_capacity(self.targets.len());
            // Preserve input order for errors and notices, including repeated misses.
            for target in self.targets {
                let syntax = TableNameSyntax::from_relation(target);
                let text = |node: &'sql Node| std::str::from_utf8(node.as_text()).map_err(|_| sql_error::syntax());
                let name = TableName {
                    schema: syntax.schema.map(text).transpose()?.unwrap_or(""),
                    table: text(syntax.table)?,
                };
                if let Some(resolved) = resolver.relation(name)? {
                    names.push(resolved.name());
                    continue;
                }
                let (object, label, state) = if !name.schema.is_empty() && resolver.namespace_oid(name.schema)?.is_none() {
                    ("schema", name.schema, SqlState::INVALID_SCHEMA_NAME)
                } else {
                    match self.kind {
                        Kind::Table => ("table", name.table, SqlState::UNDEFINED_TABLE),
                        Kind::View => ("view", name.table, SqlState::UNDEFINED_TABLE),
                        Kind::MaterializedView => ("materialized view", name.table, SqlState::UNDEFINED_TABLE),
                        Kind::Sequence => ("sequence", name.table, SqlState::UNDEFINED_TABLE),
                        Kind::Index { .. } => ("index", name.table, SqlState::UNDEFINED_OBJECT),
                    }
                };
                let message = format!(r#"{object} "{label}" does not exist"#);
                if !self.if_exists {
                    return Err(Diagnostic::error(state, message).into());
                }
                notice(format!("{message}, skipping"));
            }
            ddl.stage_drop(&catalog, names, self.kind, self.behavior)
        })
    }
}

impl<S: SchemaChange> Ddl<'_, S> {
    pub fn drop_table<'n>(&self, name: impl Into<TableName<'n>>) -> error::Result<()> {
        self.drop_tables(vec![name.into()], DropBehavior::Restrict)
    }

    /// Transaction-end cleanup already has qualified names.
    pub fn drop_tables(&self, names: Vec<TableName<'_>>, behavior: DropBehavior) -> error::Result<()> {
        self.execute(|catalog| self.stage_drop(&catalog, names, Kind::Table, behavior)).map(drop)
    }

    fn stage_drop(
        &self, catalog: &CatalogEdit<'_>, mut names: Vec<TableName<'_>>, kind: Kind, behavior: DropBehavior,
    ) -> error::Result<Vec<String>> {
        names.sort_unstable_by_key(|name| (name.schema, name.table));
        names.dedup_by_key(|name| (name.schema, name.table));
        let mut locked = Vec::new();
        let roots = match kind {
            Kind::Index { concurrently } => {
                self.stage_index_drop(catalog, names, concurrently, behavior)?;
                return Ok(Vec::new());
            }
            Kind::Table => {
                let mut roots = Vec::with_capacity(names.len());
                for name in names {
                    let id = if let Some(root) = catalog.lock_partition_tree(name)? {
                        root
                    } else {
                        let edit = catalog.table(name)?;
                        let id = edit.table().oid;
                        locked.push(edit);
                        id
                    };
                    self.check_relation_use(id, name.table, "DROP TABLE")?;
                    roots.push(ObjectAddress::relation(id));
                }
                roots
            }
            Kind::Sequence => names.into_iter().map(|n| catalog.lock_sequence_for_drop(n)).collect::<Result<_, _>>()?,
            Kind::View => names.into_iter().map(|n| catalog.lock_view_for_drop(n)).collect::<Result<_, _>>()?,
            Kind::MaterializedView => names.into_iter().map(|n| catalog.lock_materialized_view_for_drop(n)).collect::<Result<_, _>>()?,
        };
        self.delete_with_notices(catalog, &roots, behavior, &mut locked, self.path)
    }

    fn stage_index_drop(
        &self, catalog: &CatalogEdit<'_>, names: Vec<TableName<'_>>, concurrently: bool, behavior: DropBehavior,
    ) -> error::Result<()> {
        let mut owners = BTreeSet::new();
        let mut roots = Vec::new();
        for name in names {
            let (owner, address) = catalog.index_for_drop(name)?;
            if concurrently && catalog.concurrent_index_drop(address)? {
                let edit = catalog.lock_concurrent_index_drop(
                    TableName { schema: name.schema, table: &owner }, address,
                )?;
                return self.remove_indexes(catalog, vec![edit], &[address], behavior);
            }
            owners.insert((name.schema, owner));
            roots.push(address);
        }
        let mut edits = Vec::new();
        for (schema, table) in owners {
            let owner = TableName { schema, table: &table };
            if catalog.lock_partition_tree(owner)?.is_none() {
                edits.push(catalog.lock_index_owner(owner, catalog_storage::ObjectLockMode::AccessExclusive)?);
            }
        }
        self.remove_indexes(catalog, edits, &roots, behavior)
    }
}
