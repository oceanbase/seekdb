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

use crate::{Error, Result, Statement};

const MAX_SCN: u64 = (1 << 62) - 1;

/// Decode the persisted SCN. Core cell values use the integer formats accepted
/// by the catalog, including octal and hexadecimal and a C string terminator.
pub fn parse_watermark(input: &[u8]) -> Result<u64> {
    if input.is_empty() {
        return Err(Error::InvalidData);
    }
    if input.len() >= 4096 {
        return Err(Error::Unexpected);
    }
    let data = input.split(|b| *b == 0).next().unwrap_or_default();
    if data.is_empty() {
        return Ok(0);
    }
    let first = data
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t'..=b'\r'))
        .ok_or(Error::InvalidData)?;
    let data = &data[first..];
    let (negative, digits) = match data.first() {
        Some(b'-') => (true, &data[1..]),
        Some(b'+') => (false, &data[1..]),
        _ => (false, data),
    };
    let (radix, digits) = if digits.starts_with(b"0x") || digits.starts_with(b"0X") {
        (16, &digits[2..])
    } else if digits.starts_with(b"0") {
        (8, digits)
    } else {
        (10, digits)
    };
    if digits.is_empty() {
        return Err(Error::InvalidData);
    }
    let mut value = 0_u64;
    for &byte in digits {
        let digit = char::from(byte).to_digit(radix).ok_or(Error::InvalidData)?;
        value = value
            .saturating_mul(radix.into())
            .saturating_add(digit.into());
    }
    if value > MAX_SCN || (negative && value != 0) {
        return Err(Error::InvalidArgument);
    }
    Ok(value)
}

/// Read the clock after locking the durable cell. Both the in-memory floor and
/// the persisted value must advance. A borrowed call never commits its owner.
pub fn renew_watermark(
    statement: &mut Statement<'_>,
    cached: u64,
    clock: impl FnOnce() -> Result<u64>,
) -> Result<u64> {
    let cell = statement.lock_unique_cell("__all_global_stat", "snapshot_gc_scn")?;
    let old = parse_watermark(cell.value().ok_or(Error::NullValue)?)?;
    let next = clock()?;
    if next > MAX_SCN || next <= cached || next <= old {
        return Err(Error::Unexpected);
    }
    cell.replace(next.to_string().as_bytes())?;
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_formats_and_diagnostics() {
        for (text, value) in [
            (b"16".as_slice(), 16),
            (b"  +020", 16),
            (b"\x0b0x10", 16),
            (b"-00", 0),
            (b"\0ignored", 0),
            (b"7\0tail", 7),
            (b"4611686018427387903", MAX_SCN),
        ] {
            assert_eq!(parse_watermark(text), Ok(value), "{text:?}");
        }
        for text in [
            b"".as_slice(),
            b" ",
            b"-",
            b"0x",
            b"08",
            b"1 ",
            b"999999999999999999999z",
        ] {
            assert_eq!(parse_watermark(text), Err(Error::InvalidData), "{text:?}");
        }
        for text in [
            b"-1".as_slice(),
            b"4611686018427387904",
            b"999999999999999999999",
        ] {
            assert_eq!(
                parse_watermark(text),
                Err(Error::InvalidArgument),
                "{text:?}"
            );
        }
        assert_eq!(parse_watermark(&[b'0'; 4095]), Ok(0));
        assert_eq!(parse_watermark(&[b'0'; 4096]), Err(Error::Unexpected));
    }
}
