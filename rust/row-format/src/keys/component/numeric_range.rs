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

//! Ordered numeric range keys. Use the scalar NUMERIC codec for finite
//! bounds. The covering image preserves display scales outside the key.
use super::{decimal_key, restore_numeric, Error};
use sql_types::{
    postgres::range::{parse_multirange, parse_range, Range},
    SqlType,
};
use std::ops::Bound::{self, Excluded, Included, Unbounded};
use values::{Decimal, ScalarValue};

fn span(key: &mut Vec<u8>, range: Range<String>) -> Result<(), Error> {
    let Range::Span { lower, upper } = range else {
        key.push(0);
        return Ok(());
    };
    key.push(1);
    for (is_lower, bound) in [(true, lower), (false, upper)] {
        // An unbounded start sorts first, an unbounded end last. At an
        // equal value an exclusive start sorts last, an exclusive end first.
        let inclusive = matches!(bound, Included(_));
        match bound {
            Unbounded => key.push(u8::from(!is_lower)),
            Included(s) | Excluded(s) => {
                key.push(u8::from(is_lower));
                decimal_key(
                    key,
                    &Decimal::from_sql_text(s.as_bytes()).map_err(|_| Error::InvalidRow)?,
                );
                key.push(u8::from(inclusive != is_lower));
            }
        }
    }
    Ok(())
}

pub(super) fn append(key: &mut Vec<u8>, value: &ScalarValue, multi: bool) -> Result<(), Error> {
    let raw = value.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
    let input = std::str::from_utf8(raw).map_err(|_| Error::InvalidRow)?;
    key.push(0);
    write(key, input, multi)
}

pub(super) fn write(key: &mut Vec<u8>, input: &str, multi: bool) -> Result<(), Error> {
    if multi {
        // Normalized multiranges never contain empty members.
        for r in parse_multirange(input).map_err(|_| Error::InvalidRow)? {
            span(key, r)?;
        }
        key.push(0);
    } else {
        span(key, parse_range(input).map_err(|_| Error::InvalidRow)?)?;
    }
    Ok(())
}

fn flag(key: &mut &[u8]) -> Result<bool, Error> {
    match key.split_off_first() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => Err(Error::InvalidRow),
    }
}

fn bound(key: &mut &[u8], lower: bool) -> Result<Bound<String>, Error> {
    if flag(key)? != lower {
        return Ok(Unbounded);
    }
    let n = restore_numeric(key)?
        .as_decimal()
        .ok()
        .flatten()
        .ok_or(Error::InvalidRow)?
        .to_sql_text();
    Ok(if flag(key)? == lower {
        Excluded(n)
    } else {
        Included(n)
    })
}

pub(super) fn restore(key: &mut &[u8], ty: &SqlType) -> Result<ScalarValue, Error> {
    let text = read(key, ty.oid().is_multirange())?;
    ScalarValue::from_bytes(ty, text.as_bytes()).map_err(|_| Error::InvalidRow)
}

pub(super) fn read(key: &mut &[u8], multi: bool) -> Result<String, Error> {
    let mut result = String::new();
    if multi {
        result.push('{');
    }
    while flag(key)? {
        let range = Range::Span {
            lower: bound(key, true)?,
            upper: bound(key, false)?,
        };
        if multi && result.len() > 1 {
            result.push(',');
        }
        result.push_str(&range.to_string());
        if !multi {
            break;
        }
    }
    if multi {
        result.push('}');
    }
    if result.is_empty() {
        result.push_str("empty");
    }
    Ok(result)
}
