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

use sql_types::Oid;

// LIKE keys are lossy. Expand full Unicode lowercase mappings before
// forming character windows. Simple folding also joins contextual variants
// (such as medial and final sigma). Recheck every candidate on the row.
fn folded(c: char, collation: Oid) -> impl Iterator<Item = char> {
    let unicode = collation == Oid::UNICODE_FAST_COLLATION && !c.is_ascii();
    (!unicode).then_some(c).into_iter()
        .chain(unicode.then(|| c.to_lowercase()).into_iter().flatten())
}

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

pub(super) fn keys(text: &str, collation: Oid) -> Vec<i32> {
    let mut window = Window::default();
    let mut keys = text
        .chars()
        .flat_map(|c| folded(c, collation))
        .filter_map(|c| window.push(c))
        .collect::<Vec<_>>();
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Pick one mandatory trigram. Inspect the entire pattern so malformed
/// escapes still reach the executor even when no candidate would match.
pub fn like_trigram(pattern: &str, escape: &str, collation: Oid) -> Option<i32> {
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
        key = key.or_else(|| folded(literal, collation).find_map(|c| window.push(c)));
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
            for collation in [Oid::DEFAULT_COLLATION, Oid::UNICODE_FAST_COLLATION] {
                assert!(keys(text, collation).contains(&like_trigram(pattern, escape, collation).unwrap()));
            }
        }
        let unicode = Oid::UNICODE_FAST_COLLATION;
        for (text, pattern) in [("İbc", "%i̇bc%"), ("i̇bc", "%İbc%"), ("ΑΒΣ", "%αβς%")] {
            assert!(keys(text, unicode).contains(&like_trigram(pattern, "", unicode).unwrap()));
        }
        assert_eq!(keys("aaaaaa", Oid::DEFAULT_COLLATION).len(), 1);
        assert!(like_trigram("ab_cd%ef", "", unicode).is_none());
        assert!(like_trigram("abc!", "!", unicode).is_none());
        assert!(like_trigram("abc", "!!", unicode).is_none());
    }
}
