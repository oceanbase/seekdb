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

use super::cast::append_output;
use crate::{FunctionCall, FunctionError};
use charset::substring::Unit;
use sql_types::Oid;
use std::collections::HashSet;
use values::{ScalarValue, ScalarValueView};

pub(crate) fn lower(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let text = call.text(0)?;
    let result = if call.input_collation() == Some(Oid::UNICODE_FAST_COLLATION) {
        text.to_lowercase()
    } else {
        text.to_ascii_lowercase()
    };
    call.text_result(&result)
}

pub(crate) fn upper(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let text = call.text(0)?;
    let result = if call.input_collation() == Some(Oid::UNICODE_FAST_COLLATION) {
        text.to_uppercase()
    } else {
        text.to_ascii_uppercase()
    };
    call.text_result(&result)
}

pub(crate) fn reverse_text(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    call.text_result(&call.text(0)?.chars().rev().collect::<String>())
}

pub(crate) fn reverse_bytes(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let mut bytes = call.value(0)?.as_bytes()?.ok_or(FunctionError::TypeMismatch)?.to_vec();
    bytes.reverse();
    Ok(ScalarValue::binary(bytes.into()))
}

pub(crate) fn bit_length(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let bytes = call.value(0)?.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
    size_result(bytes.len().checked_mul(8).ok_or(FunctionError::StringTooLong)?)
}

pub(crate) fn octets(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let bytes = call
        .value(0)?
        .as_bytes()?
        .ok_or(FunctionError::TypeMismatch)?;
    size_result(bytes.len())
}

pub(crate) fn length(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let text = call.text(0)?;
    let mut rest = if call.argument_type(0)?.oid() == Oid::BPCHAR {
        text.trim_end_matches(' ')
    } else {
        text.as_ref()
    };
    let mut count = 0;
    while !rest.is_empty() {
        call.context().control.check()?;
        let (chunk, tail) = rest.split_at(rest.floor_char_boundary(4096));
        count += chunk.chars().count();
        rest = tail;
    }
    size_result(count)
}

fn size_result(size: usize) -> Result<ScalarValue, FunctionError> {
    Ok(ScalarValue::integer(
        i32::try_from(size).map_err(|_| FunctionError::StringTooLong)?,
    ))
}

pub(crate) fn substr_from(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    substring(call, i64::MAX)
}

pub(crate) fn substr_length(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    substring(call, i64::from(call.int4(2)?))
}

fn substring(call: &FunctionCall<'_>, length: i64) -> Result<ScalarValue, FunctionError> {
    if length < 0 {
        return Err(FunctionError::NegativeSubstringLength);
    }
    let ScalarValueView::Text {
        bytes, collation, ..
    } = call.view(0)?
    else {
        return Err(FunctionError::TypeMismatch);
    };
    let position = i64::from(call.int4(1)?);
    // Clip the original interval to the first character.
    let start = position.max(1);
    let end = position.saturating_add(length);
    let range = Unit::Characters(collation.charset())
        .range(bytes, start, end.saturating_sub(start))
        .map_err(|_| FunctionError::TypeMismatch)?;
    Ok(ScalarValue::from_bytes(call.return_type(), &bytes[range])?)
}

/// The strict textcat operator concatenates two text values.
pub(crate) fn concat(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    call.context().control.check()?;
    let left = call.text(0)?;
    let right = call.text(1)?;
    let size = left.len().saturating_add(right.len());
    if size > i32::MAX as usize {
        return Err(FunctionError::StringTooLong);
    }
    let mut result = String::with_capacity(size);
    result.push_str(&left);
    result.push_str(&right);
    call.text_result(&result)
}

/// Variadic concat ignores NULLs and uses each argument's own output format.
pub(crate) fn concat_values(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let mut result = String::new();
    for (index, argument) in call.arguments().iter().enumerate() {
        if index.is_multiple_of(64) {
            call.context().control.check()?;
        }
        let source = call.argument_type(index)?;
        append_output(
            call.context(),
            &mut result,
            argument.output_view(source)?,
            source.oid(),
        )?;
        if result.len() > i32::MAX as usize {
            return Err(FunctionError::StringTooLong);
        }
    }
    call.text_result(&result)
}

