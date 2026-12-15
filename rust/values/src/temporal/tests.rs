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

use super::*;

#[test]
fn finite_bounds_and_explicit_infinities_are_disjoint() {
    for (kind, bounds, low, high) in [
        (
            ValueKind::Date,
            DATE_DAYS,
            i64::from(i32::MIN),
            i64::from(i32::MAX),
        ),
        (ValueKind::DateTime, TIMESTAMP_MICROS, i64::MIN, i64::MAX),
        (ValueKind::Timestamp, TIMESTAMP_MICROS, i64::MIN, i64::MAX),
    ] {
        let first = Temporal::finite(kind, bounds.start).unwrap();
        let last = Temporal::finite(kind, bounds.end - 1).unwrap();
        for value in [low, high, bounds.start - 1, bounds.end] {
            assert_eq!(
                Temporal::finite(kind, value),
                Err(Error::TemporalOutOfRange)
            );
        }
        assert_eq!(
            Temporal::infinity(kind, true).unwrap().compare(first),
            Some(Ordering::Less)
        );
        assert_eq!(
            Temporal::infinity(kind, false).unwrap().compare(last),
            Some(Ordering::Greater)
        );
        for value in [low, high] {
            let infinity = Temporal::from_pg_encoded(kind, value).unwrap();
            let instant = infinity
                .assign(ValueKind::Timestamp, 0, Default::default())
                .unwrap()
                .unwrap();
            assert_eq!(
                instant,
                Temporal::infinity(ValueKind::Timestamp, value < 0).unwrap()
            );
            assert_eq!(
                instant.assign(ValueKind::Time, 6, Default::default()).unwrap(),
                None
            );
            assert!(instant.unix_micros().is_err());
        }
    }
    assert!(Temporal::date(i32::MIN).is_err());
    assert!(Temporal::time(-1).is_err());
    assert!(Temporal::time(MICROS_PER_DAY + 1).is_err());
    assert!(Temporal::time(MICROS_PER_DAY).is_ok());
    assert!(Temporal::infinity(ValueKind::Year, true).is_err());
    assert!(Temporal::infinity(ValueKind::Time, false).is_err());
    assert!(
        Temporal::datetime(TIMESTAMP_MICROS.end - 1)
            .unwrap()
            .assign(ValueKind::DateTime, 0, Default::default())
            .is_err()
    );
}

#[test]
fn gregorian_dates_and_fractional_seconds_match_pg() {
    let date = |s| Temporal::parse_canonical_literal(s, ValueKind::Date, 0).map(Temporal::encoded);
    assert_eq!(date(b"1970-01-01"), Ok(-10957));
    assert_eq!(date(b"2000-01-01"), Ok(0));
    assert_eq!(date(b"4714-11-24 BC"), Ok(DATE_DAYS.start));
    assert_eq!(date(b"5874897-12-31"), Ok(DATE_DAYS.end - 1));
    assert_eq!(
        date(b"0001-01-01").unwrap() - date(b"0001-12-31 BC").unwrap(),
        1
    );
    assert_eq!(
        date(b"2000-03-01").unwrap() - date(b"2000-02-28").unwrap(),
        2
    );
    for text in [
        b"0000-00-00",
        b"0000-01-01",
        b"2026-00-03",
        b"2026-01-00",
        b"2026-02-30",
        b"1900-02-29",
    ] {
        assert_eq!(date(text), Err(Error::TemporalOutOfRange));
    }
    assert_eq!(date(b"not-a-date"), Err(Error::InvalidTemporal));
    assert_eq!(
        Temporal::parse_canonical_literal(b"24:00:00.000001", ValueKind::Time, 6),
        Err(Error::TemporalOutOfRange)
    );
    assert_eq!(
        Temporal::parse_canonical_literal(b"24:00:00", ValueKind::Time, 6),
        Temporal::time(MICROS_PER_DAY)
    );
    for (text, expected) in [
        ("1999-12-31 23:59:59.999500", -1000),
        ("2000-01-01 00:00:00.000500", 1000),
        ("1999-12-31 24:00:00", 0),
        ("2000-01-01 23:59:59.999500", MICROS_PER_DAY),
    ] {
        assert_eq!(
            Temporal::parse_canonical_literal(text.as_bytes(), ValueKind::DateTime, 3),
            Temporal::datetime(expected)
        );
    }
    let previous = Temporal::datetime(-1).unwrap();
    assert_eq!(
        previous.assign(ValueKind::Date, 0, Default::default()).unwrap(),
        Some(Temporal::date(-1).unwrap())
    );
    assert_eq!(
        previous.assign(ValueKind::Time, 6, Default::default()).unwrap(),
        Some(Temporal::time(MICROS_PER_DAY - 1).unwrap())
    );
}

#[test]
fn callbacks_get_floor_unix_seconds_and_infinity_skips_them() {
    struct Zone;
    impl TimestampTimeZone for Zone {
        fn offset_at_utc(&self, seconds: i64) -> Result<i32, Error> {
            assert_eq!(seconds, -1);
            Ok(3600)
        }
        fn offset_at_local(&self, _: i64) -> Result<i32, Error> {
            panic!("unexpected offset lookup")
        }
    }
    let inputs = TemporalInputs {
        time_zone: Some(&Zone),
        ..Default::default()
    };
    let instant = Temporal::from_unix_micros(ValueKind::Timestamp, -1).unwrap();
    let local = instant.assign(ValueKind::DateTime, 6, inputs).unwrap().unwrap();
    assert_eq!(local.unix_micros(), Ok(3_599_999_999));
    assert_eq!(local.assign(ValueKind::DateTime, 6, inputs).unwrap(), Some(local));
    assert!(
        Temporal::infinity(ValueKind::DateTime, false)
            .unwrap()
            .assign(ValueKind::Timestamp, 0, inputs)
            .unwrap()
            .unwrap()
            .is_infinite()
    );
}
