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

pub(crate) fn catalog_occupied(
    kind: CandidateKind,
    present: bool,
    added: bool,
    dropped: bool,
) -> bool {
    if present {
        kind == CandidateKind::Suffixed || !dropped
    } else {
        added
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
