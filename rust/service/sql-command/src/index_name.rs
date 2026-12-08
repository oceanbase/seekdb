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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Diagnostic {
    Invalid,
    TooLong,
    Duplicate,
    Exhausted,
}

pub(crate) fn validate(
    name: &[u8],
    max_chars: usize,
    max_bytes: usize,
    character_width: impl Fn(&[u8]) -> usize,
    is_space: impl Fn(u8) -> bool,
) -> Result<(), Diagnostic> {
    if name.len() > max_bytes {
        return Err(Diagnostic::TooLong);
    }
    if name.is_empty() {
        return Err(Diagnostic::Invalid);
    }

    let mut cursor = 0;
    let mut characters = 0;
    let mut last = 0;
    while cursor < name.len() {
        last = name[cursor];
        cursor += if last.is_ascii() {
            1
        } else {
            character_width(&name[cursor..]).clamp(1, name.len() - cursor)
        };
        characters += 1;
        if characters > max_chars {
            return Err(Diagnostic::TooLong);
        }
    }
    if is_space(last) {
        Err(Diagnostic::Invalid)
    } else {
        Ok(())
    }
}

pub(crate) fn inline_explicit(name: &[u8], occupied: bool) -> Result<(), Diagnostic> {
    if occupied {
        Err(Diagnostic::Duplicate)
    } else if name.is_empty() || name.eq_ignore_ascii_case(b"primary") {
        Err(Diagnostic::Invalid)
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CandidateKind {
    Base,
    Suffixed,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NameError<E> {
    Lookup(E),
    Diagnostic(Diagnostic),
}

pub(crate) fn generate<E>(
    first_column: &[u8],
    functional: bool,
    suffix_capacity: usize,
    mut occupied: impl FnMut(CandidateKind, &[u8]) -> Result<bool, E>,
) -> Result<Vec<u8>, NameError<E>> {
    let base = if functional {
        b"functional_index"
    } else {
        first_column
    };
    if !occupied(CandidateKind::Base, base).map_err(NameError::Lookup)? {
        return Ok(base.to_vec());
    }

    // Numbered compatibility names previously came from a bounded C string.
    let stem = base.split(|&byte| byte == 0).next().unwrap_or(base);
    let mut candidate = Vec::with_capacity(suffix_capacity.min(stem.len().saturating_add(11)));
    for suffix in 2..=i32::MAX {
        let digits = suffix.to_string();
        candidate.clear();
        candidate.extend_from_slice(&stem[..stem.len().min(suffix_capacity)]);
        if candidate.len() < suffix_capacity {
            candidate.push(b'_');
            let remaining = suffix_capacity - candidate.len();
            candidate.extend_from_slice(&digits.as_bytes()[..digits.len().min(remaining)]);
        }
        if !occupied(CandidateKind::Suffixed, &candidate).map_err(NameError::Lookup)? {
            return Ok(candidate);
        }
        if stem.len().saturating_add(1).saturating_add(digits.len()) > suffix_capacity {
            break;
        }
    }
    Err(NameError::Diagnostic(Diagnostic::Exhausted))
}

fn catalog_occupied(kind: CandidateKind, present: bool, added: bool, dropped: bool) -> bool {
    if present {
        kind == CandidateKind::Suffixed || !dropped
    } else {
        added
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
enum NameRole {
    Added,
    Dropped,
    Consumed,
    RenamedTo,
    Visibility,
}

#[derive(Default)]
struct NameRoles(u8);

impl NameRoles {
    fn has(&self, role: NameRole) -> bool {
        self.0 & (1 << role as u8) != 0
    }

    fn insert(&mut self, role: NameRole) {
        self.0 |= 1 << role as u8;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Conflict {
    DuplicateTarget,
    MissingOrigin,
    RepeatedDrop,
    VisibilityChanged,
    RepeatedVisibility,
    AlreadyRecorded,
    Capacity,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ChangeError<E> {
    Lookup(E),
    Conflict(Conflict),
}

type NameHash = fn(&[u8]) -> u64;
type NameEqual = fn(&[u8], &[u8]) -> bool;

struct NameEntry {
    name: Box<[u8]>,
    roles: NameRoles,
}

// The caller discards the history when the DDL attempt ends or fails.
pub(crate) struct IndexNameHistory {
    names: std::collections::HashMap<u64, Vec<NameEntry>>,
    counts: [usize; 5],
    limit: usize,
    hash: NameHash,
    equal: NameEqual,
}

pub(crate) enum MetadataChange<'a> {
    Visibility(&'a [u8]),
    Parallelism(&'a [u8]),
    Rename { source: &'a [u8], target: &'a [u8] },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MetadataStep {
    BeforeRename,
    CheckRebuild,
    Write,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MetadataError<E> {
    Service(E),
    Name(Conflict),
}

impl IndexNameHistory {
    pub(crate) fn new(limit: usize, hash: NameHash, equal: NameEqual) -> Self {
        Self {
            names: Default::default(),
            counts: [0; 5],
            limit,
            hash,
            equal,
        }
    }

    fn roles(&self, name: &[u8]) -> Option<&NameRoles> {
        self.names
            .get(&(self.hash)(name))?
            .iter()
            .find_map(|entry| (self.equal)(&entry.name, name).then_some(&entry.roles))
    }

    fn has(&self, role: NameRole, name: &[u8]) -> bool {
        self.roles(name).is_some_and(|roles| roles.has(role))
    }

    fn record(&mut self, role: NameRole, name: &[u8]) -> Result<(), Conflict> {
        let entries = self.names.entry((self.hash)(name)).or_default();
        let existing = entries
            .iter_mut()
            .find(|entry| (self.equal)(&entry.name, name));
        let count = &mut self.counts[role as usize];
        if existing.as_ref().is_some_and(|entry| entry.roles.has(role)) {
            return Err(Conflict::AlreadyRecorded);
        }
        if *count >= self.limit {
            return Err(Conflict::Capacity);
        }
        if let Some(entry) = existing {
            entry.roles.insert(role);
        } else {
            let mut roles = NameRoles::default();
            roles.insert(role);
            entries.push(NameEntry {
                name: name.into(),
                roles,
            });
        }
        *count += 1;
        Ok(())
    }

    pub(crate) fn prepare_drop(&mut self, name: &[u8]) -> Result<(), Conflict> {
        if self.has(NameRole::Dropped, name) {
            return Err(Conflict::RepeatedDrop);
        }
        self.record(NameRole::Consumed, name)
            .map_err(|_| Conflict::MissingOrigin)?;
        self.record(NameRole::Dropped, name)
    }

    pub(crate) fn check_add(&self, name: &[u8], present: bool) -> Result<(), Conflict> {
        let conflict = if present {
            !self.has(NameRole::Consumed, name) && !self.has(NameRole::Dropped, name)
        } else {
            self.has(NameRole::Added, name) || self.has(NameRole::RenamedTo, name)
        };
        if conflict {
            Err(Conflict::DuplicateTarget)
        } else {
            Ok(())
        }
    }

    pub(crate) fn record_add(&mut self, name: &[u8]) -> Result<(), Conflict> {
        self.record(NameRole::Added, name)
    }

    pub(crate) fn generated_candidate_occupied(
        &self,
        kind: CandidateKind,
        candidate: &[u8],
        present: bool,
    ) -> bool {
        catalog_occupied(
            kind,
            present,
            self.has(NameRole::Added, candidate),
            self.has(NameRole::Dropped, candidate),
        )
    }

    pub(crate) fn check_visibility(&self, name: &[u8], present: bool) -> Result<(), Conflict> {
        if !present || self.has(NameRole::Consumed, name) || self.has(NameRole::RenamedTo, name) {
            Err(Conflict::MissingOrigin)
        } else {
            Ok(())
        }
    }

    pub(crate) fn record_visibility(&mut self, name: &[u8]) -> Result<(), Conflict> {
        if self.has(NameRole::Visibility, name) {
            return Err(Conflict::RepeatedVisibility);
        }
        self.record(NameRole::Visibility, name)
    }

    pub(crate) fn check_rename<E>(
        &self,
        source: &[u8],
        target: &[u8],
        mut present: impl FnMut(&[u8]) -> Result<bool, E>,
    ) -> Result<(), ChangeError<E>> {
        use ChangeError::{Conflict as Rejected, Lookup};
        if !present(source).map_err(Lookup)? || self.has(NameRole::Added, source) {
            return Err(Rejected(Conflict::MissingOrigin));
        }
        if self.has(NameRole::Visibility, source) {
            return Err(Rejected(Conflict::VisibilityChanged));
        }
        if (present(target).map_err(Lookup)? && !self.has(NameRole::Dropped, target))
            || self.has(NameRole::Added, target)
        {
            return Err(Rejected(Conflict::DuplicateTarget));
        }
        if self.has(NameRole::Dropped, source) {
            return Err(Rejected(Conflict::MissingOrigin));
        }
        Ok(())
    }

    pub(crate) fn record_rename(&mut self, source: &[u8], target: &[u8]) -> Result<(), Conflict> {
        self.record(NameRole::Consumed, source)
            .map_err(|_| Conflict::MissingOrigin)?;
        self.record(NameRole::RenamedTo, target)
    }

    pub(crate) fn change_metadata<E>(
        &mut self,
        change: MetadataChange<'_>,
        mut present: impl FnMut(&[u8]) -> Result<bool, E>,
        mut apply: impl FnMut(MetadataStep) -> Result<(), E>,
    ) -> Result<(), MetadataError<E>> {
        use MetadataError::{Name, Service};
        match change {
            MetadataChange::Visibility(name) => {
                self.check_visibility(name, present(name).map_err(Service)?)
                    .map_err(Name)?;
                apply(MetadataStep::Write).map_err(Service)?;
                self.record_visibility(name).map_err(Name)
            }
            MetadataChange::Parallelism(name) => {
                if !present(name).map_err(Service)? {
                    return Err(Name(Conflict::MissingOrigin));
                }
                apply(MetadataStep::Write).map_err(Service)
            }
            MetadataChange::Rename { source, target } => {
                apply(MetadataStep::BeforeRename).map_err(Service)?;
                self.check_rename(source, target, present)
                    .map_err(|error| match error {
                        ChangeError::Conflict(conflict) => Name(conflict),
                        ChangeError::Lookup(code) => Service(code),
                    })?;
                apply(MetadataStep::CheckRebuild).map_err(Service)?;
                apply(MetadataStep::Write).map_err(Service)?;
                self.record_rename(source, target).map_err(Name)
            }
        }
    }
}

pub(crate) fn first_duplicate<'a>(
    names: impl IntoIterator<Item = &'a [u8]>,
    hash: impl Fn(&[u8]) -> u64,
    equal: impl Fn(&[u8], &[u8]) -> bool,
) -> Option<usize> {
    let mut used = std::collections::HashMap::<u64, Vec<&[u8]>>::new();
    for (slot, name) in names.into_iter().enumerate() {
        let bucket = used.entry(hash(name)).or_default();
        if bucket.iter().any(|previous| equal(previous, name)) {
            return Some(slot);
        }
        bucket.push(name);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history() -> IndexNameHistory {
        IndexNameHistory::new(8, |_| 0, <[u8]>::eq_ignore_ascii_case)
    }

    #[test]
    fn rename_stops_at_rebuild_and_records_only_a_successful_write() {
        use MetadataStep::{BeforeRename, CheckRebuild, Write};
        let change = || MetadataChange::Rename {
            source: b"old",
            target: b"new",
        };
        let present = |name: &[u8]| Ok::<_, i32>(name == b"old");
        let mut history = history();
        for (failed, expected) in [
            (CheckRebuild, &[BeforeRename, CheckRebuild][..]),
            (Write, &[BeforeRename, CheckRebuild, Write][..]),
        ] {
            let mut steps = Vec::new();
            let result = history.change_metadata(change(), present, |step| {
                steps.push(step);
                if step == failed {
                    Err(17)
                } else {
                    Ok(())
                }
            });
            assert_eq!(result, Err(MetadataError::Service(17)));
            assert_eq!(steps, expected);
            assert_eq!(history.check_add(b"new", false), Ok(()));
        }
        let mut steps = Vec::new();
        assert_eq!(
            history.change_metadata(change(), present, |step| {
                steps.push(step);
                Ok(())
            }),
            Ok(())
        );
        assert_eq!(steps, [BeforeRename, CheckRebuild, Write]);
        assert_eq!(
            history.check_add(b"new", false),
            Err(Conflict::DuplicateTarget)
        );
    }

    #[test]
    fn duplicate_visibility_retains_the_write_before_the_history_error() {
        let mut history = history();
        history.record_visibility(b"idx").unwrap();
        let mut steps = Vec::new();
        let result = history.change_metadata(
            MetadataChange::Visibility(b"IDX"),
            |_| Ok::<_, ()>(true),
            |step| {
                steps.push(step);
                Ok(())
            },
        );
        assert_eq!(
            result,
            Err(MetadataError::Name(Conflict::RepeatedVisibility))
        );
        assert_eq!(steps, [MetadataStep::Write]);
    }

    #[test]
    fn parallelism_checks_only_the_catalog() {
        let mut history = history();
        history.prepare_drop(b"idx").unwrap();
        let mut steps = Vec::new();
        let result = history.change_metadata(
            MetadataChange::Parallelism(b"IDX"),
            |_| Ok::<_, ()>(true),
            |step| {
                steps.push(step);
                Ok(())
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(steps, [MetadataStep::Write]);
    }

    #[test]
    fn rename_checks_target_before_rejecting_a_dropped_source() {
        let mut history = history();
        assert_eq!(history.prepare_drop(b"source"), Ok(()));
        let result = history.check_rename(b"SOURCE", b"target", |_| Ok::<_, ()>(true));
        assert_eq!(
            result,
            Err(ChangeError::Conflict(Conflict::DuplicateTarget))
        );
    }

    #[test]
    fn visibility_change_rejects_rename_without_reading_target() {
        let mut history = history();
        assert_eq!(history.record_visibility(b"source"), Ok(()));
        let result = history.check_rename(b"SOURCE", b"target", |name| {
            assert_eq!(name, b"SOURCE");
            Ok::<_, ()>(true)
        });
        assert_eq!(
            result,
            Err(ChangeError::Conflict(Conflict::VisibilityChanged))
        );
    }

    #[test]
    fn generated_name_uses_first_free_functional_suffix() {
        let result = generate(b"column", true, 255, |_, candidate| {
            Ok::<_, ()>(
                candidate.eq_ignore_ascii_case(b"Functional_Index")
                    || candidate.eq_ignore_ascii_case(b"FUNCTIONAL_INDEX_2"),
            )
        });
        assert_eq!(result, Ok(b"functional_index_3".to_vec()));
    }

    #[test]
    fn catalog_reuses_dropped_base_but_keeps_occupied_suffix() {
        let result = generate(b"idx", false, 255, |kind, candidate| {
            let dropped = candidate == b"idx_2";
            let present = candidate != b"idx_3";
            Ok::<_, ()>(catalog_occupied(kind, present, false, dropped))
        });
        assert_eq!(result, Ok(b"idx_3".to_vec()));
        assert!(!catalog_occupied(CandidateKind::Base, true, false, true));
        assert!(catalog_occupied(CandidateKind::Base, false, true, false));
    }

    #[test]
    fn generated_name_exhaustion_stops_at_truncated_candidates() {
        let result = generate(b"abcd", false, 3, |_, _| Ok::<_, ()>(true));
        assert_eq!(result, Err(NameError::Diagnostic(Diagnostic::Exhausted)));
    }
}
