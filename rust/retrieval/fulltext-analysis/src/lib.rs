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
mod utf8mb4;

pub use config::{AnalyzerConfig, ConfigError, Parser, ParserPropertyValue};

use std::collections::{HashMap, TryReserveError};
use std::ops::Range;

use config::AnalyzerKind;
use sql_types::{CharacterSet, TextCollation};

const STOP_WORDS: &[&[u8]] = &[
    b"a", b"about", b"an", b"are", b"as", b"at", b"be", b"by", b"com", b"de", b"en", b"for",
    b"from", b"how", b"i", b"in", b"is", b"it", b"la", b"of", b"on", b"or", b"that", b"the",
    b"this", b"to", b"und", b"was", b"what", b"when", b"where", b"who", b"will", b"with", b"www",
];

const MAX_ASCII_STOP_WORD_BYTES: usize = {
    let mut words = STOP_WORDS;
    let mut longest = 0;
    while let Some((word, rest)) = words.split_first() {
        if word.len() > longest {
            longest = word.len();
        }
        words = rest;
    }
    longest
};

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
    /// Keys remain stable across all batches of this document.
    pub equality_key: usize,
    pub is_stopword: bool,
}

pub struct NormalizedBatch {
    pub bytes: Vec<u8>,
    pub terms: Vec<NormalizedTerm>,
}

#[derive(Debug)]
pub enum AnalysisError<E> {
    UnsupportedCharset,
    InvalidEncoding,
    Allocation,
    TextSemantics(E),
}

#[derive(Debug, Eq, PartialEq)]
pub enum TextError<Interruption> {
    Allocation,
    InvalidToken,
    Interrupted(Interruption),
}

impl<Interruption> From<TryReserveError> for TextError<Interruption> {
    fn from(_: TryReserveError) -> Self {
        Self::Allocation
    }
}

/// Supplies database character and collation semantics for one document.
pub trait TextSemantics {
    type Error;

    /// Reserve temporary segmentation memory and check for interruption.
    fn reserve_workspace(&mut self, _bytes: usize) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Decode at most `limit` complete units, starting at a character boundary.
    /// Offsets are relative to the given slice.
    fn characters(&mut self, text: &[u8], limit: usize) -> Result<Vec<Character>, Self::Error>;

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

const CHARACTER_BATCH: usize = 1024;
const TERM_BATCH: usize = 256;
const TERM_BATCH_BYTES: usize = 64 * 1024;

struct Terms<'a, T> {
    input: &'a [u8],
    text: &'a mut T,
    stop_words: &'static [&'static [u8]],
    english_length: Option<std::ops::RangeInclusive<usize>>,
    spans: Vec<Range<usize>>,
    span_bytes: usize,
    indices: HashMap<usize, usize>,
    batch: TermBatch,
}

impl<T: TextSemantics> Terms<'_, T> {
    fn add(&mut self, span: Range<usize>) -> Result<(), AnalysisError<T::Error>> {
        if self.spans.len() >= TERM_BATCH
            || self.span_bytes.saturating_add(span.len()) > TERM_BATCH_BYTES
        {
            self.flush()?;
        }
        self.spans
            .try_reserve(1)
            .map_err(|_| AnalysisError::Allocation)?;
        self.span_bytes += span.len();
        self.spans.push(span);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), AnalysisError<T::Error>> {
        if self.spans.is_empty() {
            return Ok(());
        }
        let normalized = self
            .text
            .normalize(self.input, &self.spans, self.stop_words)
            .map_err(AnalysisError::TextSemantics)?;
        for term in normalized.terms {
            let bytes = &normalized.bytes[term.span];
            if self
                .english_length
                .as_ref()
                .is_some_and(|range| !range.contains(&bytes.len()))
                || term.is_stopword
            {
                continue;
            }
            let index = if let Some(&index) = self.indices.get(&term.equality_key) {
                index
            } else {
                self.indices
                    .try_reserve(1)
                    .map_err(|_| AnalysisError::Allocation)?;
                self.batch
                    .terms
                    .try_reserve(1)
                    .map_err(|_| AnalysisError::Allocation)?;
                let index = self.batch.terms.len();
                self.batch.terms.push(Term {
                    bytes: Vec::new(),
                    frequency: 0,
                });
                self.indices.insert(term.equality_key, index);
                index
            };
            let group = &mut self.batch.terms[index];
            if group.bytes != bytes {
                group
                    .bytes
                    .try_reserve(bytes.len().saturating_sub(group.bytes.len()))
                    .map_err(|_| AnalysisError::Allocation)?;
                group.bytes.clear();
                group.bytes.extend_from_slice(bytes);
            }
            group.frequency = group
                .frequency
                .checked_add(1)
                .ok_or(AnalysisError::Allocation)?;
            self.batch.document_length = self
                .batch
                .document_length
                .checked_add(1)
                .ok_or(AnalysisError::Allocation)?;
        }
        self.spans.clear();
        self.span_bytes = 0;
        Ok(())
    }
}

impl AnalyzerConfig {
    /// Analyze text encoded in the character set of the supplied collation.
    pub fn analyze_text<Interruption>(
        self,
        input: &[u8],
        collation: TextCollation,
        check: impl FnMut() -> Result<(), Interruption>,
        reserve: impl FnMut(usize) -> Result<(), Interruption>,
    ) -> Result<TermBatch, AnalysisError<TextError<Interruption>>> {
        let charset = collation.character_set();
        self.validate_charset(charset)
            .map_err(|_| AnalysisError::UnsupportedCharset)?;
        match charset {
            CharacterSet::Utf8mb4 => {
                self.analyze(input, &mut utf8mb4::Utf8mb4::new(collation, check, reserve))
            }
            CharacterSet::Binary => Err(AnalysisError::UnsupportedCharset),
        }
    }

