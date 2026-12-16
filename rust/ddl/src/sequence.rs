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

use super::{Ddl, DropBehavior};
use catalog::{Oid, TableName};
use catalog_types::column_history::SequenceOptions;

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(super) fn install_counter(
        &self,
        change: catalog::SequenceReplacement,
    ) -> error::Result<()> {
        self.storage.stage_roots(&[change.replacement])?;
        if let Some(value) = change.last_value {
            let initial = catalog_storage::SequencePosition {
                revision: std::num::NonZeroU64::MIN,
                value,
                called: true,
            };
            if !self.storage.update_sequence(change.replacement, initial)? {
                return Err(catalog::Error::InvalidCatalog.into());
            }
        }
        self.retire(&[change.previous])
    }

    pub fn change_sequence_privileges(
        &self, mut names: Vec<TableName<'_>>, grantees: &[&str],
        rights: sql_types::postgres::acl::Privileges, change: catalog::PrivilegeChange, explicit: bool,
    ) -> error::Result<()> {
        self.catalog.pin_roles(&self.storage)?;
        names.sort_unstable_by_key(|name| (name.schema, name.table));
        names.dedup_by_key(|name| (name.schema, name.table));
        self.execute(|catalog| {
            for name in names {
                catalog.change_sequence_privileges(name, grantees, rights, change, explicit)?;
            }
            Ok(())
        })
    }

    pub fn create_sequence(
        &self,
        name: TableName<'_>,
        ty: Oid,
        options: SequenceOptions,
        unlogged: bool,
    ) -> error::Result<Oid> {
        self.execute(|catalog| {
            catalog.require_vacant_table(name)?;
            let tablets = catalog.new_tablets(1)?;
            self.storage.stage_roots(&tablets)?;
            Ok(catalog.stage_sequence(name, tablets[0], ty, options, unlogged)?)
        })
    }

    pub fn create_serial_sequence(
        &self,
        table: TableName<'_>,
        column: &str,
        ty: Oid,
        options: SequenceOptions,
        unlogged: bool,
    ) -> error::Result<Oid> {
        let name = self.with_catalog(|catalog| Ok(catalog.sequence_name(table, column)?))?;
        self.create_sequence(
            TableName {
                schema: table.schema,
                table: &name,
            },
            ty,
            options,
            unlogged,
        )
    }

    pub fn alter_sequence_owner(
        &self,
        name: TableName<'_>,
        owner: Option<(TableName<'_>, &str)>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.alter_sequence_owner(name, owner)?))
    }

    pub fn own_sequences(&self, name: TableName<'_>, owners: &[(Oid, i64)]) -> error::Result<()> {
        if owners.is_empty() {
            return Ok(());
        }
        self.with_catalog(|catalog| Ok(catalog.own_sequences(name, owners)?))
    }

    pub fn drop_sequences(
        &self,
        names: Vec<TableName<'_>>,
        if_exists: bool,
        behavior: DropBehavior,
        path: catalog::SearchPath<'_>,
    ) -> error::Result<Vec<String>> {
        self.drop_relations(names, if_exists, behavior, path, |catalog, name| {
            catalog.lock_sequence_for_drop(name)
        })
    }
}
