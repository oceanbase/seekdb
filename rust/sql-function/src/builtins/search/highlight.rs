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

//! Select a text excerpt and mark matching source spans without rewriting
//! punctuation, casing or the spelling of stemmed terms.
use super::{dictionary, failure, query::Query, Error, SearchConfig, SqlState};
use std::ops::Range;

pub(super) struct Options {
    start: String,
    stop: String,
    all: bool,
    min: usize,
    max: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            start: "<b>".into(),
            stop: "</b>".into(),
            all: false,
            min: 15,
            max: 35,
        }
    }
}

impl Options {
    pub fn read(&mut self, input: &str) -> Result<(), Error> {
        let invalid = || failure(SqlState::INVALID_PARAMETER_VALUE, "invalid headline option");
        for option in input.split(',').filter(|s| !s.trim().is_empty()) {
            let (name, value) = option.split_once('=').ok_or_else(invalid)?;
            let name = name.trim();
            let value = value.trim().trim_matches('"');
            match name.to_ascii_lowercase().as_str() {
                "startsel" => self.start = value.into(),
                "stopsel" => self.stop = value.into(),
                "highlightall" => {
                    self.all = match value.to_ascii_lowercase().as_str() {
                        "yes" | "true" | "1" | "on" => true,
                        "no" | "false" | "0" | "off" => false,
                        _ => return Err(invalid()),
                    }
                }
                "minwords" => self.min = value.parse().map_err(|_| invalid())?,
                "maxwords" => self.max = value.parse().map_err(|_| invalid())?,
                _ => {
                    return Err(failure(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!(r#"unrecognized headline parameter: "{name}""#),
                    ))
                }
            }
        }
        if !self.all && self.min >= self.max {
            return Err(failure(
                SqlState::INVALID_PARAMETER_VALUE,
                "MinWords must be less than MaxWords",
            ));
        }
        if !self.all && self.min == 0 {
            return Err(failure(
                SqlState::INVALID_PARAMETER_VALUE,
                "MinWords must be positive",
            ));
        }
        Ok(())
    }

    pub fn render(&self, config: SearchConfig, query: &Query, input: &str) -> String {
        let mut words = Vec::<Range<usize>>::new();
        let mut hits = Vec::<Range<usize>>::new();
        dictionary::tokens(input, |word, span| {
            if words.last().is_none_or(|prev| prev.end <= span.start) {
                words.push(span.clone());
            }
            let Some(term) = dictionary::lexeme(config, word) else {
                return;
            };
            if query.terms.iter().any(|operand| {
                if operand.prefix {
                    term.starts_with(&operand.word)
                } else {
                    term == operand.word
                }
            }) && hits.last().is_none_or(|prev| prev.end <= span.start)
            {
                hits.push(span);
            }
        });
        let (mut cursor, end) = if self.all || words.len() <= self.min {
            (0, input.len())
        } else {
            let first = hits
                .first()
                .map_or(0, |hit| words.partition_point(|w| w.end <= hit.start));
            let last = hits
                .last()
                .map_or(0, |hit| words.partition_point(|w| w.start < hit.end));
            let width = last.saturating_sub(first).clamp(self.min, self.max);
            let start = first
                .saturating_sub((width.saturating_sub(last.saturating_sub(first))) / 2)
                .min(words.len() - width);
            (words[start].start, words[start + width - 1].end)
        };
        let mut result = String::new();
        for span in hits {
            if span.start < cursor || span.end > end {
                continue;
            }
            result.push_str(&input[cursor..span.start]);
            result.push_str(&self.start);
            result.push_str(&input[span.clone()]);
            result.push_str(&self.stop);
            cursor = span.end;
        }
        result.push_str(&input[cursor..end]);
        result
    }
}
