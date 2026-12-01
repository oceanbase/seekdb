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

use std::ops::Range;

use crate::Character;

pub(super) fn space(chars: &[Character], min: usize, max: usize, out: &mut Vec<Range<usize>>) {
    for word in chars.split(|c| !c.word) {
        if (min..=max).contains(&word.len()) {
            out.push(word[0].start..word[word.len() - 1].end);
        }
    }
}

pub(super) fn ngrams(chars: &[Character], min: usize, max: usize, out: &mut Vec<Range<usize>>) {
    let valid = chars.iter().position(|c| !c.valid).unwrap_or(chars.len());
    for run in chars[..valid].split(|c| !c.word) {
        for (start, first) in run.iter().enumerate() {
            for len in min..=max.min(run.len() - start) {
                out.push(first.start..run[start + len - 1].end);
            }
        }
    }
}

pub(super) fn english(chars: &[Character], min: usize, max: usize, out: &mut Vec<Range<usize>>) {
    let valid = chars.iter().position(|c| !c.valid).unwrap_or(chars.len());
    for run in chars[..valid].split(|c| c.english_delimiter) {
        let Some(first) = run.iter().find_map(|c| c.first_alnum) else {
            continue;
        };
        let Some(last) = run.iter().rev().find_map(|c| c.last_alnum) else {
            continue;
        };
        if (min..=max).contains(&(last - first + 1)) {
            out.push(first..last + 1);
        }
    }
}