pub(crate) fn chr(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use sql_error::{Diagnostic, SqlState};
    let n = call.int4(0)?;
    let (state, message) = match n {
        ..0 => (SqlState::INVALID_PARAMETER_VALUE, "character number must be positive".into()),
        0 => (SqlState::PROGRAM_LIMIT_EXCEEDED, "null character not permitted".into()),
        0x110000.. => (SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("requested character too large for encoding: {n}")),
        _ => match char::from_u32(n as u32) {
            Some(c) => return call.text_result(c.encode_utf8(&mut [0; 4])),
            None => (SqlState::PROGRAM_LIMIT_EXCEEDED,
                format!("requested character not valid for encoding: {n}")),
        },
    };
    Err(FunctionError::Function(Box::new(Diagnostic::error(state, message))))
}

pub(crate) fn unicode_version(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let (major, minor, _) = unicode_properties::UNICODE_VERSION;
    call.text_result(&format!("{major}.{minor}"))
}

pub(crate) fn unicode_assigned(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};
    let assigned = call.text(0)?.chars().all(|c| c.general_category() != GeneralCategory::Unassigned);
    Ok(ScalarValue::boolean(assigned))
}

fn normalized(call: &FunctionCall<'_>) -> Result<String, FunctionError> {
    use unicode_normalization::UnicodeNormalization;
    let form = if call.arguments().len() == 1 { "NFC".into() } else { call.text(1)? };
    let s = call.text(0)?;
    Ok(match form.to_ascii_uppercase().as_str() {
        "NFC" => s.nfc().collect(),
        "NFD" => s.nfd().collect(),
        "NFKC" => s.nfkc().collect(),
        "NFKD" => s.nfkd().collect(),
        _ => return Err(FunctionError::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid normalization form: {form}"),
        )))),
    })
}

pub(crate) fn normalize(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    call.text_result(&normalized(call)?)
}

pub(crate) fn is_normalized(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    Ok(ScalarValue::boolean(call.text(0)? == normalized(call)?))
}

pub(crate) fn overlay(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let (input, sub) = (call.text(0)?, call.text(1)?);
    let pos = call.int4(2)?;
    if pos <= 0 { return Err(FunctionError::NegativeSubstringLength); }
    let length = if call.arguments().len() == 4 { call.int4(3)? } else { sub.chars().count() as i32 };
    let end = pos.checked_add(length).ok_or(FunctionError::StringTooLong)?;
    let mut out: String = input.chars().take((pos - 1) as usize).collect();
    out.push_str(&sub);
    out.extend(input.chars().skip(end.saturating_sub(1).max(0) as usize));
    call.text_result(&out)
}

pub(crate) fn bytea_position(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let bytes = call.value(0)?.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
    let needle = call.value(1)?.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
    size_result(if needle.is_empty() {
        1
    } else {
        bytes.windows(needle.len()).position(|v| v == needle).map_or(0, |i| i + 1)
    })
}

const TRIGRAM_CHUNK_SIZE: usize = 4096;

pub(crate) fn trigram_similarity(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    // Only reorder multi-chunk scans. An empty set can skip the longer input entirely.
    let len = |i| call.value(i)?.as_bytes()?.map(<[u8]>::len).ok_or(FunctionError::TypeMismatch);
    let left_len = len(0)?;
    let (first, second) = if left_len > TRIGRAM_CHUNK_SIZE && len(1)? < left_len { (1, 0) } else { (0, 1) };
    let left = word_trigrams(call, &call.text(first)?)?;
    if left.is_empty() {
        return Ok(ScalarValue::float(0.0));
    }
    let right = word_trigrams(call, &call.text(second)?)?;
    let common = left.intersection(&right).count();
    let union = left.len() + right.len() - common;
    Ok(ScalarValue::float(common as f32 / union as f32))
}

