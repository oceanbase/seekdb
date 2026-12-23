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

//! The exclusion index stores a flags byte and two PostgreSQL timestamps.
//! Infinities are subtype values, distinct from missing bounds.
use super::{parse_range, Range};
use crate::postgres::{time::Time, timestamp, DateOrder, DateStyle, DateValue};
use std::ops::Bound::{self, Excluded, Included, Unbounded};

fn instant(raw: &str) -> Option<i64> {
    if raw == "infinity" {
        return Some(i64::MAX);
    }
    if raw == "-infinity" {
        return Some(i64::MIN);
    }
    let (text, bc) = raw.strip_suffix(" BC").map_or((raw, false), |s| (s, true));
    let (date, time) = text.split_once(' ')?;
    let date = if bc {
        format!("{date} BC")
    } else {
        date.to_owned()
    };
    let DateValue::Finite(day) = DateValue::parse_wall(&date, DateOrder::Ymd).ok()? else {
        return None;
    };
    timestamp::midnight(day)?.checked_add(Time::parse(time, None).ok()?.micros)
}
fn from_text(raw: &str) -> Option<Range<i64>> {
    let bound = |x:Bound<String>| {
        Some(match x {
            Included(s) => Included(instant(&s)?),
            Excluded(s) => Excluded(instant(&s)?),
            Unbounded => Unbounded,
        })
    };
    Some(match parse_range(raw).ok()? {
        Range::Empty => Range::Empty,
        Range::Span { lower, upper } => Range::Span {
            lower: bound(lower)?,
            upper: bound(upper)?,
        },
    })
}
pub fn display(range: Range<i64>, style: DateStyle) -> Option<String> {
    let text = |n| match n {
        i64::MIN => Some("-infinity".to_string()),
        i64::MAX => Some("infinity".to_string()),
        _ => style.timestamp(n, None),
    };
    let bound = |x| {
        Some(match x {
            Included(v) => Included(text(v)?),
            Excluded(v) => Excluded(text(v)?),
            Unbounded => Unbounded,
        })
    };
    Some(match range {
        Range::Empty => "empty".to_owned(),
        Range::Span { lower, upper } => Range::Span {
            lower: bound(lower)?,
            upper: bound(upper)?,
        }
        .to_string(),
    })
}
pub fn format(raw: &str, style: DateStyle) -> Option<String> {
    display(from_text(raw)?, style)
}
pub fn append(key: &mut Vec<u8>, raw: &[u8]) -> Option<()> {
    let span = from_text(std::str::from_utf8(raw).ok()?)?;
    let unpack = |x: Bound<i64>| match x {
        Unbounded => (0, 0),
        Included(v) => (1, v),
        Excluded(v) => (2, v),
    };
    let (flags, lo, hi) = match span {
        Range::Empty => (0x80, 0i64, 0i64),
        Range::Span { lower, upper } => {
            let (a, lo) = unpack(lower);
            let (b, hi) = unpack(upper);
            (a | (b << 2), lo, hi)
        }
    };
    key.push(flags);
    key.extend_from_slice(&lo.to_be_bytes());
    key.extend_from_slice(&hi.to_be_bytes());
    Some(())
}
pub fn read(key: &[u8]) -> Option<Range<i64>> {
    let (&flag, bytes) = key.split_first()?;
    if flag == 0x80 {
        return Some(Range::Empty);
    }
    let decode = |tag: u8, data: &[u8]| {
        let n = i64::from_be_bytes(data.try_into().ok()?);
        match tag {
            0 => Some(Unbounded),
            1 => Some(Included(n)),
            2 => Some(Excluded(n)),
            _ => None,
        }
    };
    let (lo, hi) = bytes.split_at_checked(8)?;
    Some(Range::Span {
        lower: decode(flag & 3, lo)?,
        upper: decode(flag >> 2, hi)?,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinct_unbounded_and_infinite_endpoints() {
        for input in [
            "empty",
            "(,)",
            "(-infinity,infinity]",
            r#"["2010-01-01 00:00:00","2010-01-01 00:00:00.01")"#,
        ] {
            let mut bytes = Vec::new();
            append(&mut bytes, input.as_bytes()).unwrap();
            assert_eq!(
                display(read(&bytes).unwrap(), DateStyle::Iso).unwrap(),
                input
            );
        }
    }
}
