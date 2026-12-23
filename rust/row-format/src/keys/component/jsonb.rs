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

//! JSONB uses canonical JSON text in SQL values, but compares by type,
//! container size and child values. Only numeric display scales are lossy.
use super::{append_bytes, decimal_key, read_bytes, restore_numeric, take, Error};
use json::postgres::{array_elements, extract_path, object_entries, quoted, ObjectOutput};
use sql_types::SqlType;
use values::{Decimal, ScalarValue};

fn text(field: &ScalarValue) -> Result<&str, Error> {
    let bytes = field.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
    std::str::from_utf8(bytes).map_err(|_| Error::InvalidRow)
}

pub(super) fn append(key: &mut Vec<u8>, field: &ScalarValue) -> Result<(), Error> {
    key.push(0);
    write(key, text(field)?, 0)
}

pub(super) fn write(key: &mut Vec<u8>, input: &str, depth: u32) -> Result<(), Error> {
    if depth > json::DEFAULT_MAX_DEPTH {
        return Err(Error::InvalidRow);
    }
    match input.as_bytes() {
        // A root scalar in PostgreSQL corresponds to a one-element array.
        b"[]" if depth == 0 => key.push(0),
        b"null" => key.push(1),
        [b'"', ..] => {
            key.push(2);
            let s = extract_path(input, &[], true)
                .ok()
                .flatten()
                .ok_or(Error::InvalidRow)?;
            append_bytes(key, s.as_bytes());
        }
        [b'-' | b'0'..=b'9', ..] => {
            key.push(3);
            decimal_key(
                key,
                &Decimal::from_sql_text(input.as_bytes()).map_err(|_| Error::InvalidRow)?,
            );
        }
        b"false" => key.push(4),
        b"true" => key.push(5),
        [b'[', ..] => {
            key.push(6);
            let items = array_elements(input).map_err(|_| Error::InvalidRow)?;
            key.extend_from_slice(
                &u32::try_from(items.len())
                    .map_err(|_| Error::RowTooLarge)?
                    .to_be_bytes(),
            );
            for item in items {
                write(key, item, depth + 1)?;
            }
        }
        [b'{', ..] => {
            key.push(7);
            let fields =
                object_entries(input, ObjectOutput::Jsonb).map_err(|_| Error::InvalidRow)?;
            key.extend_from_slice(
                &u32::try_from(fields.len())
                    .map_err(|_| Error::RowTooLarge)?
                    .to_be_bytes(),
            );
            for (name, value) in fields {
                append_bytes(key, name.as_bytes());
                write(key, &value.ok_or(Error::InvalidRow)?, depth + 1)?;
            }
        }
        _ => return Err(Error::InvalidRow),
    }
    Ok(())
}

pub(super) fn restore(key: &mut &[u8], ty: &SqlType) -> Result<ScalarValue, Error> {
    let mut out = String::new();
    read(key, &mut out, 0)?;
    ScalarValue::from_bytes(ty, out.as_bytes()).map_err(|_| Error::InvalidRow)
}

fn string(key: &mut &[u8], out: &mut String) -> Result<(), Error> {
    let bytes = read_bytes(key)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| Error::InvalidRow)?;
    quoted(text, out).map_err(|_| Error::InvalidRow)
}

pub(super) fn read(key: &mut &[u8], out: &mut String, depth: u32) -> Result<(), Error> {
    if depth > json::DEFAULT_MAX_DEPTH {
        return Err(Error::InvalidRow);
    }
    match key.split_off_first().ok_or(Error::InvalidRow)? {
        0 if depth == 0 => out.push_str("[]"),
        1 => out.push_str("null"),
        2 => string(key, out)?,
        3 => {
            let n = restore_numeric(key)?;
            let value = n
                .as_decimal()
                .ok()
                .flatten()
                .filter(|n| n.is_finite())
                .ok_or(Error::InvalidRow)?;
            out.push_str(&value.to_sql_text());
        }
        4 => out.push_str("false"),
        5 => out.push_str("true"),
        tag @ (6 | 7) => {
            let object = *tag == 7;
            out.push(if object { '{' } else { '[' });
            for i in 0..u32::from_be_bytes(take(key)?) {
                if i > 0 {
                    out.push_str(", ");
                }
                if object {
                    string(key, out)?;
                    out.push_str(": ");
                }
                read(key, out, depth + 1)?;
            }
            out.push(if object { '}' } else { ']' });
        }
        _ => return Err(Error::InvalidRow),
    }
    if out.len() > storage_row::MAX_ROW_BYTES {
        return Err(Error::RowTooLarge);
    }
    Ok(())
}

// Both arguments to this walk come from canonical JSONB. Numbers have no
// exponents, quoted keys and strings may contain escaped quotes or digits.
fn numbers(
    input: &str,
    mut visit: impl FnMut(usize, u16) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut bytes = input.bytes().enumerate().peekable();
    while let Some((start, b)) = bytes.next() {
        match b {
            b'"' => loop {
                match bytes.next().ok_or(Error::InvalidRow)?.1 {
                    b'\\' => {
                        bytes.next().ok_or(Error::InvalidRow)?;
                    }
                    b'"' => break,
                    _ => {}
                }
            },
            b'0'..=b'9' => {
                let mut end = start + 1;
                let mut point = None;
                while let Some((i, byte)) = bytes.next_if(|(_, b)| b.is_ascii_digit() || *b == b'.')
                {
                    if byte == b'.' {
                        point = Some(i + 1);
                    }
                    end = i + 1;
                }
                let scale =
                    u16::try_from(end - point.unwrap_or(end)).map_err(|_| Error::InvalidRow)?;
                visit(end, scale)?;
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn save(field: &ScalarValue, put: impl FnMut(&[u8])) -> Result<(), Error> {
    save_scales(text(field)?, put)
}

// Canonical NUMERIC elements are single numeric tokens. NaN and infinity
// have no digits and hence no scale to preserve.
pub(super) fn save_scales(input: &str, mut put: impl FnMut(&[u8])) -> Result<(), Error> {
    numbers(input, |_, scale| {
        put(&scale.to_le_bytes());
        Ok(())
    })
}

pub(super) fn complete(
    field: &mut ScalarValue,
    ty: &SqlType,
    image: &mut &[u8],
) -> Result<(), Error> {
    if let Some(result) = restore_scales(text(field)?, image)? {
        *field = ScalarValue::from_bytes(ty, result.as_bytes()).map_err(|_| Error::InvalidRow)?;
    }
    Ok(())
}

pub(super) fn restore_scales(input: &str, image: &mut &[u8]) -> Result<Option<String>, Error> {
    let mut result = String::new();
    let mut start = 0;
    numbers(input, |end, scale| {
        let wanted = u16::from_le_bytes(take(image)?);
        if wanted > values::decimal::MAX_SCALE || wanted < scale {
            return Err(Error::InvalidRow);
        }
        if wanted > scale {
            result.push_str(&input[start..end]);
            if scale == 0 {
                result.push('.');
            }
            result.extend(std::iter::repeat_n('0', usize::from(wanted - scale)));
            if result.len() > storage_row::MAX_ROW_BYTES {
                return Err(Error::RowTooLarge);
            }
            start = end;
        }
        Ok(())
    })?;
    if start == 0 {
        return Ok(None);
    }
    result.push_str(&input[start..]);
    Ok(Some(result))
}
