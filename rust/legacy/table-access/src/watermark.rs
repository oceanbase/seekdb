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

use crate::{CatalogTable, Error, ReadStatement, Result, Statement};
use sql_decimal::Decimal;

const MAX_SCN: u64 = (1 << 62) - 1;
const GLOBAL_STAT_TABLE: &str = "__all_global_stat";
const APPLIED_SCN: &str = "change_stream_applied_scn";
const MINIMUM_LSN: &str = "change_stream_min_dep_lsn";
const RESUME_END_LSN: &str = "change_stream_resume_end_lsn";
const RESUME_SCHEMA_VERSION: &str = "change_stream_resume_schema_version";

pub(crate) fn replay_position(statement: &ReadStatement<'_>) -> Result<(i64, i64, i64, u64)> {
    Ok((
        minimum_dependent_lsn(statement)?,
        read_global_value(statement, RESUME_END_LSN, decode_lsn)?,
        read_global_value(statement, RESUME_SCHEMA_VERSION, decode_lsn)?,
        applied_scn(statement)?,
    ))
}

/// Persist the WAL replay floor and the catalog cursor position in one transaction.
pub(crate) fn store_replay_position(lsn: i64, end_lsn: i64, version: i64, seed_scn: Option<i64>) -> Result<()> {
    if lsn < 0 || end_lsn < lsn || version < 0
        || (lsn == 0 && end_lsn != 0) || (lsn == 0) != (version == 0)
    {
        return Err(Error::InvalidArgument);
    }
    crate::write_transaction(|statement| {
        if let Some(scn) = seed_scn {
            if scn < 0 {
                return Err(Error::InvalidArgument);
            }
            if scn as u64 > applied_scn(&statement.reader())? {
                publish_applied_scn(statement, scn)?;
            }
        }
        for (name, value) in [(MINIMUM_LSN, lsn), (RESUME_END_LSN, end_lsn), (RESUME_SCHEMA_VERSION, version)] {
            let cell = statement.lock_cell(GLOBAL_STAT_TABLE, 1, name)?;
            cell.replace(value.to_string().as_bytes())?;
        }
        Ok(())
    })
}

/// Decode the persisted SCN. Core cell values use the integer formats accepted
/// by the catalog, including octal and hexadecimal and a C string terminator.
pub fn parse_watermark(input: &[u8]) -> Result<u64> {
    let (negative, magnitude) = parse_catalog_number(input)?;
    let value = magnitude.ok_or(Error::InvalidArgument)?;
    if value > MAX_SCN || (negative && value != 0) {
        return Err(Error::InvalidArgument);
    }
    Ok(value)
}

