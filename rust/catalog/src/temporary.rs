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

//! Temporary relations use ordinary catalog rows. Only their owning
//! session searches this namespace, which is removed as a dependency root.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const PREFIX: &str = "pg_temp_";

pub struct TemporaryNamespace {
    name: String,
    accessed: AtomicBool,
}

impl Clone for TemporaryNamespace {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            accessed: AtomicBool::new(self.accessed.load(Ordering::Relaxed)),
        }
    }
}

impl Default for TemporaryNamespace {
    fn default() -> Self {
        // Startup discards orphan namespaces before accepting connections.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self::new(format!("{PREFIX}{}", NEXT.fetch_add(1, Ordering::Relaxed)))
    }
}

impl TemporaryNamespace {
    fn new(name: String) -> Self {
        Self { name, accessed: AtomicBool::new(false) }
    }

    // Access survives subtransaction rollback, but not a new top-level transaction.
    pub fn reset_access(&self) {
        self.accessed.store(false, Ordering::Relaxed);
    }

    pub fn record_access(&self) {
        self.accessed.store(true, Ordering::Relaxed);
    }

    pub fn was_accessed(&self) -> bool {
        self.accessed.load(Ordering::Relaxed)
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

pub(crate) fn temporary_schema(name: &str) -> bool {
    name.strip_prefix(PREFIX)
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()))
}

impl ClusterCatalog {
    pub fn temporary_namespaces(self, snapshot: &dyn catalog_storage::View) -> Result<Vec<(String, TemporaryNamespace)>> {
        let shared = self.shared(snapshot);
        let mut orphans = Vec::new();
        for db in shared.all::<Database>()? {
            let reader = shared.database(&db.datname)?;
            for ns in reader.all::<Namespace>()? {
                if temporary_schema(&ns.nspname) {
                    orphans.push((db.datname.clone(), TemporaryNamespace::new(ns.nspname)));
                }
            }
        }
        Ok(orphans)
    }
}
