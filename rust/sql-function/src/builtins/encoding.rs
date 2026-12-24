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
use encoding_rs::{EUC_JP, EUC_KR, GB18030};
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

pub(super) fn utf8_width(first: u8) -> usize {
    match first {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

pub(super) fn next_character(bytes: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    bytes.split_at_checked(utf8_width(bytes[0]))
        .ok_or_else(|| invalid(Encoding::Utf8, bytes))
}

fn utf8(bytes: &[u8]) -> Result<&str, Error> {
    charset::decode_utf8(bytes).map_err(|err| {
        let charset::EncodingError::InvalidInput { valid_up_to } = err else { return Error::InvalidText };
        let rest = &bytes[valid_up_to..];
        let width = utf8_width(rest[0]);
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
    call.text_result(&decode_bytes(src, bytes)?)
}

fn multibyte(src: Encoding, mut bytes: &[u8]) -> Result<String, Error> {
    let codec = if src == Encoding::EucJp { EUC_JP } else { GB18030 };
    let mut output = String::with_capacity(bytes.len());
    while let Some(&first) = bytes.first() {
        if first.is_ascii() {
            output.push(char::from(first));
            bytes = &bytes[1..];
            continue;
        }
        let width = match src {
            Encoding::EucJp if first == 0x8f => 3,
            Encoding::Gb18030 if bytes.get(1).is_some_and(u8::is_ascii_digit) => 4,
            _ => 2,
        };
        let code = &bytes[..bytes.len().min(width)];
        let valid = match (src, code) {
            (Encoding::EucJp, [0x8e, 0xa1..=0xdf]) => true,
            (Encoding::EucJp, [0x8f, 0xa1..=0xfe, 0xa1..=0xfe]) => true,
            (Encoding::EucJp, [0xa1..=0xfe, 0xa1..=0xfe]) => true,
            (Encoding::Gb18030, [0x81..=0xfe, 0x40..=0x7e | 0x80..=0xfe]) => true,
            (Encoding::Gb18030, [0x81..=0xfe, b'0'..=b'9', 0x81..=0xfe, b'0'..=b'9']) => true,
            _ => false,
        };
        if !valid { return Err(invalid(src, code)); }
        let decoded = codec.decode_without_bom_handling_and_without_replacement(code)
            .ok_or_else(|| unmapped(src, Encoding::Utf8, code))?;
        output.push_str(&decoded);
        bytes = &bytes[width..];
    }
    Ok(output)
}

pub fn decode_bytes(src: Encoding, bytes: &[u8]) -> Result<String, Error> {
    if bytes.contains(&0) {
        return Err(invalid(src, &[0]));
    }
    let decoded = match src {
        Encoding::Utf8 | Encoding::SqlAscii => utf8(bytes)?.to_owned(),
        Encoding::EucJp | Encoding::Gb18030 => multibyte(src, bytes)?,
        Encoding::Latin1 => bytes.iter().copied().map(char::from).collect(),
        Encoding::EucKr => korean(bytes)?,
    };
    Ok(decoded)
}

pub(crate) fn convert_to(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let dst = encoding(call, "destination")?;
    let value = call.value(0)?;
    if value.is_native_text() {
        let raw = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
        let text = utf8(raw)?;
        if text.contains('\0') {
            return Err(invalid(Encoding::Utf8, &[0]));
        }
    }
    if matches!(dst, Encoding::Utf8 | Encoding::SqlAscii) {
        return Ok(call.value(0)?.clone());
    }
    Ok(ScalarValue::binary(encode_text(dst, &call.text(0)?)?.into()))
}

pub fn encode_text(dst: Encoding, input: &str) -> Result<Vec<u8>, Error> {
    if matches!(dst, Encoding::Utf8 | Encoding::SqlAscii) {
        return Ok(input.as_bytes().to_vec());
    }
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
            if matches!(dst, Encoding::EucJp | Encoding::Gb18030) {
                let codec = if dst == Encoding::EucJp { EUC_JP } else { GB18030 };
                let (encoded, _, errors) = codec.encode(s);
                if !errors {
                    bytes.extend_from_slice(&encoded);
                    continue;
                }
            }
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
    Ok(bytes)
}
