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

use crate::{
    AnalysisError, AnalyzerConfig, Character, ConfigError, NormalizedBatch, NormalizedTerm, Parser,
    TextSemantics,
};

#[cxx::bridge(namespace = "oceanbase::fulltext_analysis")]
mod ffi {
    struct Unit {
        start: usize,
        end: usize,
        word: bool,
        english_delimiter: bool,
        first_alnum: usize,
        last_alnum: usize,
        valid: bool,
    }

    struct Span {
        start: usize,
        end: usize,
    }

    struct EncodedTerm {
        span: Span,
        equality_key: usize,
        stop_key: usize,
    }

    struct OutputTerm {
        span: Span,
        frequency: usize,
    }

    struct Output {
        bytes: Vec<u8>,
        terms: Vec<OutputTerm>,
        document_length: usize,
        error: i32,
        invalid_encoding: bool,
        allocation_failed: bool,
    }

    #[repr(u8)]
    enum ParserKind {
        Unknown,
        Space,
        English,
        Ngram,
        NgramRange,
        Ik,
    }

    #[repr(u8)]
    enum ConfigStatus {
        Ok,
        UnknownParser,
        InvalidOptions,
        UnsupportedOptions,
        MinTokenSize,
        MaxTokenSize,
        TokenSizeRange,
        NgramTokenSize,
        MinNgramSize,
        MaxNgramSize,
        NgramSizeRange,
        IkMode,
        IkCharset,
    }

    struct ConfigResult {
        status: ConfigStatus,
        json: String,
    }

    unsafe extern "C++" {
        include!("rust/retrieval/fulltext-analysis/include/charset.h");

        type Charset;

        fn case_expansion(self: &Charset) -> usize;
        fn scan(self: &Charset, text: &[u8], limit: usize, units: &mut Vec<Unit>) -> i32;

        fn normalize(
            self: &Charset,
            text: &[u8],
            spans: &[Span],
            stop_text: &[u8],
            stop_spans: &[Span],
            bytes: &mut Vec<u8>,
            terms: &mut Vec<EncodedTerm>,
        ) -> i32;
    }

    impl Box<Analysis> {}

    extern "Rust" {
        type Analysis;

        fn parse_parser(name: &[u8]) -> ParserKind;
        fn validate_integer_option(name: &[u8], value: i64) -> ConfigStatus;
        fn normalize_ddl_properties(
            parser: ParserKind,
            json: &[u8],
            is_utf8mb4: bool,
        ) -> ConfigResult;
        fn open_analysis(
            parser: ParserKind,
            json: &[u8],
            status: &mut ConfigStatus,
        ) -> *mut Analysis;
        fn requires_utf8mb4(self: &Analysis) -> bool;
        fn same_config(self: &Analysis, other: &Analysis) -> bool;
        fn analyze(self: &Analysis, text: &[u8], charset: &Charset) -> Output;
    }
}

impl From<ConfigError> for ffi::ConfigStatus {
    fn from(error: ConfigError) -> Self {
        match error {
            ConfigError::UnknownParser => Self::UnknownParser,
            ConfigError::InvalidOptions => Self::InvalidOptions,
            ConfigError::UnsupportedOptions => Self::UnsupportedOptions,
            ConfigError::MinTokenSize => Self::MinTokenSize,
            ConfigError::MaxTokenSize => Self::MaxTokenSize,
            ConfigError::TokenSizeRange => Self::TokenSizeRange,
            ConfigError::NgramTokenSize => Self::NgramTokenSize,
            ConfigError::MinNgramSize => Self::MinNgramSize,
            ConfigError::MaxNgramSize => Self::MaxNgramSize,
            ConfigError::NgramSizeRange => Self::NgramSizeRange,
            ConfigError::IkMode => Self::IkMode,
            ConfigError::IkCharset => Self::IkCharset,
        }
    }
}

fn parse_parser(name: &[u8]) -> ffi::ParserKind {
    use ffi::ParserKind;
    match Parser::parse(name) {
        Ok(Parser::Space) => ParserKind::Space,
        Ok(Parser::English) => ParserKind::English,
        Ok(Parser::Ngram) => ParserKind::Ngram,
        Ok(Parser::NgramRange) => ParserKind::NgramRange,
        Ok(Parser::Ik) => ParserKind::Ik,
        Err(_) => ParserKind::Unknown,
    }
}

impl TryFrom<ffi::ParserKind> for Parser {
    type Error = ConfigError;

    fn try_from(kind: ffi::ParserKind) -> Result<Self, Self::Error> {
        use ffi::ParserKind;
        match kind {
            ParserKind::Space => Ok(Self::Space),
            ParserKind::English => Ok(Self::English),
            ParserKind::Ngram => Ok(Self::Ngram),
            ParserKind::NgramRange => Ok(Self::NgramRange),
            ParserKind::Ik => Ok(Self::Ik),
            _ => Err(ConfigError::UnknownParser),
        }
    }
}

fn validate_integer_option(name: &[u8], value: i64) -> ffi::ConfigStatus {
    crate::config::validate_integer_option(name, value)
        .map_or_else(Into::into, |_| ffi::ConfigStatus::Ok)
}

fn normalize_ddl_properties(
    parser: ffi::ParserKind,
    json: &[u8],
    is_utf8mb4: bool,
) -> ffi::ConfigResult {
    match Parser::try_from(parser).and_then(|parser| {
        parser.validate_charset(is_utf8mb4)?;
        AnalyzerConfig::normalize_ddl(parser, json)
    }) {
        Ok(json) => ffi::ConfigResult {
            status: ffi::ConfigStatus::Ok,
            json,
        },
        Err(error) => ffi::ConfigResult {
            status: error.into(),
            json: String::new(),
        },
    }
}

