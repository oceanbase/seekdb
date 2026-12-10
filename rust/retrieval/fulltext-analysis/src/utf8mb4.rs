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

use std::collections::{HashMap, TryReserveError};
use std::convert::Infallible;
use std::hash::{BuildHasher, Hasher};
use std::ops::Range;

use sql_types::TextCollation;
use sql_types::collation::{compare, decode_utf8, hash_utf8mb4, utf8mb4};

use crate::{
    AnalysisError, AnalyzerConfig, Character, NormalizedBatch, NormalizedTerm, TermBatch,
    TextSemantics,
};

#[derive(Debug, Eq, PartialEq)]
pub enum NativeTextError<Interruption = Infallible> {
    Allocation,
    InvalidToken,
    Interrupted(Interruption),
}

impl<Interruption> From<TryReserveError> for NativeTextError<Interruption> {
    fn from(_: TryReserveError) -> Self {
        Self::Allocation
    }
}

impl AnalyzerConfig {
    /// Analyze one document or search string in the index's UTF8MB4 collation.
    pub fn analyze_utf8mb4(
        self,
        input: &[u8],
        collation: TextCollation,
    ) -> Result<TermBatch, AnalysisError<NativeTextError>> {
        self.analyze_utf8mb4_with_check(input, collation, || Ok(()))
    }

    /// The caller can interrupt character decoding and token normalization between batches.
    pub fn analyze_utf8mb4_with_check<Interruption>(
        self,
        input: &[u8],
        collation: TextCollation,
        check: impl FnMut() -> Result<(), Interruption>,
    ) -> Result<TermBatch, AnalysisError<NativeTextError<Interruption>>> {
        self.analyze_utf8mb4_with_limits(input, collation, check, |_| Ok(()))
    }

    /// Charge estimated memory for each retained term before storing it.
    pub fn analyze_utf8mb4_with_limits<Interruption>(
        self,
        input: &[u8],
        collation: TextCollation,
        check: impl FnMut() -> Result<(), Interruption>,
        reserve: impl FnMut(usize) -> Result<(), Interruption>,
    ) -> Result<TermBatch, AnalysisError<NativeTextError<Interruption>>> {
        self.analyze(
            input,
            &mut Utf8mb4 {
                collation,
                check,
                reserve,
                by_hash: HashMap::new(),
                representatives: Vec::new(),
            },
        )
    }
}

struct Utf8mb4<Check, Reserve> {
    collation: TextCollation,
    check: Check,
    reserve: Reserve,
    by_hash: HashMap<u64, usize>,
    representatives: Vec<Representative>,
}

struct Representative {
    bytes: Vec<u8>,
    collision: Option<usize>,
}

impl<Check, Reserve> Utf8mb4<Check, Reserve> {
    fn equality_key<Interruption>(
        &mut self,
        bytes: &[u8],
    ) -> Result<usize, NativeTextError<Interruption>>
    where
        Reserve: FnMut(usize) -> Result<(), Interruption>,
    {
        let mut hasher = self.by_hash.hasher().build_hasher();
        hash_utf8mb4(self.collation, bytes, &mut hasher);
        let hash = hasher.finish();
        let collision = self.by_hash.get(&hash).copied();
        let mut candidate = collision;
        while let Some(key) = candidate {
            let found = &self.representatives[key];
            if compare(self.collation, bytes, &found.bytes).is_eq() {
                return Ok(key);
            }
            candidate = found.collision;
        }

        // Include the representative, result term, and both hash indexes.
        // The extra capacity accounts for collection growth between reallocations.
        let term_bytes = 2 * (size_of::<Representative>() + size_of::<crate::Term>()
            + size_of::<(u64, usize)>() + size_of::<(usize, usize)>() + 2);
        (self.reserve)(term_bytes.saturating_add(bytes.len().saturating_mul(3)))
            .map_err(NativeTextError::Interrupted)?;
        let mut copy = Vec::new();
        copy.try_reserve_exact(bytes.len())?;
        copy.extend_from_slice(bytes);
        self.by_hash.try_reserve(1)?;
        self.representatives.try_reserve(1)?;
        let key = self.representatives.len();
        self.representatives.push(Representative {
            bytes: copy,
            collision,
        });
        self.by_hash.insert(hash, key);
        Ok(key)
    }
}

