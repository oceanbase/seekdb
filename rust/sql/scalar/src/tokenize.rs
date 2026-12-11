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

use std::borrow::Cow;

use fulltext_analysis::{
    AnalysisError, AnalyzerConfig, ConfigError, Parser, TermBatch, TextError,
};
use json::construction::{BuildError, ContainerBuilder, Scalar};
use json::{BinaryDocument, BinaryError, BinaryValue, DuplicatePolicy, JsonType, ParseOptions};
use sql_types::{SqlCollation, TextCollation};

use crate::{Error, ExecControl, Value, ValueRef};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TokenizeError {
    ArgumentCount,
    InvalidArgument,
    UnknownParser,
    InvalidEncoding,
    UnsupportedCharset,
    InvalidJson,
    JsonDepth,
    OptionsArray,
    UnknownOption,
    OutputMode,
    Case,
    Stopwords,
    ParserArguments,
    UnsupportedParserOptions(Parser),
    ParserConfig(ConfigError),
    Allocation,
    JsonConstruction,
}

impl From<TokenizeError> for Error {
    fn from(error: TokenizeError) -> Self {
        Self::Tokenize(error)
    }
}

impl From<BinaryError> for TokenizeError {
    fn from(_: BinaryError) -> Self {
        Self::InvalidJson
    }
}

impl From<BuildError> for TokenizeError {
    fn from(error: BuildError) -> Self {
        match error {
            BuildError::Allocation => Self::Allocation,
            BuildError::Depth => Self::JsonDepth,
            _ => Self::JsonConstruction,
        }
    }
}

pub(super) fn evaluate(
    input: ValueRef<'_>,
    parser_name: Option<ValueRef<'_>>,
    config: Option<ValueRef<'_>>,
    control: ExecControl<'_>,
) -> Result<Value, Error> {
    let (text, collation) = input_text(input)?;
    let parser = parser_for(parser_name)?;
    let options = Options::parse(config)?;
    let analyzer =
        AnalyzerConfig::parse(parser, &options.properties).map_err(|error| match error {
            ConfigError::UnsupportedOptions => TokenizeError::UnsupportedParserOptions(parser),
            other => TokenizeError::ParserConfig(other),
        })?;
    let words = analyzer
        .analyze_text(text, collation, || control.check(), |_| Ok(()))
        .map_err(|error| match error {
            AnalysisError::UnsupportedCharset => Error::Tokenize(TokenizeError::UnsupportedCharset),
            AnalysisError::Allocation
            | AnalysisError::TextSemantics(TextError::Allocation) => {
                Error::Tokenize(TokenizeError::Allocation)
            }
            AnalysisError::InvalidEncoding
            | AnalysisError::TextSemantics(TextError::InvalidToken) => {
                Error::Tokenize(TokenizeError::InvalidEncoding)
            }
            AnalysisError::TextSemantics(TextError::Interrupted(reason)) => {
                Error::Interrupted(reason)
            }
        })?;
    Ok(encode_result(words, options.all)?)
}

fn input_text(input: ValueRef<'_>) -> Result<(&[u8], TextCollation), TokenizeError> {
    match input {
        ValueRef::Text(bytes, ty) => match ty.collation {
            SqlCollation::Supported(collation) => Ok((bytes, collation)),
            SqlCollation::Other(_) => Err(TokenizeError::UnsupportedCharset),
        },
        ValueRef::Null => Ok((&[], TextCollation::Utf8mb4GeneralCi)),
        ValueRef::Binary(_) => Err(TokenizeError::UnsupportedCharset),
        _ => Err(TokenizeError::InvalidArgument),
    }
}

