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

use serde_json::{Map, Value};
use sql_types::{CharacterSet, TextCollation};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Parser {
    Space,
    English,
    Ngram,
    NgramRange,
    Ik,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigError {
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

impl Parser {
    pub fn parse(name: &[u8]) -> Result<Self, ConfigError> {
        for parser in [
            Self::Space,
            Self::English,
            Self::Ngram,
            Self::NgramRange,
            Self::Ik,
        ] {
            if name.eq_ignore_ascii_case(parser.name().as_bytes()) {
                return Ok(parser);
            }
        }
        Err(ConfigError::UnknownParser)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Space => "space",
            Self::English => "beng",
            Self::Ngram => "ngram",
            Self::NgramRange => "ngram2",
            Self::Ik => "ik",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AnalyzerConfig {
    pub(crate) kind: AnalyzerKind,
}

pub enum ParserPropertyValue<'a> {
    Integer(i64),
    Text(&'a str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AnalyzerKind {
    Space { min: usize, max: usize },
    English { min: usize, max: usize },
    Ngram { min: usize, max: usize },
    Ik { smart: bool },
}

struct Property {
    name: &'static str,
    min: i64,
    max: i64,
    default: i64,
    error: ConfigError,
}

const MIN_TOKEN_SIZE: Property = Property {
    name: "min_token_size",
    min: 1,
    max: 16,
    default: 3,
    error: ConfigError::MinTokenSize,
};
const MAX_TOKEN_SIZE: Property = Property {
    name: "max_token_size",
    min: 10,
    max: 84,
    default: 84,
    error: ConfigError::MaxTokenSize,
};
const NGRAM_TOKEN_SIZE: Property = Property {
    name: "ngram_token_size",
    min: 1,
    max: 10,
    default: 2,
    error: ConfigError::NgramTokenSize,
};
const MIN_NGRAM_SIZE: Property = Property {
    name: "min_ngram_size",
    min: 1,
    max: 16,
    default: 2,
    error: ConfigError::MinNgramSize,
};
const MAX_NGRAM_SIZE: Property = Property {
    name: "max_ngram_size",
    min: 1,
    max: 16,
    default: 3,
    error: ConfigError::MaxNgramSize,
};

impl Property {
    fn read(&self, options: &Map<String, Value>) -> Result<usize, ConfigError> {
        let value = match options.get(self.name) {
            Some(value) => value.as_i64().ok_or(self.error)?,
            None => self.default,
        };
        if !(self.min..=self.max).contains(&value) {
            return Err(self.error);
        }
        usize::try_from(value).map_err(|_| self.error)
    }
}

impl AnalyzerConfig {
    pub fn parse(parser: Parser, json: &[u8]) -> Result<Self, ConfigError> {
        let options = if json.is_empty() {
            Map::new()
        } else {
            match serde_json::from_slice(json) {
                Ok(Value::Object(options)) => options,
                _ => return Err(ConfigError::InvalidOptions),
            }
        };
        Self::read_options(parser, &options)
    }

    pub fn ddl_properties<'a>(
        parser: Parser,
        collation: TextCollation,
        values: impl IntoIterator<Item = (&'static str, ParserPropertyValue<'a>)>,
    ) -> Result<String, ConfigError> {
        let mut options = Map::new();
        for (name, value) in values {
            let value = match value {
                ParserPropertyValue::Integer(value) => Value::from(value),
                ParserPropertyValue::Text(value) => Value::from(value),
            };
            if options.insert(name.to_owned(), value).is_some() {
                return Err(ConfigError::InvalidOptions);
            }
        }
        let config = Self::read_options(parser, &options)?;
        config.validate_charset(collation.character_set())?;
        Ok(config.properties(parser))
    }

    pub(super) fn validate_charset(self, charset: CharacterSet) -> Result<(), ConfigError> {
        if matches!(self.kind, AnalyzerKind::Ik { .. }) && charset != CharacterSet::Utf8mb4 {
            return Err(ConfigError::IkCharset);
        }
        Ok(())
    }

    fn properties(self, parser: Parser) -> String {
        let options = match self.kind {
            AnalyzerKind::Space { min, max } | AnalyzerKind::English { min, max } => {
                serde_json::json!({ "min_token_size": min, "max_token_size": max })
            }
            AnalyzerKind::Ngram { min, .. } if parser == Parser::Ngram => {
                serde_json::json!({ "ngram_token_size": min })
            }
            AnalyzerKind::Ngram { min, max } => {
                serde_json::json!({ "min_ngram_size": min, "max_ngram_size": max })
            }
            AnalyzerKind::Ik { smart } => {
                serde_json::json!({ "ik_mode": if smart { "smart" } else { "max_word" } })
            }
        };
        options.to_string()
    }

    fn read_options(parser: Parser, options: &Map<String, Value>) -> Result<Self, ConfigError> {
        let allowed: &[&str] = match parser {
            Parser::Space | Parser::English => &["min_token_size", "max_token_size"],
            Parser::Ngram => &["ngram_token_size"],
            Parser::NgramRange => &["min_ngram_size", "max_ngram_size"],
            Parser::Ik => &["ik_mode"],
        };
        if options.keys().any(|key| !allowed.contains(&key.as_str())) {
            return Err(ConfigError::UnsupportedOptions);
        }

        let kind = match parser {
            Parser::Space | Parser::English => {
                let min = MIN_TOKEN_SIZE.read(options)?;
                let max = MAX_TOKEN_SIZE.read(options)?;
                if min > max {
                    return Err(ConfigError::TokenSizeRange);
                }
                if parser == Parser::Space {
                    AnalyzerKind::Space { min, max }
                } else {
                    AnalyzerKind::English { min, max }
                }
            }
            Parser::Ngram => {
                let size = NGRAM_TOKEN_SIZE.read(options)?;
                AnalyzerKind::Ngram {
                    min: size,
                    max: size,
                }
            }
            Parser::NgramRange => {
                let min = MIN_NGRAM_SIZE.read(options)?;
                let max = MAX_NGRAM_SIZE.read(options)?;
                if min > max {
                    return Err(ConfigError::NgramSizeRange);
                }
                AnalyzerKind::Ngram { min, max }
            }
            Parser::Ik => {
                let smart = match options.get("ik_mode") {
                    None => true,
                    Some(Value::String(mode)) if mode.eq_ignore_ascii_case("smart") => true,
                    Some(Value::String(mode)) if mode.eq_ignore_ascii_case("max_word") => false,
                    _ => return Err(ConfigError::IkMode),
                };
                AnalyzerKind::Ik { smart }
            }
        };
        Ok(Self { kind })
    }
}
