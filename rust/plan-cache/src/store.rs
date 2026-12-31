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

//! Bounded, session-local sources. Statement counters survive LRU eviction.

use crate::{Key, PlanStatistics, PlanTemplate, PreparedQuery, TemplateCost};
use std::{
    collections::VecDeque,
    sync::{Arc, Weak},
};

const MAX_SOURCES: usize = 16;

struct Entry<D, Q, P> {
    key: Key,
    dependency: D,
    query: PreparedQuery<Q, P>,
}

/// The caller owns the dependency format and validates it on the current
/// snapshot. The store only controls entry lifetime and recency.
pub struct PlanStore<D, Q, P> {
    entries: VecDeque<Entry<D, Q, P>>,
}

impl<D, Q, P> Default for PlanStore<D, Q, P> {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
        }
    }
}

impl<D, Q, P> PlanStore<D, Q, P> {
    pub fn keys(&self) -> impl Iterator<Item = &Key> {
        self.entries.iter().rev().map(|entry| &entry.key)
    }

    pub fn forget(&mut self, usage: &Arc<PlanStatistics>) {
        self.entries.retain(|entry| {
            !matches!(&entry.key, Key::Statement { owner, .. }
            if owner.as_ptr() == Arc::as_ptr(usage))
        });
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn insert_analyzed(&mut self, key: Key, dependency: D, query: Arc<Q>) {
        self.insert(key, dependency, PreparedQuery::Analyzed(query));
    }

    /// The first execution shares the same immutable plan as later hits.
    pub fn insert_template(
        &mut self,
        key: Key,
        dependency: D,
        analyzed: Option<Arc<Q>>,
        plan: P,
        cost: TemplateCost,
    ) -> Arc<P> {
        let plan = Arc::new(plan);
        let template = PlanTemplate { executable: plan.clone(), cost };
        self.insert(key, dependency, PreparedQuery::Planned { analyzed, template });
        plan
    }

    fn insert(&mut self, key: Key, dependency: D, query: PreparedQuery<Q, P>) {
        self.entries.retain(|entry| match (&entry.key, &key) {
            (Key::Statement { owner, .. }, Key::Statement { owner: new, .. }) => {
                owner.strong_count() != 0 && !Weak::ptr_eq(owner, new)
            }
            (Key::Statement { owner, .. }, _) => owner.strong_count() != 0,
            _ => true,
        });
        if self.entries.len() == MAX_SOURCES {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry {
            key,
            dependency,
            query,
        });
    }

    /// The caller validates dependencies before accepting either artifact.
    /// A failed validation removes both without affecting other statements.
    pub fn lookup<T, E>(
        &mut self,
        matches: impl Fn(&Key) -> bool,
        validate: impl FnOnce(&D, &PreparedQuery<Q, P>) -> Result<Option<T>, E>,
    ) -> Result<Option<T>, E> {
        let Some(index) = self.entries.iter().rposition(|entry| matches(&entry.key)) else {
            return Ok(None);
        };
        let entry = &self.entries[index];
        let hit = validate(&entry.dependency, &entry.query)?;
        if hit.is_none() {
            self.entries.remove(index);
        } else if index + 1 != self.entries.len() {
            if let Some(entry) = self.entries.remove(index) {
                self.entries.push_back(entry);
            }
        }
        Ok(hit)
    }
}
