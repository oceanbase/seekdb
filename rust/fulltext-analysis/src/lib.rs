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
    b"this", b"to", b"und", b"was", b"what", b"when", b"where", b"who", b"will", b"with", b"www",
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
    pub span: Range<usize>,
    /// Terms in a document share a key exactly when their collation compares equal.
    pub equality_key: usize,
    /// An index into the supplied stopword list, or its length on a miss.
    /// None means these bytes are ASCII under the stopword collation.
    pub stop_key: Option<usize>,
}

pub struct NormalizedBatch {
    pub bytes: Vec<u8>,
    pub terms: Vec<NormalizedTerm>,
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
        stop_words: &[&[u8]],
    ) -> Result<NormalizedBatch, Self::Error>;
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
        let (english_length, filter) = match self.kind {
            AnalyzerKind::Space { min, max } => {
                segment::space(
                    &text
                        .characters(input)
                        .map_err(AnalysisError::TextSemantics)?,
                    min,
                    max,
                    &mut spans,
                );
                (None, true)
            }
            AnalyzerKind::English { min, max } => {
                segment::english(
                    &text
                        .characters(input)
                        .map_err(AnalysisError::TextSemantics)?,
                    &mut spans,
                );
                (Some(min..=max), true)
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
                (None, false)
            }
            AnalyzerKind::Ik { smart } => {
                let input =
                    std::str::from_utf8(input).map_err(|_| AnalysisError::InvalidEncoding)?;
                ik::segment(input, smart, &mut spans);
                (None, false)
            }
        };

        let mut batch = TermBatch::default();
        if spans.is_empty() {
            return Ok(batch);
        }
        let stop_words = if filter { STOP_WORDS } else { &[] };
        let normalized = text
            .normalize(input, &spans, stop_words)
            .map_err(AnalysisError::TextSemantics)?;
        let mut indices = HashMap::new();
        let mut groups: Vec<(Range<usize>, usize)> = Vec::new();
        for term in normalized.terms {
            let bytes = &normalized.bytes[term.span.clone()];
            if english_length
                .as_ref()
                .is_some_and(|range| !range.contains(&bytes.len()))
                || filter
                    && match term.stop_key {
                        Some(key) => key < stop_words.len(),
                        None => is_ascii_stopword(bytes),
                    }
            {
                continue;
            }
            let index = *indices.entry(term.equality_key).or_insert_with(|| {
                groups.push((0..0, 0));
                groups.len() - 1
            });
            groups[index].0 = term.span;
            groups[index].1 += 1;
            batch.document_length += 1;
        }
        batch.terms = groups
            .into_iter()
            .map(|(span, frequency)| Term {
                bytes: normalized.bytes[span].to_vec(),
                frequency,
            })
            .collect();
        Ok(batch)
    }
}

fn is_ascii_stopword(bytes: &[u8]) -> bool {
    let mut lowercase = [0; 5];
    if bytes.len() > lowercase.len() {
        return false;
    }
    let word = &mut lowercase[..bytes.len()];
    word.copy_from_slice(bytes);
    word.make_ascii_lowercase();
    STOP_WORDS.binary_search(&&*word).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;

    struct Ascii;

    impl TextSemantics for Ascii {
        type Error = Infallible;

        fn characters(&mut self, text: &[u8]) -> Result<Vec<Character>, Self::Error> {
            Ok(text
                .iter()
                .copied()
                .enumerate()
                .map(|(start, byte)| {
                    let alnum = byte.is_ascii_alphanumeric().then_some(start);
                    Character {
                        start,
                        end: start + 1,
                        word: alnum.is_some() || byte == b'_',
                        english_delimiter: byte.is_ascii_whitespace()
                            || byte.is_ascii_punctuation(),
                        first_alnum: alnum,
                        last_alnum: alnum,
                        valid: true,
                    }
                })
                .collect())
        }

        fn normalize(
            &mut self,
            text: &[u8],
            spans: &[Range<usize>],
            _stop_words: &[&[u8]],
        ) -> Result<NormalizedBatch, Self::Error> {
            let mut bytes = Vec::new();
            let mut keys = HashMap::new();
            let terms = spans
                .iter()
                .enumerate()
                .map(|(index, span)| {
                    let word = text[span.clone()].to_ascii_lowercase();
                    let start = bytes.len();
                    bytes.extend_from_slice(&word);
                    NormalizedTerm {
                        span: start..bytes.len(),
                        equality_key: *keys.entry(word).or_insert(index),
                        stop_key: None,
                    }
                })
                .collect();
            Ok(NormalizedBatch { bytes, terms })
        }
    }

    #[test]
    fn space_counts_repeated_terms_after_filtering_and_folding() {
        let (config, _) = AnalyzerConfig::parse(Parser::Space, b"").unwrap();
        let batch = config
            .analyze(b"The CANDIDATE and candidate of FOUND", &mut Ascii)
            .unwrap();
        assert_eq!(
            batch,
            TermBatch {
                terms: vec![
                    Term {
                        bytes: b"candidate".to_vec(),
                        frequency: 2
                    },
                    Term {
                        bytes: b"and".to_vec(),
                        frequency: 1
                    },
                    Term {
                        bytes: b"found".to_vec(),
                        frequency: 1
                    },
                ],
                document_length: 4,
            }
        );
    }

    #[test]
    fn ngram_range_emits_overlapping_terms_without_crossing_delimiters() {
        let (config, _) = AnalyzerConfig::parse(Parser::NgramRange, b"").unwrap();
        let batch = config.analyze(b"Abab ab", &mut Ascii).unwrap();
        assert_eq!(
            batch,
            TermBatch {
                terms: vec![
                    Term {
                        bytes: b"ab".to_vec(),
                        frequency: 3
                    },
                    Term {
                        bytes: b"aba".to_vec(),
                        frequency: 1
                    },
                    Term {
                        bytes: b"ba".to_vec(),
                        frequency: 1
                    },
                    Term {
                        bytes: b"bab".to_vec(),
                        frequency: 1
                    },
                ],
                document_length: 6,
            }
        );
    }

    #[test]
    fn index_and_tokenize_configuration_reject_inert_dictionary_tables() {
        assert_eq!(
            AnalyzerConfig::parse(Parser::Ik, br#"{"dict_table":"unread_terms"}"#),
            Err(ConfigError::UnsupportedOptions),
        );
        assert_eq!(
            AnalyzerConfig::parse(Parser::NgramRange, br#"{"min_ngram_size":5}"#),
            Err(ConfigError::NgramSizeRange),
        );
    }
}