impl<Check, Reserve, Interruption> TextSemantics for Utf8mb4<Check, Reserve>
where
    Check: FnMut() -> Result<(), Interruption>,
    Reserve: FnMut(usize) -> Result<(), Interruption>,
{
    type Error = NativeTextError<Interruption>;

    fn reserve_workspace(&mut self, bytes: usize) -> Result<(), Self::Error> {
        (self.check)().map_err(NativeTextError::Interrupted)?;
        (self.reserve)(bytes).map_err(NativeTextError::Interrupted)
    }

    fn characters(&mut self, text: &[u8], limit: usize) -> Result<Vec<Character>, Self::Error> {
        (self.check)().map_err(NativeTextError::Interrupted)?;
        let mut characters = Vec::new();
        characters.try_reserve(text.len().min(limit))?;
        let mut start = 0;
        while start < text.len() && characters.len() < limit {
            let rest = &text[start..];
            let lead = rest[0];
            // The charset obtains width from the leading byte and classifies the
            // decoded code point separately. An incomplete unit consumes its
            // remaining bytes unless the lead byte itself is illegal.
            let width = match lead {
                0..=0x7f => 1,
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => 0,
            };
            let valid = width != 0 && width <= rest.len();
            let consumed = if valid {
                width
            } else if width > rest.len() && lead < 0xf5 {
                rest.len()
            } else {
                1
            };
            let end = start + consumed;
            let decoded_alnum =
                decode_utf8(rest).is_some_and(|(code, _)| utf8mb4::is_alphanumeric(code));
            let (first_alnum, last_alnum) = if valid {
                let mut positions =
                    text[start..end]
                        .iter()
                        .copied()
                        .enumerate()
                        .filter_map(|(index, byte)| {
                            utf8mb4::byte_is_alphanumeric(byte).then_some(start + index)
                        });
                let first = positions.next();
                (first, positions.next_back().or(first))
            } else {
                (None, None)
            };
            characters.push(Character {
                start,
                end,
                word: decoded_alnum || lead == b'_',
                english_delimiter: utf8mb4::byte_is_space_control_or_punctuation(lead),
                first_alnum,
                last_alnum,
                valid,
            });
            start = end;
        }
        Ok(characters)
    }

    fn normalize(
        &mut self,
        text: &[u8],
        spans: &[Range<usize>],
        stop_words: &[&[u8]],
    ) -> Result<NormalizedBatch, Self::Error> {
        (self.check)().map_err(NativeTextError::Interrupted)?;
        let capacity = spans
            .iter()
            .try_fold(0usize, |total, span| total.checked_add(span.len()))
            .ok_or(NativeTextError::Allocation)?;
        let mut bytes = Vec::new();
        let mut terms = Vec::new();
        bytes.try_reserve(capacity)?;
        terms.try_reserve(spans.len())?;
        for span in spans {
            let start = bytes.len();
            append_lowercase(&mut bytes, &text[span.clone()]);
            if start == bytes.len() {
                return Err(NativeTextError::InvalidToken);
            }
            let encoded = start..bytes.len();
            let term = &bytes[encoded.clone()];
            let stop_key = if stop_words.is_empty() || term.is_ascii() {
                None
            } else {
                Some(
                    stop_words
                        .iter()
                        .position(|stop| {
                            compare(TextCollation::Utf8mb4GeneralCi, term, stop).is_eq()
                        })
                        .unwrap_or(stop_words.len()),
                )
            };
            terms.push(NormalizedTerm {
                span: encoded,
                equality_key: self.equality_key(term)?,
                stop_key,
            });
        }
        Ok(NormalizedBatch { bytes, terms })
    }
}

