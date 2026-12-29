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

//! An index drop locks its heap using the authority of the named index.
//! Resolve and authorize every target before acquiring the first heap lock.
use super::*;
use catalog_storage::ObjectLockMode;
use std::collections::BTreeMap;

impl CatalogEdit<'_> {
    pub fn lock_indexes_for_drop(
        &self, names: &[TableName<'_>], concurrently: bool,
    ) -> Result<(Vec<ObjectAddress>, Vec<TableEdit>), Error> {
        let read = self.writer().read;
        let mut indexes = Vec::with_capacity(names.len());
        let mut heaps = BTreeMap::new();
        for &name in names {
            let (index, entry) = self.index_target(name)?;
            let heap = read.require::<Class>(entry.indrelid)?;
            let ns = read.require::<Namespace>(index.relnamespace)?;
            if !read.inherits(self.actor, ns.nspowner)? {
                self.require_owner(&index)?;
            }
            if heap.relnamespace != index.relnamespace || heap.oid < Oid(FIRST) {
                return Err(Error::InvalidCatalog);
            }
            // Temporary indexes have no other users to wait for.
            let wait = concurrently && index.relpersistence != "t";
            if wait && index.relkind == "I" {
                return Err(Error::ConcurrentPartitionIndexDrop(index.relname));
            }
            indexes.push(index);
            heaps.insert((name.schema, heap.relname.clone()), (heap, wait));
        }

        let mut edits = Vec::new();
        for ((schema, _), (heap, wait)) in heaps {
            if !matches!(heap.relkind.as_str(), "r" | "p") || (wait && heap.relkind != "r") {
                return Err(Error::WrongObjectType);
            }
            let mode = if wait {
                ObjectLockMode::ShareUpdateExclusive
            } else {
                ObjectLockMode::AccessExclusive
            };
            // The heap comes directly from pg_index, never a caller-supplied name.
            let locked = self.lock_relation_path(heap, mode)?;
            if locked.relkind == "p" {
                continue;
            }
            let edit = self.open_locked(locked, schema)?;
            if wait {
                let table = edit.table().oid;
                self.tx.wait_for_relation_holders(
                    self.catalog.db.relation_lock(table)?, ObjectLockMode::AccessExclusive,
                )?;
                // Publish the new tablet revision against writers, allowing readers.
                self.catalog.lock_relation(self.tx, table, ObjectLockMode::Exclusive, false)?;
            }
            edits.push(edit);
        }

        // A rename or constraint change can affect an index independently
        // of other indexes on the same heap. Check each root after all waits.
        let latest = self.tx.view()?;
        if latest.version() != self.snapshot.version() {
            let current = self.catalog.local(latest.as_ref());
            for index in &indexes {
                let root = ObjectAddress::relation(index.oid);
                if current.get::<Class>(index.oid)?.as_ref() != Some(index)
                    || current.get::<IndexEntry>(index.oid)? != read.get::<IndexEntry>(index.oid)?
                    || current.get::<Namespace>(index.relnamespace)? != read.get::<Namespace>(index.relnamespace)?
                    || current.incoming(root)? != read.incoming(root)?
                    || current.outgoing(root)? != read.outgoing(root)?
                {
                    return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
                }
            }
        }
        let roots = indexes.into_iter().map(|index| ObjectAddress::relation(index.oid)).collect();
        Ok((roots, edits))
    }
}
