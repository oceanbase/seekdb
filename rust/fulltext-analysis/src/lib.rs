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

mod config;
mod dictionary;
mod ik;
mod segment;

#[cfg(feature = "cxx")]
mod bridge;

pub use config::{AnalyzerConfig, ConfigError, Parser};

use std::collections::HashMap;
use std::ops::Range;

use config::AnalyzerKind;

const STOP_WORDS: &[&[u8]] = &[
    b"a", b"about", b"an", b"are", b"as", b"at", b"be", b"by", b"com", b"de", b"en", b"for",
    b"from", b"how", b"i", b"in", b"is", b"it", b"la", b"of", b"on", b"or", b"that", b"the",
    b"this", b"to", b"was", b"what", b"when", b"where", b"who", b"will", b"with", b"und", b"www",
];

#[derive(Clone, Copy)]
pub struct Character {
    pub start: usize,
    pub end: usize,
    pub word: bool,
    pub english_delimiter: bool,
    pub first_alnum: Option<usize>,
    pub last_alnum: Option<usize>,
    pub valid: bool,
}

pub struct NormalizedTerm {
    pub bytes: Vec<u8>,
    /// Terms in a document share a key exactly when their collation compares equal.
    pub equality_key: usize,
    /// Uses the stopword collation, independent from the index collation.
    pub stop_key: usize,
}

#[derive(Debug)]
pub enum AnalysisError<E> {
    InvalidEncoding,
    TextSemantics(E),
}

pub trait TextSemantics {
    type Error;

    fn characters(&mut self, text: &[u8]) -> Result<Vec<Character>, Self::Error>;

    fn normalize(
        &mut self,
        text: &[u8],
        spans: &[Range<usize>],
        english_case: bool,
        stop_words: &[&[u8]],
    ) -> Result<Vec<NormalizedTerm>, Self::Error>;
}

#[derive(Debug, Eq, PartialEq)]
pub struct Term {
    pub bytes: Vec<u8>,
    pub frequency: usize,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct TermBatch {
    pub terms: Vec<Term>,
    pub document_length: usize,
}

impl AnalyzerConfig {
    pub fn analyze<T: TextSemantics>(
        self,
        input: &[u8],
        text: &mut T,
    ) -> Result<TermBatch, AnalysisError<T::Error>> {
        if input.is_empty() {
            return Ok(TermBatch::default());
        }
        let mut spans = Vec::new();
        let (english_case, filter) = match self.kind {
            AnalyzerKind::Space { min, max } => {
                segment::space(
                    &text
                        .characters(input)
                        .map_err(AnalysisError::TextSemantics)?,
                    min,
                    max,
                    &mut spans,
                );
                (false, true)
            }
            AnalyzerKind::English { min, max } => {
                segment::english(
                    &text
                        .characters(input)
                        .map_err(AnalysisError::TextSemantics)?,
                    min,
                    max,
                    &mut spans,
                );
                (true, true)
            }
            AnalyzerKind::Ngram { min, max } => {
                segment::ngrams(
                    &text
                        .characters(input)
                        .map_err(AnalysisError::TextSemantics)?,
                    min,
                    max,
                    &mut spans,
                );
                (false, false)
            }
            AnalyzerKind::Ik { smart } => {
                let input =
                    std::str::from_utf8(input).map_err(|_| AnalysisError::InvalidEncoding)?;
                ik::segment(input, smart, &mut spans);
                (false, false)
            }
        };

        let mut batch = TermBatch::default();
        if spans.is_empty() {
            return Ok(batch);
        }
        let stop_words = if filter { STOP_WORDS } else { &[] };
        let mut indices = HashMap::new();
        for term in text
            .normalize(input, &spans, english_case, stop_words)
            .map_err(AnalysisError::TextSemantics)?
        {
            if term.stop_key < stop_words.len() {
                continue;
            }
            let index = *indices.entry(term.equality_key).or_insert_with(|| {
                batch.terms.push(Term {
                    bytes: Vec::new(),
                    frequency: 0,
                });
                batch.terms.len() - 1
            });
            batch.terms[index].bytes = term.bytes;
            batch.terms[index].frequency += 1;
            batch.document_length += 1;
        }
        Ok(batch)
    }
}
