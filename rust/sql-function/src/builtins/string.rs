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
    let value = call.value(0)?;
    if value.is_native_text() {
        let mut rest = value.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
        let mut result = vec![0; rest.len()];
        while !rest.is_empty() {
            let (ch, tail) = super::encoding::next_character(rest)?;
            result[tail.len()..rest.len()].copy_from_slice(ch);
            rest = tail;
        }
        return Ok(ScalarValue::native_text(result.into()));
    }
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

// An extension can return text outside the database encoding. PG's
// bounded length walk checks for a short final character, stopping
// only at a NUL at a character boundary or the requested end.
fn prefix(bytes: &[u8], limit: usize) -> Result<(usize, usize), FunctionError> {
    let mut rest = bytes;
    let mut count = 0;
    while count < limit && rest.first().is_some_and(|b| *b != 0) {
        rest = super::encoding::next_character(rest)?.1;
        count += 1;
    }
    Ok((bytes.len() - rest.len(), count))
}

pub(crate) fn length(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let value = call.value(0)?;
    if value.is_native_text() {
        let raw = value.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
        return size_result(prefix(raw, usize::MAX)?.1);
    }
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
    if call.value(0)?.is_native_text() {
        if end <= 1 {
            return call.text_result("");
        }
        let (finish, _) = prefix(bytes, (end - 1) as usize)?;
        let (begin, _) = prefix(&bytes[..finish], (start - 1) as usize)?;
        return Ok(ScalarValue::native_text(bytes[begin..finish].into()));
    }
    let range = Unit::Characters(collation.charset())
        .range(bytes, start, end.saturating_sub(start))
        .map_err(|_| FunctionError::TypeMismatch)?;
    Ok(ScalarValue::from_bytes(call.return_type(), &bytes[range])?)
}

/// The strict textcat operator concatenates two text values.
pub(crate) fn concat(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    call.context().control.check()?;
    if call.value(0)?.is_native_text() || call.value(1)?.is_native_text() {
        let left = call.value(0)?.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
        let right = call.value(1)?.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
        if left.len().saturating_add(right.len()) > i32::MAX as usize {
            return Err(FunctionError::StringTooLong);
        }
        return Ok(ScalarValue::native_text([left, right].concat().into()));
    }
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
            argument.view(source)?,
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

// Unicode 17.0 UnicodeData.txt and SpecialCasing.txt: full title mappings
// that differ from uppercase. Generated from the unconditional mappings.
fn push_title(out: &mut String, c: char) {
    match c {
        '\u{00df}' => out.push_str("\u{0053}\u{0073}"),
        '\u{01c4}'..='\u{01c6}' => out.push('\u{01c5}'),
        '\u{01c7}'..='\u{01c9}' => out.push('\u{01c8}'),
        '\u{01ca}'..='\u{01cc}' => out.push('\u{01cb}'),
        '\u{01f1}'..='\u{01f3}' => out.push('\u{01f2}'),
        '\u{0587}' => out.push_str("\u{0535}\u{0582}"),
        '\u{10d0}'..='\u{10fa}' | '\u{10fd}'..='\u{10ff}' | '\u{1f88}'..='\u{1f8f}' | '\u{1f98}'..='\u{1f9f}' | '\u{1fa8}'..='\u{1faf}' => out.push(c),
        '\u{1f80}'..='\u{1f87}' | '\u{1f90}'..='\u{1f97}' | '\u{1fa0}'..='\u{1fa7}' => out.push(char::from_u32(c as u32 + 8).unwrap()),
        '\u{1fb2}' => out.push_str("\u{1fba}\u{0345}"),
        '\u{1fb3}' | '\u{1fbc}' => out.push('\u{1fbc}'),
        '\u{1fb4}' => out.push_str("\u{0386}\u{0345}"),
        '\u{1fb7}' => out.push_str("\u{0391}\u{0342}\u{0345}"),
        '\u{1fc2}' => out.push_str("\u{1fca}\u{0345}"),
        '\u{1fc3}' | '\u{1fcc}' => out.push('\u{1fcc}'),
        '\u{1fc4}' => out.push_str("\u{0389}\u{0345}"),
        '\u{1fc7}' => out.push_str("\u{0397}\u{0342}\u{0345}"),
        '\u{1ff2}' => out.push_str("\u{1ffa}\u{0345}"),
        '\u{1ff3}' | '\u{1ffc}' => out.push('\u{1ffc}'),
        '\u{1ff4}' => out.push_str("\u{038f}\u{0345}"),
        '\u{1ff7}' => out.push_str("\u{03a9}\u{0342}\u{0345}"),
        '\u{fb00}' => out.push_str("\u{0046}\u{0066}"),
        '\u{fb01}' => out.push_str("\u{0046}\u{0069}"),
        '\u{fb02}' => out.push_str("\u{0046}\u{006c}"),
        '\u{fb03}' => out.push_str("\u{0046}\u{0066}\u{0069}"),
        '\u{fb04}' => out.push_str("\u{0046}\u{0066}\u{006c}"),
        '\u{fb05}'..='\u{fb06}' => out.push_str("\u{0053}\u{0074}"),
        '\u{fb13}' => out.push_str("\u{0544}\u{0576}"),
        '\u{fb14}' => out.push_str("\u{0544}\u{0565}"),
        '\u{fb15}' => out.push_str("\u{0544}\u{056b}"),
        '\u{fb16}' => out.push_str("\u{054e}\u{0576}"),
        '\u{fb17}' => out.push_str("\u{0544}\u{056d}"),
        _ => out.extend(c.to_uppercase()),
    }
}

pub(crate) fn initcap(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let text = call.text(0)?;
    if call.input_collation() == Some(Oid::UNICODE_FAST_COLLATION) && !text.is_ascii() {
        use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};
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
                push_title(&mut out, c);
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