fn encode_result(words: TermBatch, all: bool) -> Result<Value, TokenizeError> {
    // The result follows first occurrence order. The C++ implementation
    // used the iteration order of a hash table sized by the input length.
    let mut tokens = ContainerBuilder::array();
    for term in words.terms {
        if all {
            let mut frequency = ContainerBuilder::object();
            frequency.insert_owned(&term.bytes, signed_count(term.frequency)?)?;
            tokens.append_owned(finish(&frequency)?)?;
        } else {
            tokens.append_owned(Scalar::String(&term.bytes).encode()?)?;
        }
    }
    let tokens = finish(&tokens)?;
    let data = if all {
        let mut result = ContainerBuilder::object();
        result.insert_owned(b"tokens", tokens)?;
        result.insert_owned(b"doc_len", signed_count(words.document_length)?)?;
        finish(&result)?
    } else {
        tokens
    };
    Ok(Value::Json(data.into()))
}

fn signed_count(count: usize) -> Result<Vec<u8>, TokenizeError> {
    let count = i64::try_from(count).map_err(|_| TokenizeError::JsonConstruction)?;
    Ok(Scalar::Signed(count).encode()?)
}

fn parser_for(value: Option<ValueRef<'_>>) -> Result<Parser, TokenizeError> {
    let bytes = match value {
        None | Some(ValueRef::Null) => return Ok(Parser::Space),
        Some(ValueRef::Text(bytes, _) | ValueRef::Binary(bytes)) => bytes.trim_ascii(),
        _ => return Err(TokenizeError::InvalidArgument),
    };
    // The database parser name is stored in a 64-byte, NUL-terminated field.
    if bytes.is_empty() || bytes.len() >= 64 {
        return Err(TokenizeError::InvalidArgument);
    }
    let name = bytes.split(|byte| *byte == 0).next().unwrap_or_default();
    Parser::parse(name).map_err(|_| TokenizeError::UnknownParser)
}

#[derive(Default)]
struct Options {
    all: bool,
    properties: Vec<u8>,
}

impl Options {
    fn parse(value: Option<ValueRef<'_>>) -> Result<Self, TokenizeError> {
        let mut options = Self::default();
        let bytes = match value {
            None => return Ok(options),
            Some(ValueRef::Text(text, _) | ValueRef::Binary(text)) => Cow::Owned(
                json::parse_binary(text, ParseOptions::default()).map_err(|error| {
                    match error.kind {
                        json::ErrorKind::Depth => TokenizeError::JsonDepth,
                        _ => TokenizeError::InvalidJson,
                    }
                })?,
            ),
            Some(ValueRef::Json(bytes)) => Cow::Borrowed(bytes),
            _ => return Err(TokenizeError::OptionsArray),
        };
        let json = BinaryDocument::new(bytes.as_ref())?;
        let root = json.root()?;
        if root.json_type()? != JsonType::Array {
            return Err(TokenizeError::OptionsArray);
        }
        for i in 0..root.len()? {
            options.apply(root.value(i)?)?;
        }
        Ok(options)
    }

    fn apply(&mut self, entry: BinaryValue<'_>) -> Result<(), TokenizeError> {
        if entry.json_type()? != JsonType::Object {
            return Err(TokenizeError::OptionsArray);
        }
        if entry.is_empty()? {
            return Ok(());
        }
        let key = entry.key(0)?;
        let value = entry.value(0)?;
        if key.eq_ignore_ascii_case(b"output") {
            let name = value
                .string_bytes()
                .map_err(|_| TokenizeError::OutputMode)?;
            self.all = if name.eq_ignore_ascii_case(b"all") {
                true
            } else if name.eq_ignore_ascii_case(b"default") {
                false
            } else {
                return Err(TokenizeError::OutputMode);
            };
        } else if key.eq_ignore_ascii_case(b"case") {
            return Err(TokenizeError::Case);
        } else if key.eq_ignore_ascii_case(b"stopwords") {
            return Err(TokenizeError::Stopwords);
        } else if key.eq_ignore_ascii_case(b"additional_args") {
            self.properties = parser_properties(value)?;
        } else {
            return Err(TokenizeError::UnknownOption);
        }
        Ok(())
    }
}

