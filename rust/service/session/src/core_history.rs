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

//! Visibility of the versioned core-table and column definitions in physical row order.

use std::collections::BTreeMap;

pub(crate) struct CoreSchemaHistory {
    upper: i64,
    positions: BTreeMap<(u64, u64), usize>,
    revisions: Vec<(i64, bool)>,
}

impl CoreSchemaHistory {
    pub fn as_of(upper: i64) -> Self {
        Self { upper, positions: BTreeMap::new(), revisions: Vec::new() }
    }

    pub fn includes_version(&self, version: i64) -> bool {
        version <= self.upper
    }

    /// Returns the materialization slot only when the row changes the snapshot.
    pub fn retain(
        &mut self, table: u64, column: u64, version: i64, deleted: bool,
    ) -> Option<usize> {
        if !self.includes_version(version) {
            return None;
        }
        let slot = if let Some(&index) = self.positions.get(&(table, column)) {
            if version <= self.revisions[index].0 {
                return None;
            }
            self.revisions[index] = (version, deleted);
            index
        } else {
            let index = self.revisions.len();
            self.positions.insert((table, column), index);
            self.revisions.push((version, deleted));
            index
        };
        Some(slot)
    }

    pub fn visible_tables(&self) -> Vec<usize> {
        self.positions.values().copied().filter(|&i| !self.revisions[i].1).collect()
    }

    pub fn visible_columns(&self) -> Vec<usize> {
        self.revisions.iter().enumerate().filter_map(|(i, &(_, deleted))| (!deleted).then_some(i)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn materialize_core_history_as_of_version_in_catalog_order() {
        let mut history = CoreSchemaHistory::as_of(8);
        let mut materialized = Vec::new();
        for (table, version, deleted, name) in [
            (9, 8, false, "nine"), (3, 2, false, "old"), (9, 8, true, "tie"),
            (3, 8, false, "three"), (1, 3, false, "one"), (1, 8, true, "deleted"),
            (9, 6, false, "older"), (3, 9, true, "future"),
        ] {
            if let Some(slot) = history.retain(table, 0, version, deleted) {
                if slot == materialized.len() {
                    materialized.push(name);
                } else {
                    materialized[slot] = name;
                }
            }
        }
        let values = |slots: Vec<usize>| slots.into_iter().map(|i| materialized[i]).collect::<Vec<_>>();
        assert_eq!(values(history.visible_tables()), ["three", "nine"]);
        assert_eq!(values(history.visible_columns()), ["nine", "three"]);
    }
}
