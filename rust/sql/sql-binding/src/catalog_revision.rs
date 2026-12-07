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
pub(crate) enum StoredValue<T> {
    Deleted,
    Value(T),
    Invalid,
}

#[derive(Clone, Copy)]
pub(crate) struct Revision<T>(Option<(i64, StoredValue<T>)>);

impl<T> Default for Revision<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> Revision<T> {
    pub(crate) fn value(self) -> Option<StoredValue<T>> {
        self.0.map(|(_, value)| value)
    }

    pub(crate) fn observe(&mut self, version: i64, decode: impl FnOnce() -> StoredValue<T>) {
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
