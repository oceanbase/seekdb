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
    }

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
        include!("rust/fulltext-analysis/include/charset.h");

        type Charset;

        fn scan(self: &Charset, text: &[u8], units: &mut Vec<Unit>) -> i32;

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

    extern "Rust" {
        type Analysis;

        fn check_parser(name: &[u8]) -> ConfigStatus;
        fn validate_integer_option(name: &[u8], value: i64) -> ConfigStatus;
        fn validate_properties(name: &[u8], json: &[u8], is_utf8mb4: bool) -> ConfigResult;
        fn open_analysis(name: &[u8], json: &[u8]) -> Box<Analysis>;
        fn ready(self: &Analysis) -> bool;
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

fn check_parser(name: &[u8]) -> ffi::ConfigStatus {
    Parser::parse(name).map_or_else(Into::into, |_| ffi::ConfigStatus::Ok)
}

fn validate_integer_option(name: &[u8], value: i64) -> ffi::ConfigStatus {
    crate::config::validate_integer_option(name, value)
        .map_or_else(Into::into, |_| ffi::ConfigStatus::Ok)
}

fn validate_properties(name: &[u8], json: &[u8], is_utf8mb4: bool) -> ffi::ConfigResult {
    match Parser::parse(name).and_then(|parser| {
        parser.validate_charset(is_utf8mb4)?;
        AnalyzerConfig::parse(parser, json)
    }) {
        Ok((_, json)) => ffi::ConfigResult {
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

impl TextSemantics for CharsetAdapter<'_> {
    type Error = i32;

    fn characters(&mut self, text: &[u8]) -> Result<Vec<Character>, Self::Error> {
        let mut units = Vec::new();
        let error = self.0.scan(text, &mut units);
        if error != 0 {
            return Err(error);
        }

        Ok(units
            .into_iter()
            .map(|unit| Character {
                start: unit.start,
                end: unit.end,
                word: unit.word,
                english_delimiter: unit.english_delimiter,
                first_alnum: (unit.first_alnum != usize::MAX).then_some(unit.first_alnum),
                last_alnum: (unit.last_alnum != usize::MAX).then_some(unit.last_alnum),
                valid: unit.valid,
            })
            .collect())
    }

    fn normalize(
        &mut self,
        text: &[u8],
        spans: &[Range<usize>],
        stop_words: &[&[u8]],
    ) -> Result<NormalizedBatch, Self::Error> {
        let spans: Vec<_> = spans
            .iter()
            .map(|span| ffi::Span {
                start: span.start,
                end: span.end,
            })
            .collect();
        let mut stop_text = Vec::new();
        let stop_spans: Vec<_> = stop_words
            .iter()
            .map(|word| {
                let start = stop_text.len();
                stop_text.extend_from_slice(word);
                ffi::Span {
                    start,
                    end: stop_text.len(),
                }
            })
            .collect();
        let mut bytes = Vec::new();
        let mut terms = Vec::new();
        let error = self.0.normalize(
            text,
            &spans,
            &stop_text,
            &stop_spans,
            &mut bytes,
            &mut terms,
        );
        if error != 0 {
            return Err(error);
        }

        Ok(NormalizedBatch {
            bytes,
            terms: terms
                .into_iter()
                .map(|term| NormalizedTerm {
                    span: term.span.start..term.span.end,
                    equality_key: term.equality_key,
                    stop_key: (term.stop_key != usize::MAX).then_some(term.stop_key),
                })
                .collect(),
        })
    }
}

struct Analysis(Option<AnalyzerConfig>);

fn open_analysis(name: &[u8], json: &[u8]) -> Box<Analysis> {
    let config = Parser::parse(name)
        .and_then(|parser| AnalyzerConfig::parse(parser, json))
        .map(|(config, _)| config)
        .ok();
    Box::new(Analysis(config))
}

impl Analysis {
    fn ready(&self) -> bool {
        self.0.is_some()
    }

    fn requires_utf8mb4(&self) -> bool {
        self.0
            .is_some_and(|config| matches!(config.kind, crate::config::AnalyzerKind::Ik { .. }))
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
        };
        let Some(config) = self.0 else { return result };
        match config.analyze(text, &mut CharsetAdapter(charset)) {
            Ok(batch) => {
                result.document_length = batch.document_length;
                result.terms.reserve(batch.terms.len());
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
            Err(AnalysisError::TextSemantics(error)) => result.error = error,
        }
        result
    }
}