struct CharsetAdapter<'a>(&'a ffi::Charset);

enum AdapterError {
    Database(i32),
    Allocation,
}

impl From<std::collections::TryReserveError> for AdapterError {
    fn from(_: std::collections::TryReserveError) -> Self {
        Self::Allocation
    }
}

impl TextSemantics for CharsetAdapter<'_> {
    type Error = AdapterError;

    fn characters(&mut self, text: &[u8], limit: usize) -> Result<Vec<Character>, Self::Error> {
        let mut units = Vec::new();
        units.try_reserve(text.len().min(limit))?;
        let error = self.0.scan(text, limit, &mut units);
        if error != 0 {
            return Err(AdapterError::Database(error));
        }

        let mut characters = Vec::new();
        characters.try_reserve(units.len())?;
        characters.extend(units.into_iter().map(|unit| Character {
            start: unit.start,
            end: unit.end,
            word: unit.word,
            english_delimiter: unit.english_delimiter,
            first_alnum: (unit.first_alnum != usize::MAX).then_some(unit.first_alnum),
            last_alnum: (unit.last_alnum != usize::MAX).then_some(unit.last_alnum),
            valid: unit.valid,
        }));
        Ok(characters)
    }

    fn normalize(
        &mut self,
        text: &[u8],
        spans: &[Range<usize>],
        stop_words: &[&[u8]],
    ) -> Result<NormalizedBatch, Self::Error> {
        let capacity = spans
            .iter()
            .try_fold(0usize, |total, span| total.checked_add(span.len()))
            .and_then(|total| total.checked_mul(self.0.case_expansion()))
            .ok_or(AdapterError::Allocation)?;
        let mut offsets = Vec::new();
        offsets.try_reserve(spans.len())?;
        offsets.extend(spans.iter().map(|span| ffi::Span {
            start: span.start,
            end: span.end,
        }));
        let mut stop_text = Vec::new();
        let mut stop_spans = Vec::new();
        stop_text.try_reserve(stop_words.iter().map(|word| word.len()).sum())?;
        stop_spans.try_reserve(stop_words.len())?;
        for word in stop_words {
            let start = stop_text.len();
            stop_text.extend_from_slice(word);
            stop_spans.push(ffi::Span {
                start,
                end: stop_text.len(),
            });
        }
        let mut bytes = Vec::new();
        let mut terms = Vec::new();
        bytes.try_reserve(capacity)?;
        terms.try_reserve(offsets.len())?;
        let error = self.0.normalize(
            text,
            &offsets,
            &stop_text,
            &stop_spans,
            &mut bytes,
            &mut terms,
        );
        if error != 0 {
            return Err(AdapterError::Database(error));
        }

        let mut normalized = Vec::new();
        normalized.try_reserve(terms.len())?;
        normalized.extend(terms.into_iter().map(|term| NormalizedTerm {
            span: term.span.start..term.span.end,
            equality_key: term.equality_key,
            stop_key: (term.stop_key != usize::MAX).then_some(term.stop_key),
        }));
        Ok(NormalizedBatch {
            bytes,
            terms: normalized,
        })
    }
}

struct Analysis(AnalyzerConfig);

// On success the caller owns the returned box. A failure returns null and its status.
fn open_analysis(
    parser: ffi::ParserKind,
    json: &[u8],
    status: &mut ffi::ConfigStatus,
) -> *mut Analysis {
    match Parser::try_from(parser).and_then(|parser| AnalyzerConfig::parse(parser, json)) {
        Ok(config) => {
            *status = ffi::ConfigStatus::Ok;
            Box::into_raw(Box::new(Analysis(config)))
        }
        Err(error) => {
            *status = error.into();
            std::ptr::null_mut()
        }
    }
}

impl Analysis {
    fn requires_utf8mb4(&self) -> bool {
        matches!(self.0.kind, crate::config::AnalyzerKind::Ik { .. })
    }

    fn same_config(&self, other: &Self) -> bool {
        self.0 == other.0
    }

    fn analyze(&self, text: &[u8], charset: &ffi::Charset) -> ffi::Output {
        let mut result = ffi::Output {
            bytes: Vec::new(),
            terms: Vec::new(),
            document_length: 0,
            error: 0,
            invalid_encoding: false,
            allocation_failed: false,
        };
        match self.0.analyze(text, &mut CharsetAdapter(charset)) {
            Ok(batch) => {
                let bytes = batch
                    .terms
                    .iter()
                    .try_fold(0usize, |total, term| total.checked_add(term.bytes.len()));
                if bytes.is_none_or(|bytes| result.bytes.try_reserve(bytes).is_err())
                    || result.terms.try_reserve(batch.terms.len()).is_err()
                {
                    result.allocation_failed = true;
                    return result;
                }
                result.document_length = batch.document_length;
                for term in batch.terms {
                    let start = result.bytes.len();
                    result.bytes.extend_from_slice(&term.bytes);
                    result.terms.push(ffi::OutputTerm {
                        span: ffi::Span {
                            start,
                            end: result.bytes.len(),
                        },
                        frequency: term.frequency,
                    });
                }
            }
            Err(AnalysisError::InvalidEncoding) => result.invalid_encoding = true,
            Err(
                AnalysisError::Allocation | AnalysisError::TextSemantics(AdapterError::Allocation),
            ) => {
                result.allocation_failed = true;
            }
            Err(AnalysisError::TextSemantics(AdapterError::Database(error))) => {
                result.error = error
            }
        }
        result
    }
}