fn append_lowercase(output: &mut Vec<u8>, mut source: &[u8]) {
    if source.is_ascii() {
        output.extend(source.iter().map(u8::to_ascii_lowercase));
        return;
    }

    let end = output.len() + source.len();
    while let Some((code, width)) = decode_utf8(source) {
        let mut buffer = [0; 4];
        let bytes = if let Some(lowercase) = char::from_u32(utf8mb4::lowercase(code)) {
            lowercase.encode_utf8(&mut buffer).as_bytes()
        } else {
            // UTF8MB4 storage permits encoded surrogates. They have no case mapping.
            &source[..width]
        };
        if bytes.len() > end - output.len() {
            break;
        }
        output.extend_from_slice(bytes);
        source = &source[width..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ik_checks_workspace_budget_before_collecting_terms() {
        let config = AnalyzerConfig::parse(crate::Parser::Ik, b"{}").unwrap();
        let result = config.analyze_utf8mb4_with_limits(
            "中华人民共和国".as_bytes(),
            TextCollation::Utf8mb4GeneralCi,
            || Ok(()),
            |bytes| if bytes > 128 { Err("workspace limit") } else { Ok(()) },
        );
        assert!(matches!(
            result,
            Err(AnalysisError::TextSemantics(NativeTextError::Interrupted("workspace limit")))
        ));
    }
    use crate::{Parser, Term};
    use TextCollation::{Utf8mb4Bin, Utf8mb4GeneralCi, Utf8mb4UnicodeCi};

    #[test]
    fn interrupt_tokenization_between_batches() {
        let document = "database engine ".repeat(1024);
        let config = AnalyzerConfig::parse(Parser::Space, b"").unwrap();
        let mut batches = 0;
        let result = config.analyze_utf8mb4_with_check(
            document.as_bytes(),
            TextCollation::Utf8mb4GeneralCi,
            || {
                batches += 1;
                if batches < 3 {
                    Ok(())
                } else {
                    Err("cancelled")
                }
            },
        );
        assert!(matches!(
            result,
            Err(AnalysisError::TextSemantics(NativeTextError::Interrupted(
                "cancelled"
            )))
        ));
        assert_eq!(batches, 3);
    }

    fn analyze(parser: Parser, collation: TextCollation, text: &str, props: &[u8]) -> TermBatch {
        AnalyzerConfig::parse(parser, props)
            .unwrap()
            .analyze_utf8mb4(text.as_bytes(), collation)
            .unwrap()
    }

    fn term(word: &str, frequency: usize) -> Term {
        Term {
            bytes: word.as_bytes().to_vec(),
            frequency,
        }
    }

    #[test]
    fn space_combines_general_ci_tokens_and_uses_general_ci_stopwords() {
        let batch = analyze(
            Parser::Space,
            Utf8mb4GeneralCi,
            "DATABASE databáse thé 资料库；资料库 TOP_K",
            b"",
        );
        assert_eq!(
            batch,
            TermBatch {
                terms: vec![term("databáse", 2), term("资料库", 2), term("top_k", 1)],
                document_length: 5,
            }
        );
        let batch = analyze(Parser::Space, Utf8mb4Bin, "Café CAFE thé", b"");
        assert_eq!(batch.terms, vec![term("café", 1), term("cafe", 1)]);
        assert_eq!(batch.document_length, 2);
    }

    #[test]
    fn lowercase_and_word_boundaries_follow_database_character_tables() {
        let text = "İSTANBUL𐐀DATABASE";
        for collation in [Utf8mb4GeneralCi, Utf8mb4Bin, Utf8mb4UnicodeCi] {
            let batch = analyze(Parser::Space, collation, text, b"");
            assert_eq!(batch.terms, vec![term("istanbul", 1), term("database", 1)]);
            assert_eq!(batch.document_length, 2);
        }
    }

    #[test]
    fn beng_splits_ascii_underscore_and_keeps_multibyte_words() {
        let batch = analyze(Parser::English, Utf8mb4GeneralCi, "FoO_bar Café FOO", b"");
        assert_eq!(
            batch.terms,
            vec![term("foo", 2), term("bar", 1), term("café", 1)]
        );
        assert_eq!(batch.document_length, 4);
    }

    #[test]
    fn ngram_range_keeps_frequency_and_cjk_boundaries() {
        let batch = analyze(Parser::NgramRange, Utf8mb4GeneralCi, "数据库，数据", b"");
        assert_eq!(
            batch.terms,
            vec![term("数据", 2), term("数据库", 1), term("据库", 1)]
        );
        assert_eq!(batch.document_length, 4);
    }

    #[test]
    fn ik_smart_and_max_word_use_the_existing_dictionaries() {
        let input = "中华人民共和国人民大会堂";
        let smart = analyze(Parser::Ik, Utf8mb4GeneralCi, input, b"");
        let mut words = smart.terms;
        words.sort_unstable_by(|left, right| left.bytes.cmp(&right.bytes));
        assert_eq!(
            words,
            vec![term("中华人民共和国", 1), term("人民大会堂", 1)]
        );
        assert_eq!(smart.document_length, 2);

        let max_word = analyze(
            Parser::Ik,
            Utf8mb4GeneralCi,
            input,
            br#"{"ik_mode":"max_word"}"#,
        );
        assert_eq!(max_word.terms.len(), 14);
        assert!(max_word.terms.contains(&term("大会堂", 1)));
        assert!(max_word.terms.contains(&term("中华人民共和国", 1)));
    }

    #[test]
    fn unicode_ci_folds_equivalent_words_across_analysis_batches() {
        let text = "Straße STRASSE ".repeat(600);
        let result = analyze(Parser::Space, Utf8mb4UnicodeCi, &text, b"");
        assert_eq!(result.terms, vec![term("strasse", 1200)]);
        assert_eq!(result.document_length, 1200);
    }
}
