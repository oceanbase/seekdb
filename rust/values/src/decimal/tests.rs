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
use sql_types::Oid;

#[test]
fn square_root_rounds_once_at_the_requested_scale() {
    let target = &SqlType::decimal(6, 2).unwrap();
    for (input, expected) in [
        ("0", "0.00"),
        ("1.010024999999999999999999999999", "1.00"),
        ("1.010025", "1.01"),
        ("2", "1.41"),
        ("99.9999", "10.00"),
    ] {
        let value = Decimal::from_sql_text(input.as_bytes()).unwrap();
        assert_eq!(value.square_root(target).unwrap().to_sql_text(), expected, "{input}");
    }
    assert_eq!(
        Decimal::from_integer(-1).square_root(target),
        Err(DecimalError::NegativeSquareRoot)
    );
    assert_eq!(
        Decimal::from_integer(100_000_000).square_root(target),
        Err(DecimalError::OutOfRange)
    );
}

#[test]
fn real_assignment_rounds_the_shortest_round_tripping_decimal() {
    let cents = &SqlType::decimal(16, 2).unwrap();
    let wide = &SqlType::decimal(32, 5).unwrap();
    let scale30 = &SqlType::decimal(65, 30).unwrap();
    for (value, target, expected) in [
        (1.005, cents, "1.01"),
        (-2.675, cents, "-2.68"),
        (
            1_234_567_890_123_456.0 + 0.25,
            wide,
            "1234567890123456.20000",
        ),
        (
            f64::from(0.1_f32),
            scale30,
            "0.100000001490116120000000000000",
        ),
        (5e-31, scale30, "0.000000000000000000000000000001"),
        (
            f64::from_bits(1),
            scale30,
            "0.000000000000000000000000000000",
        ),
    ] {
        let result = assign_floating_decimal(value, target, AssignmentMode::Strict).unwrap();
        assert_eq!(result.to_sql_text(), expected);
    }
}

#[test]
fn real_assignment_distinguishes_source_overflow_from_target_range() {
    let target = &SqlType::decimal(4, 2).unwrap();
    assert_eq!(
        assign_floating_decimal(99.995, target, AssignmentMode::Strict),
        Err(DecimalError::OutOfRange),
    );
    assert_eq!(
        assign_floating_decimal(-99.995, target, AssignmentMode::Clamp).unwrap().to_sql_text(),
        "-99.99",
    );
    assert_eq!(
        assign_floating_decimal(1e125, target, AssignmentMode::Clamp).unwrap().to_sql_text(),
        "99.99",
    );
    assert_eq!(
        assign_floating_decimal(1e126, target, AssignmentMode::Clamp),
        Err(DecimalError::FloatingSourceOutOfRange),
    );
}

#[test]
fn converts_nullable_decimal_assignments() {
    let target = &SqlType::declare_decimal(5, 2).unwrap();
    let strict = AssignmentContext {
        mode: AssignmentMode::Strict,
        warn_on_truncation: false,
    };
    let relaxed = AssignmentContext {
        mode: AssignmentMode::Clamp,
        ..strict
    };
    for context in [strict, relaxed] {
        let rounded = Decimal::from_sql_text(b"1.236").unwrap();
        let assignment = assign_decimal(Some(&rounded), target, context);
        assert_eq!(assignment.value.unwrap().unwrap().to_sql_text(), "1.24");
        assert_eq!(assignment.warning, None);
        assert_eq!(
            assign_decimal(None, target, context),
            Assignment {
                value: Ok(None),
                warning: None
            }
        );
    }
    for (text, limit) in [(b"999.995".as_slice(), "999.99"), (b"-999.995", "-999.99")] {
        let input = Decimal::from_sql_text(text).unwrap();
        let failed = assign_decimal(Some(&input), target, strict);
        assert_eq!(failed.value, Err(DecimalError::OutOfRange));
        assert_eq!(failed.warning, None);
        let clamped = assign_decimal(Some(&input), target, relaxed);
        assert_eq!(clamped.value.unwrap().unwrap().to_sql_text(), limit);
        assert_eq!(clamped.warning, None);
    }
}

#[test]
fn column_truncation_is_reported_independently_of_range_failure() {
    let target = &SqlType::declare_decimal(5, 2).unwrap();
    let context = AssignmentContext {
        mode: AssignmentMode::Strict,
        warn_on_truncation: true,
    };
    let assign = |text| {
        let input = Decimal::from_sql_text(text).unwrap();
        assign_decimal(Some(&input), target, context)
    };
    let rounded = assign(b"1.236");
    assert_eq!(rounded.value.unwrap().unwrap().to_sql_text(), "1.24");
    assert_eq!(rounded.warning, Some(AssignmentWarning::DataTruncated));
    let exact = assign(b"1.230");
    assert_eq!(exact.value.unwrap().unwrap().to_sql_text(), "1.23");
    assert_eq!(exact.warning, None);
    assert_eq!(
        assign(b"999.995"),
        Assignment {
            value: Err(DecimalError::OutOfRange),
            warning: Some(AssignmentWarning::DataTruncated),
        }
    );
    assert_eq!(
        assign(b"1000"),
        Assignment {
            value: Err(DecimalError::OutOfRange),
            warning: None
        }
    );
    let relaxed = AssignmentContext {
        mode: AssignmentMode::Clamp,
        ..context
    };
    let carry = Decimal::from_sql_text(b"999.995").unwrap();
    let clamped = assign_decimal(Some(&carry), target, relaxed);
    assert_eq!(clamped.value.unwrap().unwrap().to_sql_text(), "999.99");
    assert_eq!(clamped.warning, Some(AssignmentWarning::DataTruncated));
}

