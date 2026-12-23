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

//! Cleanup shares the transactional schema deletion path, including
//! dependent row types, indexes, sequences, partition trees and tablets.
use super::{Ddl, DropBehavior};
use catalog::TemporaryNamespace;

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub fn ensure_temporary_namespace(&self, namespace: &TemporaryNamespace) -> error::Result<()> {
        self.execute(|edit| Ok(edit.ensure_temporary_namespace(namespace)?))
    }

    pub fn discard_temporary_contents(&self, namespace: &TemporaryNamespace) -> error::Result<()> {
        self.execute(|edit| {
            if let Some(plan) = edit.temporary_contents(namespace)? {
                for (oid, name) in plan.dropped_tables()? {
                    self.check_relation_use(oid, &name, "DROP TABLE")?;
                }
                self.apply_deletions(&edit, plan, &mut [])?;
            }
            Ok(())
        })
    }

    pub fn discard_temporary(&self, namespace: &TemporaryNamespace) -> error::Result<()> {
        self.execute(|edit| {
            let root = match edit.lock_temporary_root(namespace) {
                Ok(root) => root,
                // Namespace creation can itself have been rolled back.
                Err(catalog::Error::SchemaNotFound) => return Ok(()),
                Err(e) => return Err(e.into()),
            };
            self.delete_objects(&edit, &[root], DropBehavior::Cascade, &mut [])
        })
    }
}
