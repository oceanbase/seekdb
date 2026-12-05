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

//! Facts published with a system-variable catalog revision for connection admission.

#[derive(Clone, Copy)]
enum StoredNumber {
    Deleted,
    Integer(i64),
    Invalid,
}

#[derive(Default)]
struct Revision(Option<(i64, StoredNumber)>);

impl Revision {
    fn observe(&mut self, version: i64, deleted: bool, integer: bool, value: &[u8]) {
        if self.0.is_some_and(|(current, _)| current > version) {
            return;
        }
        let number = if self.0.is_some_and(|(current, _)| current == version) {
            StoredNumber::Invalid
        } else if deleted {
            StoredNumber::Deleted
        } else if integer {
            std::str::from_utf8(value)
                .ok()
                .and_then(|v| v.parse().ok())
                .map_or(StoredNumber::Invalid, StoredNumber::Integer)
        } else {
            StoredNumber::Invalid
        };
        self.0 = Some((version, number));
    }

    fn number(&self, deleted_default: i64) -> Option<i64> {
        match self.0?.1 {
            StoredNumber::Integer(value) => Some(value),
            StoredNumber::Deleted => Some(deleted_default),
            StoredNumber::Invalid => None,
        }
    }
}

pub(crate) struct RuntimeSettingsHistory {
    upper: i64,
    version: Option<i64>,
    case_mode: Revision,
    read_only: Revision,
    autocommit: Revision,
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
            upper,
            version: None,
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
        if version < 0 || version > self.upper {
            return;
        }
        self.version = Some(self.version.map_or(version, |old| old.max(version)));
        let slot = if name.eq_ignore_ascii_case(b"lower_case_table_names") {
            &mut self.case_mode
        } else if name.eq_ignore_ascii_case(b"read_only") {
            &mut self.read_only
        } else if name.eq_ignore_ascii_case(b"autocommit") {
            &mut self.autocommit
        } else {
            return;
        };
        slot.observe(version, deleted, integer, value);
    }

    pub(crate) fn settings(&self) -> Option<RuntimeSettings> {
        let case_mode = self.case_mode.number(1)?;
        if !(0..=2).contains(&case_mode) {
            return None;
        }
        Some(RuntimeSettings {
            version: self.version?,
            case_mode: case_mode as i32,
            read_only: self.read_only.number(0)? != 0,
            autocommit: match self.autocommit.0.map(|(_, value)| value) {
                None | Some(StoredNumber::Deleted) => Autocommit::Missing,
                Some(StoredNumber::Integer(0)) => Autocommit::Known(false),
                Some(StoredNumber::Integer(1)) => Autocommit::Known(true),
                _ => Autocommit::Invalid,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
