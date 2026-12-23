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

//! Necessary three-character substrings for lossy LIKE and ILIKE probes.
//! The executor always checks the pattern against the original row.

use regex_syntax::hir::{ClassUnicode, ClassUnicodeRange};

// The executor uses the regex engine's Unicode simple case folding. Use
// the first character in that equivalence class even for case-sensitive
// probes. Extra matches (including hash collisions) are safe after recheck.
fn fold(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_uppercase();
    }
    let mut class = ClassUnicode::new([ClassUnicodeRange::new(c, c)]);
    class.case_fold_simple();
    class.ranges()[0].start()
}

#[derive(Default)]
struct Window {
    previous: [u32; 2],
    length: u8,
}

impl Window {
    fn push(&mut self, c: char) -> Option<i32> {
        let next = fold(c) as u32;
        let [a, b] = self.previous;
        self.previous = [b, next];
        if self.length < 2 {
            self.length += 1;
            return None;
        }
        Some(
            [a, b, next]
                .into_iter()
                .fold(2166136261u32, |hash, ch| (hash ^ ch).wrapping_mul(16777619))
                as i32,
        )
    }
}

pub(super) fn keys(text: &str) -> Vec<i32> {
    let mut window = Window::default();
    let mut keys = text
        .chars()
        .filter_map(|c| window.push(c))
        .collect::<Vec<_>>();
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Pick one mandatory trigram. Inspect the entire pattern so malformed
/// escapes still reach the executor even when no candidate would match.
pub fn like_trigram(pattern: &str, escape: &str) -> Option<i32> {
    let mut markers = escape.chars();
    let marker = markers.next();
    if markers.next().is_some() {
        return None;
    }
    let mut chars = pattern.chars();
    let mut window = Window::default();
    let mut key = None;
    while let Some(c) = chars.next() {
        let literal = if Some(c) == marker {
            chars.next()?
        } else if matches!(c, '%' | '_') {
            window = Window::default();
            continue;
        } else {
            c
        };
        key = key.or_else(|| window.push(literal));
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_matching_row_has_the_probe_key() {
        for (pattern, escape, text) in [
            ("%aBc%", "", "aBcdef"),
            ("%σςΣ%", "", "Σσσ"),
            ("%Kſt%", "", "KST"),
            ("a!_b", "!", "a_b"),
            ("x!%y", "!", "x%y"),
            ("%搜索器_", "", "搜索器械"),
        ] {
            assert!(keys(text).contains(&like_trigram(pattern, escape).unwrap()));
        }
        assert_eq!(keys("aaaaaa").len(), 1);
        assert!(like_trigram("ab_cd%ef", "").is_none());
        assert!(like_trigram("abc!", "!").is_none());
        assert!(like_trigram("abc", "!!").is_none());
    }
}
