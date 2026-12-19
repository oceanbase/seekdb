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

//! Conversion between the UTF-8 database encoding and external byte strings.
use crate::{FunctionCall, FunctionError as Error};
use encoding_rs::EUC_KR;
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::Encoding;
use values::ScalarValue;

fn sequence(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("0x{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn invalid(encoding: Encoding, bytes: &[u8]) -> Error {
    let name = Encoding::name_of(encoding as i64);
    Error::Function(Box::new(Diagnostic::error(
        SqlState::CHARACTER_NOT_IN_REPERTOIRE,
        format!(
            r#"invalid byte sequence for encoding "{name}": {}"#,
            sequence(bytes)
        ),
    )))
}

fn unmapped(from: Encoding, to: Encoding, bytes: &[u8]) -> Error {
    let src = Encoding::name_of(from as i64);
    let dst = Encoding::name_of(to as i64);
    Error::Function(Box::new(Diagnostic::error(
        SqlState::UNTRANSLATABLE_CHARACTER,
        format!(
            r#"character with byte sequence {} in encoding "{src}" has no equivalent in encoding "{dst}""#,
            sequence(bytes)
        ),
    )))
}

fn encoding(call: &FunctionCall<'_>, direction: &str) -> Result<Encoding, Error> {
    let name = call.text(1)?;
    Encoding::parse(&name).ok_or_else(|| {
        Error::Function(Box::new(Diagnostic::error(
            SqlState::INVALID_PARAMETER_VALUE,
            format!(r#"invalid {direction} encoding name "{name}""#),
        )))
    })
}

fn utf8(bytes: &[u8]) -> Result<&str, Error> {
    std::str::from_utf8(bytes).map_err(|err| {
        let rest = &bytes[err.valid_up_to()..];
        let width = match rest[0] {
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            _ => 1,
        };
        invalid(Encoding::Utf8, &rest[..width.min(rest.len())])
    })
}

// The WHATWG codec covers the wider Windows-949 repertoire. PostgreSQL
// EUC_KR accepts only ASCII and pairs in the KS X 1001 code space.
fn valid_pair(bytes: &[u8]) -> bool {
    bytes.len() == 2 && bytes.iter().all(|b| (0xa1..=0xfe).contains(b))
}

// KS X 1001 includes U+327E (CIRCLED HANGUL IEUNG U) at 02-72.
// This position is unassigned in the Windows-949 mapping.
const POSTAL_MARK: [u8; 2] = [0xa2, 0xe8];

fn korean(bytes: &[u8]) -> Result<String, Error> {
    let mut remaining = bytes;
    let mut text = String::with_capacity(bytes.len());
    while let Some((&next, tail)) = remaining.split_first() {
        if next.is_ascii() {
            text.push(char::from(next));
            remaining = tail;
        } else {
            let pair = &remaining[..remaining.len().min(2)];
            if !valid_pair(pair) {
                return Err(invalid(Encoding::EucKr, pair));
            }
            if pair == POSTAL_MARK {
                text.push('㉾');
            } else {
                let s = EUC_KR
                    .decode_without_bom_handling_and_without_replacement(pair)
                    .ok_or_else(|| unmapped(Encoding::EucKr, Encoding::Utf8, pair))?;
                text.push_str(&s);
            }
            remaining = &remaining[2..];
        }
    }
    Ok(text)
}

pub(crate) fn convert_from(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let src = encoding(call, "source")?;
    let bytes = call.value(0)?.as_bytes()?.ok_or(Error::TypeMismatch)?;
    if bytes.contains(&0) {
        return Err(invalid(src, &[0]));
    }
    let decoded = match src {
        Encoding::Utf8 | Encoding::SqlAscii => return call.text_result(utf8(bytes)?),
        Encoding::Latin1 => bytes.iter().copied().map(char::from).collect(),
        Encoding::EucKr => korean(bytes)?,
    };
    call.text_result(&decoded)
}

pub(crate) fn convert_to(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let dst = encoding(call, "destination")?;
    if matches!(dst, Encoding::Utf8 | Encoding::SqlAscii) {
        return Ok(call.value(0)?.clone());
    }
    let input = call.text(0)?;
    let mut bytes = Vec::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_ascii() {
            bytes.push(ch as u8);
        } else if dst == Encoding::EucKr && ch == '㉾' {
            bytes.extend(POSTAL_MARK);
        } else if dst == Encoding::Latin1 && (ch as u32) <= 255 {
            bytes.push(ch as u8);
        } else {
            let mut raw = [0; 4];
            let s = ch.encode_utf8(&mut raw);
            if dst == Encoding::EucKr {
                let (pair, _, errors) = EUC_KR.encode(s);
                if !errors && valid_pair(&pair) {
                    bytes.extend_from_slice(&pair);
                    continue;
                }
            }
            return Err(unmapped(Encoding::Utf8, dst, s.as_bytes()));
        }
    }
    Ok(ScalarValue::binary(bytes.into()))
}