fn parser_properties(value: BinaryValue<'_>) -> Result<Vec<u8>, TokenizeError> {
    if value.json_type()? != JsonType::Array {
        return Err(TokenizeError::ParserArguments);
    }
    let mut properties = ContainerBuilder::object();
    for i in 0..value.len()? {
        let entry = value.value(i)?;
        if entry.json_type()? != JsonType::Object || entry.len()? != 1 {
            return Err(TokenizeError::ParserArguments);
        }
        properties.insert_owned(
            entry.key(0)?,
            json::binary::serialize_value(entry.value(0)?)?,
        )?;
    }
    let bytes = finish(&properties)?;
    let binary = BinaryDocument::new(bytes.as_slice())?;
    json::format::format(binary.root()?, Default::default(), &mut |_, _| Err(()))
        .map_err(|_| TokenizeError::ParserArguments)
}

fn finish(builder: &ContainerBuilder) -> Result<Vec<u8>, BuildError> {
    builder
        .finish(DuplicatePolicy::Overwrite, true, false, None)
        .map(|output| output.binary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sql_types::{CollationCoercibility, TextType};

    fn text(bytes: &str) -> ValueRef<'_> {
        ValueRef::Text(
            bytes.as_bytes(),
            TextType::utf8mb4(
                TextCollation::Utf8mb4GeneralCi,
                CollationCoercibility::Coercible,
            ),
        )
    }

    fn evaluate(
        input: ValueRef<'_>,
        parser: Option<ValueRef<'_>>,
        options: Option<ValueRef<'_>>,
    ) -> Result<Value, Error> {
        super::evaluate(input, parser, options, ExecControl::default())
    }

    fn json_text(value: Value) -> Vec<u8> {
        let Value::Json(bytes) = value else {
            panic!("TOKENIZE must return JSON")
        };
        let document = BinaryDocument::new(bytes.as_ref()).unwrap();
        json::format::format(document.root().unwrap(), Default::default(), &mut |_, _| {
            Err(())
        })
        .unwrap()
    }

    #[test]
    fn default_analysis_returns_distinct_tokens_and_handles_null() {
        let input = text("Database Engine ENGINE");
        assert_eq!(
            json_text(evaluate(input, None, None).unwrap()),
            br#"["database", "engine"]"#,
        );
        assert_eq!(
            json_text(evaluate(ValueRef::Null, None, None).unwrap()),
            b"[]"
        );
    }

    #[test]
    fn all_mode_uses_configured_ngram_size_and_counts_document_words() {
        let options = text(r#"[{"output":"ALL"}, {"additional_args":[{"min_ngram_size":3}, {"max_ngram_size":3}]}]"#);
        assert_eq!(
            json_text(evaluate(text("ab abc ABC"), Some(text(" Ngram ")), Some(options)).unwrap()),
            br#"{"tokens": [{"abc": 2}], "doc_len": 2}"#,
        );
        assert_eq!(
            json_text(evaluate(ValueRef::Null, None, Some(text(r#"[{"output":"all"}]"#))).unwrap()),
            br#"{"tokens": [], "doc_len": 0}"#,
        );
    }

    #[test]
    fn bad_parser_options_report_the_argument_that_failed() {
        let input = text("database");
        assert_eq!(
            evaluate(input, Some(text("")), None),
            Err(Error::Tokenize(TokenizeError::InvalidArgument))
        );
        assert_eq!(
            evaluate(input, Some(text("ngramm")), None),
            Err(Error::Tokenize(TokenizeError::UnknownParser))
        );
        assert_eq!(
            evaluate(input, None, Some(text("[{"))),
            Err(Error::Tokenize(TokenizeError::InvalidJson))
        );
        assert_eq!(
            evaluate(input, None, Some(text(r#"[{"output":"defaultS"}]"#))),
            Err(Error::Tokenize(TokenizeError::OutputMode)),
        );
        assert_eq!(
            evaluate(
                input,
                Some(text("ngram")),
                Some(text(r#"[{"additional_args":[{"min_ngram_size":17}]}]"#))
            ),
            Err(Error::Tokenize(TokenizeError::ParserConfig(
                ConfigError::MinNgramSize
            ))),
        );
    }
}
