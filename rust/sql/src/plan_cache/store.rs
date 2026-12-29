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

//! Session-local LRU. Entries never own live relation bindings.
//! A hit must resolve and lock its table on the executing snapshot.

use super::PlanUsage;
use crate::{rows::Access, select::ReadPlan, CompileSettings, PreparedMetadata};
use std::{collections::VecDeque, sync::{Arc, Weak}};

// Bound the number and shape of retained plans. An unused session allocates nothing.
const MAX_PLANS: usize = 16;

#[derive(Default)]
pub(crate) struct PlanCache {
    entries: VecDeque<Entry>,
    scope: Option<Box<Scope>>,
}

// All entries use the same settings. Keep one lazy copy per session.
struct Scope {
    generation: u64,
    role: u32,
    path: Vec<String>,
    settings: CompileSettings,
}

pub(super) enum Key {
    // Metadata clones share one usage identity. A cached plan must not keep
    // the statement alive, or be inherited by the next use of its name.
    Statement { owner: Weak<PlanUsage>, sql: Box<[u8]>, cost: Option<f64> },
    Literal { prefix: Box<[u8]>, suffix: Box<[u8]>, max: u64 },
}

struct Entry {
    key: Key,
    schema: Option<Arc<str>>,
    table: String,
    plan: Arc<ReadPlan>,
}

impl PlanCache {
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn keys(&self, settings: CompileSettings) -> Option<impl Iterator<Item = &Key>> {
        if self.scope.as_ref()?.settings != settings { return None; }
        Some(self.entries.iter().rev().map(|entry| &entry.key))
    }

    pub(crate) fn forget(&mut self, metadata: &PreparedMetadata) {
        self.entries.retain(|entry| !matches!(&entry.key, Key::Statement { owner, .. }
            if owner.as_ptr() == Arc::as_ptr(&metadata.usage)));
        if self.entries.is_empty() { self.clear(); }
    }

    pub(super) fn current(&mut self, access: &Access<'_>, settings: CompileSettings) -> bool {
        // Changes to functions and operators need not change the table version.
        // Never publish or import bindings from private or old snapshots.
        let Some(generation) = access.snapshot.catalog_generation() else { return false };
        let Some((_, session)) = access.settings else { return false };
        if !access.bindings.borrow().is_empty() { return false; }
        let role = session.current_role();
        let path = session.search_path();
        if !self.scope.as_ref().is_some_and(|scope| scope.generation == generation
            && scope.role == role && scope.path == path && scope.settings == settings)
        {
            self.entries.clear();
            self.scope = Some(Box::new(Scope { generation, role, path: path.to_vec(), settings }));
        }
        true
    }

    pub(super) fn insert(&mut self, key: Key, table: &catalog::Relation, qualified: bool, plan: ReadPlan) -> Arc<ReadPlan> {
        self.entries.retain(|entry| match (&entry.key, &key) {
            (Key::Statement { owner, .. }, Key::Statement { owner: new, .. }) =>
                owner.strong_count() != 0 && !Weak::ptr_eq(owner, new),
            (Key::Statement { owner, .. }, _) => owner.strong_count() != 0,
            _ => true,
        });
        if self.entries.len() == MAX_PLANS {
            self.entries.pop_front();
        }
        let plan = Arc::new(plan);
        let schema = qualified.then(|| table.schema_name.clone());
        self.entries.push_back(Entry { key, schema, table: table.name.clone(), plan: plan.clone() });
        plan
    }

    pub(super) fn lookup(&mut self, access: &Access<'_>,
        matches: impl Fn(&Key, &ReadPlan) -> bool) -> error::Result<Option<Arc<ReadPlan>>>
    {
        let Some(index) = self.entries.iter().rposition(|e| matches(&e.key, &e.plan)) else { return Ok(None) };
        let entry = &self.entries[index];
        if let Some((id, _)) = entry.plan.template_scan() {
            // Resolve the name under today's search path, permissions and locks.
            let table = access.cached_table(catalog::TableName { schema: entry.schema.as_deref().unwrap_or(""), table: &entry.table })?;
            if let Some(table) = table.filter(|t| !t.has_descendants() && id.version == t.version()) {
                access.bind(table);
                let plan = entry.plan.clone();
                // A hot statement should survive a stream of one-off queries.
                if index + 1 != self.entries.len() {
                    if let Some(hit) = self.entries.remove(index) { self.entries.push_back(hit); }
                }
                return Ok(Some(plan));
            }
        }
        self.entries.remove(index);
        Ok(None)
    }
}
