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

//! Replace table storage with independent choices about triggers and sequence restart.
use crate::{host::Effects, notices::Notices, Ddl};
use catalog::{TableChange, TableName};
use parser::{Node, TableMutationSyntax, TableNameSyntax};

pub(crate) struct Truncate<'sql> {
    tables: Vec<(TableNameSyntax<'sql>, bool)>,
    restart: bool,
    cascade: bool,
}

impl<'sql> Truncate<'sql> {
    pub(crate) fn parse(node: &'sql Node) -> error::Result<Self> {
        let Some(TableMutationSyntax::Truncate { tables, restart, cascade }) = node.table_mutation() else {
            return Err(sql_error::unsupported());
        };
        Ok(Self { tables, restart, cascade })
    }

    pub(crate) fn execute(
        self,
        ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
        runtime: &mut impl Effects,
        notices: &mut Notices,
    ) -> error::Result<()> {
        let names = self.tables.into_iter()
            .map(|(table, only)| ddl.lookup_name(table.into()).map(|name| (name, only)))
            .collect::<error::Result<Vec<_>>>()?;
        let cascaded = ddl.truncate_tables(&names, self.restart, self.cascade, |oid, before| {
            runtime.fire_truncate(oid, before)
        })?;
        for name in cascaded {
            notices.push((
                sql_error::SqlState::SUCCESSFUL_COMPLETION,
                format!(r#"truncate cascades to table "{name}""#),
            ));
        }
        Ok(())
    }
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(crate) fn truncate_table<'n>(&self, name: impl Into<TableName<'n>>) -> error::Result<()> {
        self.truncate_tables(&[(name.into(), false)], false, false, |_, _| Ok(())).map(drop)
    }

    pub(crate) fn truncate_tables(
        &self,
        names: &[(TableName<'_>, bool)],
        restart: bool,
        cascade: bool,
        mut fire: impl FnMut(catalog::Oid, bool) -> error::Result<()>,
    ) -> error::Result<Vec<String>> {
        self.execute(|catalog| {
            let mut targets = catalog.truncate_targets(names, restart, cascade)?;
            for edit in &targets.tables {
                self.check_relation_use(edit.columns().oid(), edit.columns().name(), "TRUNCATE")?;
            }
            for &oid in &targets.triggers {
                fire(oid, true)?;
            }
            catalog.restart_truncated_sequences(&mut targets)?;
            for mut edit in targets.tables {
                let table = edit.table();
                let old = table.tablets().collect::<Vec<_>>();
                self.retire(&old)?;
                let new = self.stage_table_roots(&catalog, table.schema(), table.indexes.len())?;
                edit.replace_tablets(&new)?;
                catalog.stage_table(edit, TableChange::Truncate)?;
            }
            for oid in targets.triggers {
                fire(oid, false)?;
            }
            Ok(targets.cascaded)
        })
    }
}

/// Startup owns the recovery transaction. Reset each relation without firing user triggers.
pub fn reset_unlogged(
    catalog: catalog::DatabaseCatalog<'_>,
    storage: impl catalog_storage::SchemaChange,
    schema: &str,
    relation: catalog::UnloggedRelation,
) -> error::Result<()> {
    let ddl = Ddl::maintenance(catalog, storage);
    match relation {
        catalog::UnloggedRelation::Table(table) => ddl.truncate_table(TableName { schema, table: &table }),
        catalog::UnloggedRelation::Sequence(table) => ddl.execute(|catalog| {
            Ok(catalog.reset_unlogged_sequence(TableName { schema, table: &table })?)
        }),
    }
}