fn word_trigrams(call: &FunctionCall<'_>, text: &str) -> Result<HashSet<u16>, FunctionError> {
    // LC_CTYPE=C gives us padding (0), folded letters (1..=26) and digits
    // (27..=36). Base 37 is exact: the largest key is 37^3 - 1 = 50,652.
    fn encode([a, b]: [u16; 2], c: u16) -> u16 {
        (a * 37 + b) * 37 + c
    }

    let mut keys = HashSet::new();
    // Separators between words bound the trigram count to text.len() + 1.
    // Limit eager allocation to short inputs containing a word.
    if text.len() <= 16 && text.as_bytes().iter().any(u8::is_ascii_alphanumeric) {
        keys.reserve(text.len() + 1);
    }
    // Chunk boundaries are cancellation points, not word boundaries.
    let mut previous = [0; 2];
    for chunk in text.as_bytes().chunks(TRIGRAM_CHUNK_SIZE) {
        call.context().control.check()?;
        for &byte in chunk {
            let next = match byte.to_ascii_lowercase() {
                c @ b'a'..=b'z' => u16::from(c - b'a') + 1,
                c @ b'0'..=b'9' => u16::from(c - b'0') + 27,
                _ if previous[1] != 0 => 0,
                _ => continue,
            };
            keys.insert(encode(previous, next));
            previous = if next == 0 { [0; 2] } else { [previous[1], next] };
        }
    }
    if previous[1] != 0 {
        keys.insert(encode(previous, 0));
    }
    Ok(keys)
}

pub(crate) fn text_position(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let (s, needle) = (call.text(0)?, call.text(1)?);
    size_result(s.find(needle.as_ref()).map_or(0, |i| s[..i].chars().count() + 1))
}

pub(crate) fn regex_substring(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let error = |e| FunctionError::Function(Box::new(e));
    let re = super::regexp::Pattern::compile(&call.text(1)?, "").map_err(error)?;
    let input = call.text(0)?;
    let hit = re.captures(&input, 0).map_err(error)?.and_then(|c| c.get(usize::from(c.len() > 1)));
    hit.map_or(Ok(ScalarValue::NULL), |m| call.text_result(m.as_str()))
}

fn trim_text(call: &FunctionCall<'_>, left: bool, right: bool) -> Result<ScalarValue, FunctionError> {
    let input = call.text(0)?;
    let set = match call.arguments().len() {
        1 => " ".into(),
        2 => call.text(1)?,
        _ => return Err(FunctionError::InvalidProgram),
    };
    let remove = |ch: char| set.contains(ch);
    let mut result = input.as_ref();
    if left {
        result = result.trim_start_matches(remove);
    }
    if right {
        result = result.trim_end_matches(remove);
    }
    call.text_result(result)
}

pub(crate) fn btrim_text(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    trim_text(call, true, true)
}

pub(crate) fn ltrim_text(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    trim_text(call, true, false)
}

pub(crate) fn rtrim_text(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    trim_text(call, false, true)
}

fn trim_bytes(call: &FunctionCall<'_>, left: bool, right: bool) -> Result<ScalarValue, FunctionError> {
    let mut bytes = call.value(0)?.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
    let set = call.value(1)?.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
    while left && bytes.first().is_some_and(|b| set.contains(b)) { bytes = &bytes[1..]; }
    while right && bytes.last().is_some_and(|b| set.contains(b)) { bytes = &bytes[..bytes.len()-1]; }
    Ok(ScalarValue::binary(bytes.into()))
}

pub(crate) fn btrim_bytes(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    trim_bytes(call, true, true)
}
pub(crate) fn ltrim_bytes(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    trim_bytes(call, true, false)
}
pub(crate) fn rtrim_bytes(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    trim_bytes(call, false, true)
}

pub(crate) fn initcap(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let text = call.text(0)?;
    if call.input_collation() == Some(Oid::UNICODE_FAST_COLLATION) && !text.is_ascii() {
        use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};
        use unicode_titlecase::TitleCase;
        // Lowercase with the full input as context (notably for final sigma).
        // Both edges of an alphanumeric run are word boundaries in PG.
        let lower = text.to_lowercase();
        let mut mapped = lower.chars();
        let mut out = String::with_capacity(text.len());
        let mut previous = None;
        for c in text.chars() {
            let alnum = c.is_alphabetic() || c.general_category() == GeneralCategory::DecimalNumber;
            let part = mapped.by_ref().take(c.to_lowercase().count());
            if previous == Some(alnum) {
                out.extend(part);
            } else {
                part.for_each(drop);
                out.extend(TitleCase::to_titlecase(c));
            }
            previous = Some(alnum);
        }
        return call.text_result(&out);
    }
    // The default database uses C character classification. Non-ASCII
    // bytes do not start or continue a word in that locale.
    let mut inside = false;
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        out.push(if inside {
            ch.to_ascii_lowercase()
        } else {
            ch.to_ascii_uppercase()
        });
        inside = ch.is_ascii_alphanumeric();
    }
    call.text_result(&out)
}

