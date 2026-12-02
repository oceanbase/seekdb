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
        for (spelling, parser) in [
            (b"space".as_slice(), Self::Space),
            (b"beng", Self::English),
            (b"ngram", Self::Ngram),
            (b"ngram2", Self::NgramRange),
            (b"ik", Self::Ik),
        ] {
            if name.eq_ignore_ascii_case(spelling) {
                return Ok(parser);
            }
        }
        Err(ConfigError::UnknownParser)
    }

    pub fn validate_charset(self, is_utf8mb4: bool) -> Result<(), ConfigError> {
        if self == Self::Ik && !is_utf8mb4 {
            return Err(ConfigError::IkCharset);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AnalyzerConfig {
    pub(crate) kind: AnalyzerKind,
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
    fn validate(&self, value: i64) -> Result<(), ConfigError> {
        if !(self.min..=self.max).contains(&value) {
            return Err(self.error);
        }
        Ok(())
    }

    fn read(
        &self,
        options: &Map<String, Value>,
        integers_checked: bool,
    ) -> Result<usize, ConfigError> {
        let value = match options.get(self.name) {
            Some(value) => value.as_i64().ok_or(self.error)?,
            None => self.default,
        };
        if !integers_checked {
            self.validate(value)?;
        }
        usize::try_from(value).map_err(|_| self.error)
    }
}

#[cfg(feature = "cxx")]
pub(crate) fn validate_integer_option(name: &[u8], value: i64) -> Result<(), ConfigError> {
    [
        MIN_TOKEN_SIZE,
        MAX_TOKEN_SIZE,
        NGRAM_TOKEN_SIZE,
        MIN_NGRAM_SIZE,
        MAX_NGRAM_SIZE,
    ]
    .iter()
    .find(|property| property.name.as_bytes() == name)
    .ok_or(ConfigError::UnsupportedOptions)?
    .validate(value)
}

impl AnalyzerConfig {
    pub fn parse(parser: Parser, json: &[u8]) -> Result<Self, ConfigError> {
        Self::read(parser, json, false)
    }

    // SQL DDL range-checks integer options in statement order before building JSON.
    #[cfg(feature = "cxx")]
    pub(crate) fn normalize_ddl(parser: Parser, json: &[u8]) -> Result<String, ConfigError> {
        let config = Self::read(parser, json, true)?;
        let options = match config.kind {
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
        Ok(options.to_string())
    }

    fn read(parser: Parser, json: &[u8], integers_checked: bool) -> Result<Self, ConfigError> {
        let options = if json.is_empty() {
            Map::new()
        } else {
            match serde_json::from_slice(json) {
                Ok(Value::Object(options)) => options,
                _ => return Err(ConfigError::InvalidOptions),
            }
        };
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
                let min = MIN_TOKEN_SIZE.read(&options, integers_checked)?;
                let max = MAX_TOKEN_SIZE.read(&options, integers_checked)?;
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
                let size = NGRAM_TOKEN_SIZE.read(&options, integers_checked)?;
                AnalyzerKind::Ngram {
                    min: size,
                    max: size,
                }
            }
            Parser::NgramRange => {
                let min = MIN_NGRAM_SIZE.read(&options, integers_checked)?;
                let max = MAX_NGRAM_SIZE.read(&options, integers_checked)?;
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
