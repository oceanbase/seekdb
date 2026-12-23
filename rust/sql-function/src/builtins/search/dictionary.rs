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

//! Lexemes shared by vector construction and headline selection.
use regex::Regex;
use rust_stemmers::{Algorithm, Stemmer};
use sql_types::postgres::SearchConfig;
use std::ops::Range;
use std::sync::LazyLock;

static STEMMER: LazyLock<Stemmer> = LazyLock::new(|| Stemmer::create(Algorithm::English));

// English stop words from the Snowball dictionary shipped by PostgreSQL.
const ENGLISH_STOP: &[&str] = &[
    "a",
    "about",
    "above",
    "after",
    "again",
    "against",
    "all",
    "am",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "because",
    "been",
    "before",
    "being",
    "below",
    "between",
    "both",
    "but",
    "by",
    "can",
    "did",
    "do",
    "does",
    "doing",
    "don",
    "down",
    "during",
    "each",
    "few",
    "for",
    "from",
    "further",
    "had",
    "has",
    "have",
    "having",
    "he",
    "her",
    "here",
    "hers",
    "herself",
    "him",
    "himself",
    "his",
    "how",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "itself",
    "just",
    "me",
    "more",
    "most",
    "my",
    "myself",
    "no",
    "nor",
    "not",
    "now",
    "of",
    "off",
    "on",
    "once",
    "only",
    "or",
    "other",
    "our",
    "ours",
    "ourselves",
    "out",
    "over",
    "own",
    "s",
    "same",
    "she",
    "should",
    "so",
    "some",
    "such",
    "t",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "themselves",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "through",
    "to",
    "too",
    "under",
    "until",
    "up",
    "very",
    "was",
    "we",
    "were",
    "what",
    "when",
    "where",
    "which",
    "while",
    "who",
    "whom",
    "why",
    "will",
    "with",
    "you",
    "your",
    "yours",
    "yourself",
    "yourselves",
];

pub(super) fn lexeme(config: SearchConfig, word: &str) -> Option<String> {
    let lower = word.to_lowercase();
    if config == SearchConfig::Simple || !lower.chars().all(|c| c.is_alphabetic() || c == '-') {
        return Some(lower);
    }
    if ENGLISH_STOP.binary_search(&lower.as_str()).is_ok() {
        return None;
    }
    Some(STEMMER.stem(&lower).into_owned())
}

pub(super) fn tokens(input: &str, mut visit: impl FnMut(&str, Range<usize>)) {
    static WORD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"(?i)[\pL\pN._%+-]+@[\pL\pN.-]+\.[\pL]{2,}|[+-]?[0-9]+(?:\.[0-9]+)?(?:e[+-]?[0-9]+)?\b|[\pL\pN]+(?:[.-][\pL\pN]+)*"
    ).expect("valid text search token expression")
    });
    for item in WORD.find_iter(input) {
        let word = item.as_str();
        visit(word, item.range());
        if word.contains('-') && !word.contains(['.', '@']) && !word.starts_with('-') {
            let mut start = item.start();
            for part in word.split('-') {
                visit(part, start..start + part.len());
                start += part.len() + 1;
            }
        }
    }
}
