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

use std::cmp::Ordering;

const MAX_MEMBER_LENGTH: i32 = 255;
const MAX_ENUM_MEMBERS: usize = 65_535;
const MAX_SET_MEMBERS: usize = 64;

#[derive(Clone, Copy)]
pub(crate) struct Member<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) character_count: i32,
    pub(crate) contains_separator: bool,
}

pub(crate) enum Kind {
    Enum,
    Set,
}

pub(crate) enum Error {
    MemberTooLong,
    SetSeparator(usize),
    Duplicate(usize),
    TooMany,
}

pub(crate) struct Validation {
    pub(crate) warnings: Vec<usize>,
    pub(crate) result: Result<i32, Error>,
}

pub(crate) fn display_length(
    is_set: bool,
    counts: impl ExactSizeIterator<Item = i32>,
    separator_length: i32,
) -> i32 {
    if is_set {
        let separators = counts.len() as i32 - 1;
        counts.sum::<i32>() + separators * separator_length
    } else {
        counts.max().unwrap_or(0)
    }
}

pub(crate) fn validate(
    kind: Kind,
    members: &[Member<'_>],
    separator_length: i32,
    strict: bool,
    compare: impl Fn(&[u8], &[u8]) -> Ordering,
) -> Validation {
    let is_set = matches!(kind, Kind::Set);
    for (index, member) in members.iter().enumerate() {
        let error = if member.character_count > MAX_MEMBER_LENGTH {
            Some(Error::MemberTooLong)
        } else if is_set && member.contains_separator {
            Some(Error::SetSeparator(index))
        } else {
            None
        };
        if let Some(error) = error {
            return Validation { warnings: Vec::new(), result: Err(error) };
        }
    }
    // Equal values remain in definition order. Every occurrence except the last
    // contributes one duplicate diagnostic, also in definition order.
    let mut ordered: Vec<_> = (0..members.len()).collect();
    ordered.sort_by(|&left, &right| compare(members[left].bytes, members[right].bytes));
    let mut duplicates: Vec<_> = ordered.windows(2).filter_map(|pair| {
        (compare(members[pair[0]].bytes, members[pair[1]].bytes) == Ordering::Equal)
            .then_some(pair[0])
    }).collect();
    if strict {
        if let Some(&first) = duplicates.iter().min() {
            return Validation { warnings: Vec::new(), result: Err(Error::Duplicate(first)) };
        }
    }
    duplicates.sort_unstable();
    let too_many = if is_set {
        members.len() - duplicates.len() > MAX_SET_MEMBERS
    } else {
        members.len() > MAX_ENUM_MEMBERS
    };
    Validation {
        warnings: duplicates,
        result: if too_many {
            Err(Error::TooMany)
        } else {
            Ok(display_length(is_set, members.iter().map(|m| m.character_count), separator_length))
        },
    }
}
