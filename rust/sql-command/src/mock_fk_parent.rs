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

use std::collections::{HashMap, HashSet};

pub(crate) struct RemovedKey {
    pub parent: u64,
    pub id: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Update {
    Version,
    DropParent,
    DropColumns(Vec<usize>),
}

pub(crate) trait Catalog {
    type Error;

    fn removed_key(&self, slot: usize) -> Result<RemovedKey, Self::Error>;
    fn load_parent(&mut self, parent: u64) -> Result<(), Self::Error>;
    fn original_keys(&self, slot: usize) -> Vec<u64>;
    fn retain_keys(&mut self, slot: usize, keys: &[usize]) -> Result<(), Self::Error>;
    fn columns(&self, slot: usize, original: bool) -> Vec<u64>;
    fn stage_update(&mut self, slot: usize, update: Update) -> Result<(), Self::Error>;
}

pub(crate) fn remove_keys<C: Catalog>(catalog: &mut C, count: usize) -> Result<(), C::Error> {
    let mut parent_slots = HashMap::new();
    let mut removed_keys = Vec::<HashSet<u64>>::new();
    for slot in 0..count {
        let key = catalog.removed_key(slot)?;
        let group = match parent_slots.entry(key.parent) {
            std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                catalog.load_parent(key.parent)?;
                let group = removed_keys.len();
                entry.insert(group);
                removed_keys.push(HashSet::new());
                group
            }
        };
        removed_keys[group].insert(key.id);
    }

    for (slot, removed) in removed_keys.iter().enumerate() {
        let keys = catalog.original_keys(slot);
        let retained: Vec<_> = keys
            .into_iter()
            .enumerate()
            .filter_map(|(i, id)| (!removed.contains(&id)).then_some(i))
            .collect();
        catalog.retain_keys(slot, &retained)?;
        let original = catalog.columns(slot, true);
        let retained = catalog.columns(slot, false);
        let update = if original.len() == retained.len() {
            Update::Version
        } else if retained.is_empty() {
            Update::DropParent
        } else {
            let retained: HashSet<_> = retained.into_iter().collect();
            let removed = original
                .into_iter()
                .enumerate()
                .filter_map(|(i, id)| (!retained.contains(&id)).then_some(i))
                .collect();
            Update::DropColumns(removed)
        };
        catalog.stage_update(slot, update)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const REMOVED: [(u64, u64); 4] = [(200, 12), (100, 10), (200, 13), (300, 40)];

    #[derive(Default)]
    struct Writer {
        loaded: Vec<u64>,
        retained: Vec<Vec<usize>>,
        updates: Vec<(usize, Update)>,
        fail_loading: Option<u64>,
    }

    impl Catalog for Writer {
        type Error = u64;

        fn removed_key(&self, slot: usize) -> Result<RemovedKey, u64> {
            let (parent, id) = REMOVED[slot];
            Ok(RemovedKey { parent, id })
        }

        fn load_parent(&mut self, parent: u64) -> Result<(), u64> {
            if self.fail_loading == Some(parent) {
                return Err(parent);
            }
            self.loaded.push(parent);
            Ok(())
        }

        fn original_keys(&self, slot: usize) -> Vec<u64> {
            match self.loaded[slot] {
                200 => vec![11, 12, 13],
                100 => vec![10, 20],
                300 => vec![40],
                parent => panic!("unexpected parent {parent}"),
            }
        }

        fn retain_keys(&mut self, slot: usize, keys: &[usize]) -> Result<(), u64> {
            assert_eq!(slot, self.retained.len());
            self.retained.push(keys.to_vec());
            Ok(())
        }

        fn columns(&self, slot: usize, original: bool) -> Vec<u64> {
            match (self.loaded[slot], original) {
                (200, true) => vec![21, 22],
                (200, false) => vec![22],
                (100, _) => vec![11],
                (300, true) => vec![31],
                (300, false) => vec![],
                (parent, _) => panic!("unexpected parent {parent}"),
            }
        }

        fn stage_update(&mut self, slot: usize, update: Update) -> Result<(), u64> {
            self.updates.push((slot, update));
            Ok(())
        }
    }

    #[test]
    fn groups_in_statement_order_and_stages_only_the_relevant_columns() {
        let mut writer = Writer::default();
        assert_eq!(remove_keys(&mut writer, REMOVED.len()), Ok(()));
        assert_eq!(writer.loaded, [200, 100, 300]);
        assert_eq!(writer.retained, [vec![0], vec![1], vec![]]);
        assert_eq!(
            writer.updates,
            [
                (0, Update::DropColumns(vec![0])),
                (1, Update::Version),
                (2, Update::DropParent),
            ]
        );
    }

    #[test]
    fn stops_before_updates_when_a_parent_cannot_be_loaded() {
        let mut writer = Writer {
            fail_loading: Some(100),
            ..Writer::default()
        };
        assert_eq!(remove_keys(&mut writer, REMOVED.len()), Err(100));
        assert_eq!(writer.loaded, [200]);
        assert!(writer.retained.is_empty());
        assert!(writer.updates.is_empty());
    }
}
