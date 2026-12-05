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

//! Visibility of versioned system variables and the settings used for connection admission.

use std::collections::BTreeMap;

#[derive(Clone, Copy)]
enum StoredValue<T> {
    Deleted,
    Value(T),
    Invalid,
}

struct Revision<T>(Option<(i64, StoredValue<T>)>);

impl<T> Default for Revision<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> Revision<T> {
    fn observe(&mut self, version: i64, decode: impl FnOnce() -> StoredValue<T>) {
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

impl Revision<i64> {
    fn number(&self, deleted_default: i64) -> Option<i64> {
        match self.0?.1 {
            StoredValue::Value(value) => Some(value),
            StoredValue::Deleted => Some(deleted_default),
            StoredValue::Invalid => None,
        }
    }
}

struct VersionBound {
    upper: i64,
    latest: Option<i64>,
}

impl VersionBound {
    fn new(upper: i64) -> Self {
        Self {
            upper,
            latest: None,
        }
    }

    fn include(&mut self, version: i64) -> bool {
        if version < 0 || version > self.upper {
            return false;
        }
        self.latest = Some(self.latest.map_or(version, |old| old.max(version)));
        true
    }
}

pub(crate) struct DefinitionHistory<T> {
    bound: VersionBound,
    entries: BTreeMap<Vec<u8>, Revision<T>>,
}

impl<T> DefinitionHistory<T> {
    pub(crate) fn new(upper: i64) -> Self {
        Self {
            bound: VersionBound::new(upper),
            entries: BTreeMap::new(),
        }
    }

    pub(crate) fn observe(
        &mut self,
        name: &[u8],
        version: i64,
        deleted: bool,
        definition: impl FnOnce() -> T,
    ) {
        if self.bound.include(version) {
            // Registered variable names are ASCII. Their catalog collation
            // compares letters by uppercase weight, including relative to '_'.
            self.entries
                .entry(name.to_ascii_uppercase())
                .or_default()
                .observe(version, || {
                    if deleted {
                        StoredValue::Deleted
                    } else {
                        StoredValue::Value(definition())
                    }
                });
        }
    }

    pub(crate) fn publish(self) -> Option<(i64, Vec<T>)> {
        let version = self.bound.latest?;
        let mut visible = Vec::with_capacity(self.entries.len());
        for revision in self.entries.into_values().rev() {
            match revision.0?.1 {
                StoredValue::Value(row) => visible.push(row),
                StoredValue::Deleted => {}
                StoredValue::Invalid => return None,
            }
        }
        Some((version, visible))
    }
}

pub(crate) struct RuntimeSettingsHistory {
    bound: VersionBound,
    case_mode: Revision<i64>,
    read_only: Revision<i64>,
    autocommit: Revision<i64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Autocommit {
    Missing,
    Known(bool),
    Invalid,
}

pub(crate) struct RuntimeSettings {
    pub version: i64,
    pub case_mode: i32,
    pub read_only: bool,
    pub autocommit: Autocommit,
}

impl RuntimeSettingsHistory {
    pub(crate) fn new(upper: i64) -> Self {
        Self {
            bound: VersionBound::new(upper),
            case_mode: Revision::default(),
            read_only: Revision::default(),
            autocommit: Revision::default(),
        }
    }

    pub(crate) fn observe_setting(
        &mut self,
        name: &[u8],
        version: i64,
        deleted: bool,
        integer: bool,
        value: &[u8],
    ) {
        if !self.bound.include(version) {
            return;
        }
        let slot = if name.eq_ignore_ascii_case(b"lower_case_table_names") {
            &mut self.case_mode
        } else if name.eq_ignore_ascii_case(b"read_only") {
            &mut self.read_only
        } else if name.eq_ignore_ascii_case(b"autocommit") {
            &mut self.autocommit
        } else {
            return;
        };
        slot.observe(version, || {
            if deleted {
                StoredValue::Deleted
            } else if integer {
                std::str::from_utf8(value)
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .map_or(StoredValue::Invalid, StoredValue::Value)
            } else {
                StoredValue::Invalid
            }
        });
    }

    pub(crate) fn settings(&self) -> Option<RuntimeSettings> {
        let case_mode = self.case_mode.number(1)?;
        if !(0..=2).contains(&case_mode) {
            return None;
        }
        Some(RuntimeSettings {
            version: self.bound.latest?,
            case_mode: case_mode as i32,
            read_only: self.read_only.number(0)? != 0,
            autocommit: match self.autocommit.0.map(|(_, value)| value) {
                None | Some(StoredValue::Deleted) => Autocommit::Missing,
                Some(StoredValue::Value(0)) => Autocommit::Known(false),
                Some(StoredValue::Value(1)) => Autocommit::Known(true),
                _ => Autocommit::Invalid,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_publish_one_visible_revision_per_name_in_catalog_order() {
        let mut history = DefinitionHistory::new(10);
        for (name, version, deleted, value) in [
            (&b"port"[..], 8, false, "3306"),
            (b"_internal", 4, false, "old"),
            (b"PORT", 2, false, "1000"),
            (b"port", 12, true, ""),
            (b"gone", 9, true, ""),
            (b"gone", 3, false, "obsolete"),
            (b"_internal", 10, false, "new"),
        ] {
            history.observe(name, version, deleted, || value);
        }
        assert_eq!(history.publish(), Some((10, vec!["new", "3306"])));
    }

    #[test]
    fn an_ambiguous_visible_definition_cannot_be_published() {
        let mut history = DefinitionHistory::new(2);
        history.observe(b"key", 1, false, || "a");
        history.observe(b"KEY", 1, true, || "b");
        assert_eq!(history.publish(), None);
    }

    #[test]
    fn settings_follow_published_history() {
        let mut h = RuntimeSettingsHistory::new(8);
        h.observe_setting(b"lower_case_table_names", 1, false, true, b"2");
        h.observe_setting(b"READ_ONLY", 3, false, true, b"1");
        h.observe_setting(b"autocommit", 6, false, true, b"0");
        h.observe_setting(b"AUTOCOMMIT", 9, false, true, b"1");
        h.observe_setting(b"autocommit", 1, false, true, b"1");
        h.observe_setting(b"unrelated", 8, true, false, b"");
        let s = h.settings().unwrap();
        assert_eq!(
            (s.version, s.case_mode, s.read_only, s.autocommit),
            (8, 2, true, Autocommit::Known(false))
        );
        h.observe_setting(b"autocommit", 7, true, false, b"");
        assert_eq!(h.settings().unwrap().autocommit, Autocommit::Missing);
    }

    #[test]
    fn unavailable_or_invalid_values_cannot_advertise_autocommit() {
        let mut h = RuntimeSettingsHistory::new(10);
        h.observe_setting(b"lower_case_table_names", 1, true, false, b"");
        h.observe_setting(b"read_only", 1, true, false, b"");
        for (version, integer, bytes) in [(2, false, &b"1"[..]), (3, true, b"2"), (4, true, b"")] {
            h.observe_setting(b"autocommit", version, false, integer, bytes);
            let s = h.settings().unwrap();
            assert_eq!(
                (s.case_mode, s.read_only, s.autocommit),
                (1, false, Autocommit::Invalid)
            );
        }
        h.observe_setting(b"lower_case_table_names", 8, false, true, b"5");
        assert!(h.settings().is_none());
    }
}