    pub fn analyze<T: TextSemantics>(
        self,
        input: &[u8],
        text: &mut T,
    ) -> Result<TermBatch, AnalysisError<T::Error>> {
        if input.is_empty() {
            return Ok(TermBatch::default());
        }

        let (english_length, stop_words) = match self.kind {
            AnalyzerKind::English { min, max } => (Some(min..=max), STOP_WORDS),
            AnalyzerKind::Space { .. } => (None, STOP_WORDS),
            _ => (None, &[][..]),
        };
        let mut terms = Terms {
            input,
            text,
            stop_words,
            english_length,
            spans: Vec::new(),
            span_bytes: 0,
            indices: HashMap::new(),
            batch: TermBatch::default(),
        };
        terms
            .spans
            .try_reserve(input.len().min(TERM_BATCH))
            .map_err(|_| AnalysisError::Allocation)?;
        if let AnalyzerKind::Ik { smart } = self.kind {
            let input = std::str::from_utf8(input).map_err(|_| AnalysisError::InvalidEncoding)?;
            ik::segment(input, smart, |step| match step {
                ik::Step::Workspace(bytes) => terms.text.reserve_workspace(bytes)
                    .map_err(AnalysisError::TextSemantics),
                ik::Step::Token(span) => terms.add(span),
            })?;
        } else {
            let mut segmenter = segment::Segmenter::new(self.kind);
            let mut offset = 0;
            'document: while offset < input.len() {
                let characters = terms
                    .text
                    .characters(&input[offset..], CHARACTER_BATCH)
                    .map_err(AnalysisError::TextSemantics)?;
                let consumed = characters.last().map_or(0, |unit| unit.end);
                if consumed == 0 {
                    return Err(AnalysisError::InvalidEncoding);
                }
                for unit in characters {
                    if !segmenter.push(unit, offset, &mut |span| terms.add(span))? {
                        break 'document;
                    }
                }
                offset += consumed;
            }
            segmenter.finish(&mut |span| terms.add(span))?;
        }
        terms.flush()?;
        Ok(terms.batch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;

    #[derive(Default)]
    struct Ascii {
        keys: HashMap<Vec<u8>, usize>,
        longest_scan: usize,
        longest_normalization: usize,
    }

    impl TextSemantics for Ascii {
        type Error = Infallible;

        fn characters(&mut self, text: &[u8], limit: usize) -> Result<Vec<Character>, Self::Error> {
            let text = &text[..text.len().min(limit)];
            self.longest_scan = self.longest_scan.max(text.len());
            Ok(text
                .iter()
                .copied()
                .enumerate()
                .map(|(start, byte)| {
                    let alnum = byte.is_ascii_alphanumeric().then_some(start);
                    Character {
                        start,
                        end: start + 1,
                        word: alnum.is_some() || byte == b'_' || byte == 0x80,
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
            stop_words: &[&[u8]],
        ) -> Result<NormalizedBatch, Self::Error> {
            let mut bytes = Vec::new();
            self.longest_normalization = self.longest_normalization.max(spans.len());
            let terms = spans
                .iter()
                .map(|span| {
                    let word = text[span.clone()].to_ascii_lowercase();
                    let start = bytes.len();
                    bytes.extend_from_slice(&word);
                    let new_id = self.keys.len();
                    // Simulate an accent-insensitive comparison with unequal bytes.
                    let key = word
                        .iter()
                        .map(|&b| if b == 0x80 { b'a' } else { b })
                        .collect();
                    NormalizedTerm {
                        span: start..bytes.len(),
                        equality_key: *self.keys.entry(key).or_insert(new_id),
                        is_stopword: stop_words.binary_search(&word.as_slice()).is_ok(),
                    }
                })
                .collect();
            Ok(NormalizedBatch { bytes, terms })
        }
    }

    #[test]
    fn space_counts_repeated_terms_after_filtering_and_folding() {
        let config = AnalyzerConfig::parse(Parser::Space, b"").unwrap();
        let batch = config
            .analyze(
                b"The CANDIDATE and candidate of FOUND",
                &mut Ascii::default(),
            )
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
        let config = AnalyzerConfig::parse(Parser::NgramRange, b"").unwrap();
        let batch = config.analyze(b"Abab ab", &mut Ascii::default()).unwrap();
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
    fn long_ngram_range_keeps_bounded_batches_and_latest_representative() {
        let config = AnalyzerConfig::parse(
            Parser::NgramRange,
            br#"{"min_ngram_size":1,"max_ngram_size":16}"#,
        )
        .unwrap();
        let mut bytes = vec![b'a'; 10_000];
        bytes[9999] = 0x80;
        let mut text = Ascii::default();
        let batch = config.analyze(&bytes, &mut text).unwrap();
        assert_eq!(text.longest_scan, CHARACTER_BATCH);
        assert_eq!(text.longest_normalization, TERM_BATCH);
        assert_eq!(batch.terms.len(), 16);
        assert_eq!(
            batch.document_length,
            (1..=16).map(|len| 10_001 - len).sum::<usize>()
        );
        for (index, term) in batch.terms.iter().enumerate() {
            assert_eq!(term.frequency, 10_000 - index);
            assert_eq!(term.bytes.len(), index + 1);
            assert_eq!(term.bytes[index], 0x80);
        }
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
