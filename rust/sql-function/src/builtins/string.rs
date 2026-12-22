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
            argument.view(source)?,
            source.oid(),
        )?;
        if result.len() > i32::MAX as usize {
            return Err(FunctionError::StringTooLong);
        }
    }
    call.text_result(&result)
}
