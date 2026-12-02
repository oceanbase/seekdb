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
fn real_assignment_rounds_the_shortest_round_tripping_decimal() {
    let cents = DecimalType::new(16, 2).unwrap();
    let wide = DecimalType::new(32, 5).unwrap();
    let scale30 = DecimalType::new(65, 30).unwrap();
    for (value, target, expected) in [
        (1.005, cents, "1.01"),
        (-2.675, cents, "-2.68"),
        (1_234_567_890_123_456.25, wide, "1234567890123456.20000"),
        (f64::from(0.1_f32), scale30, "0.100000001490116120000000000000"),
        (5e-31, scale30, "0.000000000000000000000000000001"),
        (f64::from_bits(1), scale30, "0.000000000000000000000000000000"),
    ] {
        let result = assign_floating_decimal(value, target, AssignmentMode::Strict).unwrap();
        assert_eq!(result.to_sql_text(), expected);
    }
}

#[test]
fn real_assignment_distinguishes_source_overflow_from_target_range() {
    let target = DecimalType::new(4, 2).unwrap();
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
fn validates_declarations_in_sql_diagnostic_order() {
    assert_eq!(
        DecimalType::declare(0, 0).unwrap(),
        DecimalType::new(10, 0).unwrap()
    );
    assert_eq!(
        DecimalType::declare(65, 30).unwrap(),
        DecimalType::new(65, 30).unwrap()
    );
    assert_eq!(
        DecimalType::declare(u64::MAX, 31),
        Err(DeclarationError::PrecisionTooLarge)
    );
    assert_eq!(
        DecimalType::declare(5, 31),
        Err(DeclarationError::ScaleTooLarge)
    );
    assert_eq!(
        DecimalType::declare(5, 6),
        Err(DeclarationError::ScaleExceedsPrecision)
    );
}

#[test]
fn converts_nullable_procedure_assignments() {
    let target = DecimalType::declare(5, 2).unwrap();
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
    let target = DecimalType::declare(5, 2).unwrap();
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
