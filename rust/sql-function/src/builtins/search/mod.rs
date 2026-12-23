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

//! Text search for ordinary text and structured JSON documents.
mod dictionary;
mod document;
mod highlight;
mod query;

use super::cast::text;
use crate::{FunctionCall, FunctionError as Error};
use sql_error::{Diagnostic, SqlState};
use sql_types::{
    postgres::{SearchConfig, TsVector},
    Oid,
};
use values::ScalarValue;

fn failure(state: SqlState, message: impl Into<String>) -> Error {
    Error::Function(Box::new(Diagnostic::error(state, message.into())))
}

pub(super) fn query_input(input: &str) -> Result<String, Error> {
    Ok(query::Query::parse(input)?.text)
}

fn configuration(call: &FunctionCall<'_>) -> Result<(SearchConfig, usize), Error> {
    if call.argument_type(0)?.oid() != Oid::REGCONFIG {
        return Ok((call.context().services.text_search_config(), 0));
    }
    let oid = call.value(0)?.as_i64()?.ok_or(Error::TypeMismatch)? as u32;
    SearchConfig::by_oid(oid)
        .map(|config| (config, 1))
        .ok_or_else(|| {
            failure(
                SqlState::UNDEFINED_OBJECT,
                format!("text search configuration with OID {oid} does not exist"),
            )
        })
}

pub(crate) fn document_vector(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let (config, index) = configuration(call)?;
    let ty = call.argument_type(index)?.oid();
    let raw = call.text(index)?;
    let mut vector = TsVector::default();
    let mut position = 0;
    let mut index_text = |input: &str| {
        let mut indexed = false;
        dictionary::tokens(input, |word, _| {
            if word.len() >= 2048 {
                return;
            }
            position += 1;
            if let Some(term) = dictionary::lexeme(config, word) {
                vector.push(term, position);
                indexed = true;
            }
        });
        // JSON values act as independent documents separated by a stopword
        // only if this field emitted a lexeme. Stopwords still count inside.
        if indexed {
            position += 1;
        }
    };
    if ty == Oid::TEXT {
        index_text(&raw);
    } else {
        let flags = if call.arguments().len() > index + 1 {
            document::Flags::parse(&call.text(index + 1)?)?
        } else {
            document::Flags::STRINGS
        };
        document::visit(&raw, flags, &mut index_text)?;
    }
    let size = vector.data_len();
    if size > 1048575 {
        return Err(failure(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("string is too long for tsvector ({size} bytes, max 1048575 bytes)"),
        ));
    }
    Ok(text(vector.to_string()))
}

pub(crate) fn headline(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let (config, index) = configuration(call)?;
    let ty = call.argument_type(index)?.oid();
    let raw = call.text(index)?;
    let query = query::Query::parse(&call.text(index + 1)?)?;
    let mut options = highlight::Options::default();
    if call.arguments().len() > index + 2 {
        options.read(&call.text(index + 2)?)?;
    }
    let format = |s: &str| options.render(config, &query, s);
    let out = if ty == Oid::TEXT {
        format(&raw)
    } else {
        let rendered = document::transform(&raw, &format)?;
        if ty == Oid::JSONB {
            json::postgres::normalize(&rendered).map_err(|_| Error::InvalidText)?
        } else {
            rendered
        }
    };
    Ok(text(out))
}

/// Include skipped spans alongside the tokens used by document_vector.
/// Hyphenated tokens overlap their component words, whose ranges restart
/// at the beginning of the compound.
pub fn debug_document(config: SearchConfig, input: &str) -> Vec<Vec<ScalarValue>> {
    use sql_types::postgres::{encode_text_array, SearchDictionary};
    let mut rows = Vec::new();
    let mut end = 0;
    let mut compound_end = 0;
    let blank = |span: &str| vec![
        text("blank".into()), text("Space symbols".into()), text(span.into()),
        text("{}".into()), ScalarValue::NULL, ScalarValue::NULL,
    ];
    dictionary::tokens(input, |word, range| {
        if range.start > end {
            rows.push(blank(&input[end..range.start]));
        }
        let part = range.start < compound_end;
        end = range.end;
        let (alias, description, language) = token_class(word, part);
        if word.contains('-') && !word.contains(['.', '@']) && !word.starts_with('-') {
            compound_end = end;
        }
        let dictionary = if language && config == SearchConfig::English {
            SearchDictionary::EnglishStem
        } else {
            SearchDictionary::Simple
        };
        let term = dictionary::lexeme(config, word);
        rows.push(vec![
            text(alias.into()), text(description.into()), text(word.into()),
            text(encode_text_array([dictionary.name().into()])),
            ScalarValue::bigint(dictionary as i64), text(encode_text_array(term)),
        ]);
    });
    if end < input.len() {
        rows.push(blank(&input[end..]));
    }
    rows
}

fn token_class(word: &str, part: bool) -> (&'static str, &'static str, bool) {
    if word.contains('@') {
        return ("email", "Email address", false);
    }
    if word.parse::<f64>().is_ok() && word.contains(|c: char| c.is_ascii_digit()) {
        return if word.contains(['e', 'E']) {
            ("sfloat", "Scientific notation", false)
        } else if word.contains('.') {
            ("float", "Decimal notation", false)
        } else if word.starts_with(['+', '-']) {
            ("int", "Signed integer", false)
        } else {
            ("uint", "Unsigned integer", false)
        };
    }
    if word.contains('.') {
        return ("host", "Host", false);
    }
    let mixed = word.chars().any(char::is_numeric);
    match (part, word.contains('-'), mixed, word.is_ascii()) {
        (true, _, true, _) => ("hword_numpart", "Hyphenated word part, letters and digits", false),
        (true, _, _, true) => ("hword_asciipart", "Hyphenated word part, all ASCII", true),
        (true, _, _, _) => ("hword_part", "Hyphenated word part, all letters", true),
        (_, true, true, _) => ("numhword", "Hyphenated word, letters and digits", false),
        (_, true, _, true) => ("asciihword", "Hyphenated word, all ASCII", true),
        (_, true, _, _) => ("hword", "Hyphenated word, all letters", true),
        (_, _, true, _) => ("numword", "Word, letters and digits", false),
        (_, _, _, true) => ("asciiword", "Word, all ASCII", true),
        _ => ("word", "Word, all letters", true),
    }
}