#[test]
fn decimal_operations_require_decimal_targets() {
    let x = Decimal::from_integer(12);
    assert_eq!(x.cast(&Oid::INT4.sql_type()), Err(DecimalError::InvalidType));
    assert_eq!(x.add(&x, &Oid::INT4.sql_type()), Err(DecimalError::InvalidType));
}

#[test]
fn unmodified_numeric_keeps_result_scale_and_checks_finite_limits() {
    let numeric = sql_types::postgres::Oid::NUMERIC.sql_type();
    let parse = |s: &str| Decimal::parse_literal(s.as_bytes(), &numeric).unwrap();
    let n = parse("-1.2350");
    let cents = SqlType::numeric(9, 2).unwrap();
    assert_eq!(n.cast(&numeric).unwrap(), n);
    assert_eq!(n.cast(&cents).unwrap().to_sql_text(), "-1.24");
    assert_eq!(n.absolute(&numeric).unwrap().to_sql_text(), "1.2350");
    assert_eq!(
        n.add(&parse("2"), &numeric).unwrap().to_sql_text(),
        "0.7650"
    );
    assert_eq!(
        n.sub(&parse("2"), &numeric).unwrap().to_sql_text(),
        "-3.2350"
    );
    assert_eq!(
        n.mul(&parse("2.0"), &numeric).unwrap().to_sql_text(),
        "-2.47000"
    );
    let fractional = parse(&format!("0.{}1", "0".repeat(29)));
    assert_eq!(
        fractional.mul(&n, &numeric).unwrap().to_sql_text(),
        format!("-0.{}12350", "0".repeat(29))
    );
    let fractional = parse(&format!("0.{}1", "0".repeat(61)));
    assert_eq!(
        fractional.mul(&n, &numeric).unwrap().to_sql_text(),
        format!("-0.{}12350", "0".repeat(61))
    );
    let large = parse(&format!("1{}", "0".repeat(Decimal::MAX_INTEGER_DIGITS / 2)));
    assert_eq!(large.mul(&large, &numeric), Err(DecimalError::OutOfRange));
    let next = parse(&"9".repeat(65)).add(&parse("1"), &numeric).unwrap();
    assert_eq!(next.to_sql_text(), format!("1{}", "0".repeat(65)));
    assert_eq!(
        next.cast(&SqlType::decimal(65, 0).unwrap()),
        Err(DecimalError::OutOfRange)
    );
    let limit = parse(&"9".repeat(Decimal::MAX_INTEGER_DIGITS));
    assert_eq!(
        limit.add(&parse("1"), &numeric),
        Err(DecimalError::OutOfRange)
    );
    let context = AssignmentContext {
        mode: AssignmentMode::Strict,
        warn_on_truncation: true,
    };
    for value in [None, Some(n)] {
        let assigned = assign_decimal(value.as_ref(), &numeric, context);
        assert_eq!(assigned.value.unwrap(), value);
        assert_eq!(assigned.warning, None);
    }
}

#[test]
fn partial_statistics_align_both_coefficients_before_rounding() {
    fn part(values: &[&str]) -> NumericAccumulator {
        let mut state = NumericAccumulator::default();
        for value in values {
            state.add(&Decimal::from_sql_text(value.as_bytes()).unwrap(), true).unwrap();
        }
        state
    }
    let a = part(&["-9223372036854775809", "3"]);
    let b = part(&["0.000003", "9223372036854775806.2"]);
    let all = part(&["-9223372036854775809", "3", "0.000003", "9223372036854775806.2"]);
    for (left, right) in [(&a, &b), (&b, &a)] {
        let mut merged = left.clone();
        merged.merge_partial(&right.partial_bytes()).unwrap();
        merged.merge_partial(&part(&[]).partial_bytes()).unwrap();
        assert_eq!(merged.clone().total(true).unwrap(), all.clone().total(true).unwrap());
        assert_eq!(merged.variance(true, false).unwrap(), all.clone().variance(true, false).unwrap());
    }
    let mut special = part(&["Infinity"]);
    special.merge_partial(&part(&["-Infinity"]).partial_bytes()).unwrap();
    assert_eq!(special.total(false).unwrap().unwrap().to_sql_text(), "NaN");
}

#[test]
fn decimal_comparison_ignores_display_scale_and_preserves_total_order() {
    for (left, right, expected) in [
        ("1.23", "1.24", Ordering::Less),
        ("-1.2", "-1.20", Ordering::Equal),
        ("-1.2", "-1.199", Ordering::Less),
        ("1.201", "1.2", Ordering::Greater),
        ("-0.000", "0", Ordering::Equal),
        ("-Infinity", "-10000000000", Ordering::Less),
        ("Infinity", "NaN", Ordering::Less),
        ("NaN", "NaN", Ordering::Equal),
    ] {
        let a = Decimal::from_sql_text(left.as_bytes()).unwrap();
        let b = Decimal::from_sql_text(right.as_bytes()).unwrap();
        assert_eq!(a.compare(&b), expected, "{left} vs {right}");
        assert_eq!(b.compare(&a), expected.reverse(), "{right} vs {left}");
    }
}