pub(crate) fn translate(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let mut mapping = std::collections::HashMap::new();
    let replacement = call.text(2)?;
    let mut replacements = replacement.chars();
    for ch in call.text(1)?.chars() {
        // A repeated source character still consumes its destination.
        mapping.entry(ch).or_insert(replacements.next());
    }
    let source = call.text(0)?;
    let out = source
        .chars()
        .filter_map(|c| mapping.get(&c).copied().unwrap_or(Some(c)))
        .collect::<String>();
    call.text_result(&out)
}

fn unsigned_word(call: &FunctionCall<'_>) -> Result<u64, FunctionError> {
    let value = call
        .value(0)?
        .as_i64()?
        .ok_or(FunctionError::TypeMismatch)?;
    Ok(if call.argument_type(0)?.oid() == Oid::INT4 {
        u64::from(value as u32)
    } else {
        value as u64
    })
}

pub(crate) fn to_bin(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    call.text_result(&format!("{:b}", unsigned_word(call)?))
}

pub(crate) fn to_oct(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    call.text_result(&format!("{:o}", unsigned_word(call)?))
}

pub(crate) fn to_hex(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    call.text_result(&format!("{:x}", unsigned_word(call)?))
}

pub(crate) fn unistr(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use sql_error::{Diagnostic, SqlState};
    let bad_pair = || {
        FunctionError::Function(Box::new(Diagnostic::error(
            SqlState::SYNTAX_ERROR,
            "invalid Unicode surrogate pair",
        )))
    };
    let bad_escape = || {
        let mut error = Diagnostic::error(SqlState::SYNTAX_ERROR, "invalid Unicode escape");
        error.hint =
            Some(r"Unicode escapes must be \XXXX, \+XXXXXX, \uXXXX, or \UXXXXXXXX.".into());
        FunctionError::Function(Box::new(error))
    };
    let source = call.text(0)?;
    let mut chars = source.chars().peekable();
    let mut out = String::with_capacity(source.len());
    let mut high = None;
    while let Some(ch) = chars.next() {
        if ch != '\\' || chars.next_if_eq(&'\\').is_some() {
            if high.is_some() {
                return Err(bad_pair());
            }
            out.push(ch);
            continue;
        }
        let width = match chars.peek() {
            Some('u') => {
                chars.next();
                4
            }
            Some('U') => {
                chars.next();
                8
            }
            Some('+') => {
                chars.next();
                6
            }
            _ => 4,
        };
        let mut code = 0u32;
        for _ in 0..width {
            let digit = chars
                .next()
                .and_then(|ch| ch.to_digit(16))
                .ok_or_else(bad_escape)?;
            code = (code << 4) | digit;
        }
        if code == 0 || code > 0x10ffff {
            return Err(FunctionError::Function(Box::new(Diagnostic::error(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid Unicode code point: {code:04X}"),
            ))));
        }
        if let Some(first) = high.take() {
            if !(0xdc00..=0xdfff).contains(&code) {
                return Err(bad_pair());
            }
            code = 0x10000u32 + ((first - 0xd800) << 10) + (code - 0xdc00);
        } else if (0xd800..=0xdbff).contains(&code) {
            high = Some(code);
            continue;
        }
        out.push(char::from_u32(code).ok_or_else(bad_pair)?);
    }
    if high.is_some() {
        return Err(bad_pair());
    }
    call.text_result(&out)
}

pub(crate) fn left_text(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    text_edge(call, false)
}

pub(crate) fn right_text(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    text_edge(call, true)
}

fn text_edge(call: &FunctionCall<'_>, right: bool) -> Result<ScalarValue, FunctionError> {
    let input = call.text(0)?;
    let n = call.int4(1)?;
    let count = n.unsigned_abs() as usize;
    let offset = if n.is_negative() == right {
        input.char_indices().nth(count).map_or(input.len(), |(i, _)| i)
    } else if count == 0 {
        input.len()
    } else {
        input.char_indices().rev().nth(count - 1).map_or(0, |(i, _)| i)
    };
    call.text_result(if right { &input[offset..] } else { &input[..offset] })
}
