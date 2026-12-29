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

use crate::{CachedPlanSource, Key, PlanUsage};
use std::{
    collections::VecDeque,
    sync::{Arc, Weak},
};

const MAX_SOURCES: usize = 16;

pub struct PlanCache<Q, P> {
    entries: VecDeque<CachedPlanSource<Q, P>>,
}

impl<Q, P> Default for PlanCache<Q, P> {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
        }
    }
}

impl<Q, P> PlanCache<Q, P> {
    pub fn keys(&self) -> impl Iterator<Item = &Key> {
        self.entries.iter().rev().map(|entry| &entry.key)
    }

    pub fn forget(&mut self, usage: &Arc<PlanUsage>) {
        self.entries.retain(|entry| {
            !matches!(&entry.key, Key::Statement { owner, .. }
            if owner.as_ptr() == Arc::as_ptr(usage))
        });
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn insert(&mut self, source: CachedPlanSource<Q, P>) {
        self.entries
            .retain(|entry| match (&entry.key, &source.key) {
                (Key::Statement { owner, .. }, Key::Statement { owner: new, .. }) => {
                    owner.strong_count() != 0 && !Weak::ptr_eq(owner, new)
                }
                (Key::Statement { owner, .. }, _) => owner.strong_count() != 0,
                _ => true,
            });
        if self.entries.len() == MAX_SOURCES {
            self.entries.pop_front();
        }
        self.entries.push_back(source);
    }

    /// The caller validates dependencies before accepting either artifact.
    /// A failed validation removes both without affecting other statements.
    pub fn lookup<T, E>(
        &mut self,
        matches: impl Fn(&Key) -> bool,
        validate: impl FnOnce(&CachedPlanSource<Q, P>) -> Result<Option<T>, E>,
    ) -> Result<Option<T>, E> {
        let Some(index) = self.entries.iter().rposition(|entry| matches(&entry.key)) else {
            return Ok(None);
        };
        let hit = validate(&self.entries[index])?;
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