// Preserve the end-pointer check even after overflow. The signed and unsigned
// catalog fields apply different rules once the complete number is consumed.
fn parse_catalog_number(input: &[u8]) -> Result<(bool, Option<u64>)> {
    if input.is_empty() {
        return Err(Error::InvalidData);
    }
    if input.len() >= 4096 {
        return Err(Error::Unexpected);
    }
    let data = input.split(|b| *b == 0).next().unwrap_or_default();
    if data.is_empty() {
        return Ok((false, Some(0)));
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
    let mut value = Some(0_u64);
    for &byte in digits {
        let digit = char::from(byte).to_digit(radix).ok_or(Error::InvalidData)?;
        value = value.and_then(|v| v.checked_mul(radix.into())?.checked_add(digit.into()));
    }
    Ok((negative, value))
}

fn read_global_value<T>(
    statement: &ReadStatement<'_>,
    column: &str,
    decode: impl Fn(&[u8]) -> Result<T>,
) -> Result<T> {
    statement
        .find_first(
            CatalogTable::CoreCells,
            Some(GLOBAL_STAT_TABLE.as_bytes()),
            &["column_name", "column_value"],
            |row| {
                if row.text_equals(0, column.as_bytes())? {
                    let bytes = row.bytes(1)?.ok_or(Error::NullValue)?;
                    return decode(bytes).map(Some);
                }
                Ok(None)
            },
        )?
        .ok_or(Error::EndOfIteration)
}

pub fn applied_scn(statement: &ReadStatement<'_>) -> Result<u64> {
    read_global_value(statement, APPLIED_SCN, decode_applied_scn)
}

pub(crate) fn decode_applied_scn(bytes: &[u8]) -> Result<u64> {
    if bytes.is_empty() {
        return Ok(0);
    }
    let (negative, magnitude) = parse_catalog_number(bytes)?;
    let magnitude = magnitude.ok_or(Error::InvalidArgument)?;
    // This field historically uses strtoull, which negates in unsigned arithmetic.
    let value = if negative {
        magnitude.wrapping_neg()
    } else {
        magnitude
    };
    (value <= MAX_SCN)
        .then_some(value)
        .ok_or(Error::InvalidArgument)
}

pub fn minimum_dependent_lsn(statement: &ReadStatement<'_>) -> Result<i64> {
    read_global_value(statement, MINIMUM_LSN, decode_lsn)
}

fn global_cell_keys(statement: &ReadStatement<'_>, column: &str) -> Result<Vec<(i64, String)>> {
    let mut keys = Vec::new();
    statement.scan_text_prefix(
        CatalogTable::CoreCells,
        GLOBAL_STAT_TABLE.as_bytes(),
        &["row_id", "column_name"],
        |row| {
            if row.text_equals(1, column.as_bytes())? {
                let id = row.integer(0)?.ok_or(Error::NullValue)?;
                let name = std::str::from_utf8(row.bytes(1)?.ok_or(Error::NullValue)?)
                    .map_err(|_| Error::InvalidData)?;
                keys.push((id, name.to_owned()));
            }
            Ok(())
        },
    )?;
    Ok(keys)
}

/// Publish the batch and its plugin writes in the caller's transaction. The
/// dispatcher serializes finishers before they borrow this statement.
pub fn publish_applied_scn(statement: &mut Statement<'_>, commit_version: i64) -> Result<()> {
    let keys = global_cell_keys(&statement.reader(), APPLIED_SCN)?;
    if keys.is_empty() {
        return Err(Error::EndOfIteration);
    }
    let target = if commit_version == i64::MAX {
        MAX_SCN
    } else {
        commit_version as u64
    };
    let number = Decimal::from_integer(i128::from(target));
    let bytes = target.to_string();
    for (index, (id, name)) in keys.iter().enumerate() {
        let cell = statement.lock_cell(GLOBAL_STAT_TABLE, *id, name)?;
        let value = cell.value();
        if index == 0 {
            let old = decode_applied_scn(value.ok_or(Error::NullValue)?)?;
            if old > commit_version as u64 {
                return Err(Error::Unexpected);
            }
            if target > MAX_SCN {
                return Err(Error::InvalidArgument);
            }
        }
        if below_progress(value, &number)? {
            cell.replace(bytes.as_bytes())?;
        }
    }
    Ok(())
}

// The conditional write compares decimal values even when the stored SCN was
// successfully decoded as octal or hexadecimal. A NULL comparison skips the row.
fn below_progress(value: Option<&[u8]>, target: &Decimal) -> Result<bool> {
    let Some(value) = value else { return Ok(false) };
    let decimal = if value.is_empty() {
        Decimal::from_integer(0)
    } else {
        Decimal::from_sql_text(value.trim_ascii()).map_err(|_| Error::TruncatedWrongValue)?
    };
    Ok(decimal.compare(target).is_lt())
}

fn decode_lsn(bytes: &[u8]) -> Result<i64> {
    if bytes.is_empty() {
        return Ok(0);
    }
    let (negative, magnitude) = parse_catalog_number(bytes)?;
    let value = magnitude.and_then(|v| i64::try_from(v).ok());
    Ok(if negative {
        value.map_or(i64::MIN, |v| -v)
    } else {
        value.unwrap_or(i64::MAX)
    })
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
    fn conditional_progress_writes_use_exact_decimal_order() {
        let target = Decimal::from_integer(43);
        assert_eq!(below_progress(None, &target), Ok(false));
        assert_eq!(below_progress(Some(b""), &target), Ok(true));
        assert_eq!(below_progress(Some(b"  +041"), &target), Ok(true));
        assert_eq!(below_progress(Some(b"052"), &target), Ok(false));
        assert_eq!(
            below_progress(Some(b"0x2a"), &target),
            Err(Error::TruncatedWrongValue)
        );
        assert_eq!(
            below_progress(
                Some(b"9007199254740992"),
                &Decimal::from_integer(9007199254740993)
            ),
            Ok(true)
        );
    }

    #[test]
    fn persisted_progress_uses_the_field_integer_domain() {
        let negative_max = b"-18446744073709551615";
        assert_eq!(parse_watermark(negative_max), Err(Error::InvalidArgument));
        assert_eq!(decode_applied_scn(negative_max), Ok(1));
        assert_eq!(decode_lsn(negative_max), Ok(i64::MIN));
        assert_eq!(decode_lsn(b"18446744073709551616"), Ok(i64::MAX));
        assert_eq!(
            decode_applied_scn(b"-18446744073709551616"),
            Err(Error::InvalidArgument)
        );
        assert_eq!(
            decode_lsn(b"-18446744073709551616x"),
            Err(Error::InvalidData)
        );
        assert_eq!(decode_lsn(b"0x12\0tail"), Ok(18));
        assert_eq!(decode_applied_scn(b""), Ok(0));
        assert_eq!(decode_lsn(b""), Ok(0));
    }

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
