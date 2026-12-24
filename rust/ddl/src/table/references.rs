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

use crate::Ddl;
use catalog::{ForeignKeySpec, TableName};

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(crate) fn add_foreign_key(
        &self,
        child: TableName<'_>,
        spec: ForeignKeySpec<'_>,
    ) -> error::Result<()> {
        self.execute(|edit| {
            let fk = edit.stage_foreign_key(child, &spec)?;
            if spec.state.validated() { self.validate_foreign_key(fk)?; }
            Ok(())
        })
    }

    pub(crate) fn validate_foreign_key(&self, fk: catalog::ForeignKey) -> error::Result<()> {
        self.validate_reference_rows(fk, false)
    }

    pub(crate) fn check_detach(&self, fk: &catalog::ForeignKey, partition: catalog::Oid) -> error::Result<()> {
        let snapshot = self.storage.view()?;
        let branch = self.catalog.foreign_branch(snapshot.as_ref(), fk, partition, true)?;
        self.validate_reference_rows(branch, true)
    }

    fn validate_reference_rows(&self, fk: catalog::ForeignKey, removing: bool) -> error::Result<()> {
        // Reopen after waiting for prior writers and under both relation locks.
        let snapshot = self.storage.view()?;
        let parent = self.catalog.validation_relation(&self.storage, snapshot.as_ref(), fk.parent)?;
        let child = self.catalog.validation_relation(&self.storage, snapshot.as_ref(), fk.child)?;
        let slots = fk.slots(&child, false)?;
        let probes = self.catalog.reference_probes(snapshot.as_ref(), &fk, &parent)?;
        let lookup = row_store::ReferenceLookup::open(probes,
            |tablet| self.storage.read(tablet))?;
        let mut authorized = false;
        for leaf in child.leaves() {
            let base = self.storage.read(leaf.leaf()?.base.tablet)?;
            let mut rows = row_store::scan(leaf.codec(), &base, None, None)?;
            let physical = leaf.leaf_slots(&slots)?;
            while let Some(row) = rows.advance()? {
                let values = physical.iter().map(|&i| row.values()[i].clone()).collect::<Vec<_>>();
                // DETACH must reject only existing references to this
                // subtree. Unrelated rows may predate a NOT VALID key.
                if removing {
                    if !values.iter().any(|v| v.is_null()) && lookup.contains(&values)? {
                        let disclose = self.catalog.resolver(snapshot.as_ref()).with_search_path(self.path)
                            .can_read_columns(fk.parent, &fk.referenced)?;
                        return Err(fk.removal_error(&child, &parent, values, disclose)?.into());
                    }
                    continue;
                }
                if !fk.needs_probe(&values, &leaf.schema_name, &leaf.name)? { continue; }
                if !authorized {
                    self.catalog.authorize_reference(snapshot.as_ref(), &fk, Some(self.actor))?;
                    authorized = true;
                }
                if !lookup.contains(&values)? {
                    let check = self.catalog.leaf_check(snapshot.as_ref(), &fk, leaf.oid())?;
                    return Err(check.missing_reference(leaf, &parent, &physical, values, true).into());
                }
            }
        }
        Ok(())
    }
}
