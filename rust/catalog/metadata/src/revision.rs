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

//! Selection of a single visible catalog revision, including tombstones and ambiguous writes.

#[derive(Clone, Copy)]
pub enum StoredValue<T> {
    Deleted,
    Value(T),
    Invalid,
}

#[derive(Clone, Copy)]
pub struct Revision<T>(Option<(i64, StoredValue<T>)>);

impl<T> Default for Revision<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> Revision<T> {
    pub fn value(self) -> Option<StoredValue<T>> {
        self.0.map(|(_, value)| value)
    }

    pub fn observe(&mut self, version: i64, decode: impl FnOnce() -> StoredValue<T>) {
        if let Some((current, _)) = &self.0 {
            if *current > version {
                return;
            }
            if *current == version {
                self.0 = Some((version, StoredValue::Invalid));
                return;
            }
        }
        self.0 = Some((version, decode()));
    }
}

#[derive(Debug)]
pub struct InvalidRevision;

pub fn latest_rows<T>(
    version: i64, history: Vec<T>, identity: impl Fn(&T) -> (i64, i64),
) -> Result<std::collections::BTreeMap<i64, T>, InvalidRevision> {
    let mut latest = std::collections::BTreeMap::new();
    for row in history {
        let (id, revision) = identity(&row);
        if id <= 0 || revision <= 0 {
            return Err(InvalidRevision);
        }
        if revision > version {
            continue;
        }
        if let Some(previous) = latest.get(&id) {
            match identity(previous).1.cmp(&revision) {
                std::cmp::Ordering::Greater => continue,
                std::cmp::Ordering::Equal => return Err(InvalidRevision),
                std::cmp::Ordering::Less => {}
            }
        }
        latest.insert(id, row);
    }
    Ok(latest)
}
