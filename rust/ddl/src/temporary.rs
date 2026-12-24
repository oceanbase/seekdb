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

//! Temporary namespace lifecycle and commit actions for its tables.
use super::{Ddl, DropBehavior};
use crate::host::Effects;
use catalog::{Oid, TableName, TemporaryNamespace};

/// A registration follows the table across renames. Only successful creations
/// can produce one. The session keeps it with the attempt's deferred work.
#[derive(Clone, Copy)]
pub struct OnCommit {
    table: Oid,
    action: Action,
}

#[derive(Clone, Copy)]
enum Action {
    DeleteRows,
    Drop,
}

impl OnCommit {
    pub(crate) fn register(effects: &mut impl Effects, created: Option<Oid>, action: parser::OnCommit) {
        let Some(table) = created else { return };
        let action = match action {
            parser::OnCommit::Default | parser::OnCommit::PreserveRows => return,
            parser::OnCommit::DeleteRows => Action::DeleteRows,
            parser::OnCommit::Drop => Action::Drop,
        };
        effects.on_commit(Self { table, action });
    }
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    /// Apply all actions against the pre-commit snapshot. The caller installs
    /// the surviving registrations only after a successful commit.
    pub fn apply_on_commit(
        &self,
        namespace: &TemporaryNamespace,
        snapshot: &dyn catalog_storage::View,
        actions: impl IntoIterator<Item = OnCommit>,
    ) -> error::Result<Vec<OnCommit>> {
        let resolver = self.catalog.resolver(snapshot);
        let mut keep = Vec::new();
        let mut truncate = Vec::new();
        let mut drop = Vec::new();
        for registration in actions {
            let storage_only = matches!(registration.action, Action::DeleteRows);
            let Some(name) = resolver.temporary_table_name(namespace, registration.table, storage_only)? else {
                continue;
            };
            match registration.action {
                Action::DeleteRows => {
                    keep.push(registration);
                    truncate.push(name);
                }
                Action::Drop => drop.push(name),
            }
        }

        let table = |name| TableName { schema: namespace.name(), table: name };
        // Act on each storage relation independently. An inherited child
        // or a partition can preserve its rows even if the parent does not.
        if !truncate.is_empty() {
            let names = truncate.iter().map(|name| (table(name.as_str()), true)).collect::<Vec<_>>();
            self.truncate_tables(&names, false, false, |_, _| Ok(())).map_err(commit_error)?;
        }
        if !drop.is_empty() {
            self.drop_tables(drop.iter().map(|name| table(name.as_str())).collect(), DropBehavior::Cascade)?;
        }
        Ok(keep)
    }

    pub fn ensure_temporary_namespace(&self, namespace: &TemporaryNamespace) -> error::Result<()> {
        self.execute(|edit| Ok(edit.ensure_temporary_namespace(namespace)?))
    }
}

/// DISCARD TEMP acts on this session's namespace even after SET ROLE.
pub fn discard_temporary_contents(
    catalog: catalog::DatabaseCatalog<'_>,
    storage: impl catalog_storage::SchemaChange,
    usage: &dyn crate::RelationUse,
    namespace: &TemporaryNamespace,
) -> error::Result<()> {
    let ddl = Ddl::maintenance(catalog, storage).with_relation_use(usage);
    ddl.execute(|edit| {
        if let Some(plan) = edit.temporary_contents(namespace)? {
            for (oid, name) in plan.dropped_tables()? {
                ddl.check_relation_use(oid, &name, "DROP TABLE")?;
            }
            ddl.apply_deletions(&edit, plan, &mut [])?;
        }
        Ok(())
    })
}

/// Drop the namespace itself at disconnect or during orphan cleanup.
pub fn discard_temporary(
    catalog: catalog::DatabaseCatalog<'_>,
    storage: impl catalog_storage::SchemaChange,
    namespace: &TemporaryNamespace,
) -> error::Result<()> {
    let ddl = Ddl::maintenance(catalog, storage);
    ddl.execute(|edit| {
        let root = match edit.lock_temporary_root(namespace) {
            Ok(root) => root,
            // Namespace creation can itself have been rolled back.
            Err(catalog::Error::SchemaNotFound) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        ddl.delete_objects(&edit, &[root], DropBehavior::Cascade, &mut [])
    })
}

fn commit_error(error: error::Error) -> error::Error {
    let Some(catalog::Error::TruncateReferenced { referencing, referenced }) = error.find::<catalog::Error>() else {
        return error;
    };
    let mut report = sql_error::Diagnostic::error(
        sql_error::SqlState::FEATURE_NOT_SUPPORTED,
        "unsupported ON COMMIT and foreign key combination",
    );
    report.detail = Some(format!(
        r#"Table "{referencing}" references "{referenced}", but they do not have the same ON COMMIT setting."#,
    ));
    report.into()
}
