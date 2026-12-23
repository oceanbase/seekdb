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
    call.text_result(&call.text(0)?.to_lowercase())
}

pub(crate) fn upper(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    call.text_result(&call.text(0)?.to_uppercase())
}

pub(crate) fn sha256(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use sha2::{Digest, Sha256};
    let bytes = call.value(0)?.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
    let mut digest = Sha256::new();
    for chunk in bytes.chunks(65536) {
        call.context().control.check()?;
        digest.update(chunk);
    }
    Ok(ScalarValue::binary(digest.finalize().to_vec().into()))
}

pub(crate) fn binary_encode(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use base64::{engine::general_purpose, Engine};
    let bytes = call.value(0)?.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
    let name = call.text(1)?;
    let mut result = String::new();
    match name.to_ascii_lowercase().as_str() {
        "hex" => result = hex::encode(bytes),
        "base64url" => general_purpose::URL_SAFE_NO_PAD.encode_string(bytes, &mut result),
        "base64" => {
            for line in bytes.chunks(57) {
                general_purpose::STANDARD.encode_string(line, &mut result);
                if line.len() == 57 {
                    result.push('\n');
                }
            }
        }
        "escape" => {
            for &byte in bytes {
                match byte {
                    b'\\' => result.push_str("\\\\"),
                    0 | 128.. => result.push_str(&format!("\\{byte:03o}")),
                    _ => result.push(char::from(byte)),
                }
            }
        }
        "base32hex" => {
            const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHIJKLMNOPQRSTUV";
            let mut bits = 0u16;
            let mut count = 0;
            for &byte in bytes {
                bits = (bits << 8) | u16::from(byte);
                count += 8;
                while count >= 5 {
                    count -= 5;
                    result.push(ALPHABET[usize::from((bits >> count) & 31)] as char);
                }
            }
            if count > 0 {
                result.push(ALPHABET[usize::from((bits << (5 - count)) & 31)] as char);
            }
            while !result.len().is_multiple_of(8) {
                result.push('=');
            }
        }
        _ => return Err(FunctionError::UnknownEncoding(name.into_owned())),
    }
    call.text_result(&result)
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

pub(crate) fn initcap(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    // The default database uses C character classification. Non-ASCII
    // bytes do not start or continue a word in that locale.
    let mut inside = false;
    let source = call.text(0)?;
    let mut out = String::with_capacity(source.len());
    for ch in source.chars() {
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
