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

use super::*;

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
fn assigns_runtime_decimal_and_reports_only_the_requested_diagnostic() {
    let target = DecimalType::declare(5, 2).unwrap();
    for mode in [
        AssignmentMode::Strict,
        AssignmentMode::Clamp,
        AssignmentMode::ClampWithWarning,
    ] {
        let value = Decimal::from_sql_text(b"1.236").unwrap();
        let result = assign_decimal(Some(&value), target, mode).unwrap();
        assert_eq!(result.value.unwrap().to_sql_text(), "1.24");
        assert_eq!(result.warning, None);
        assert_eq!(
            assign_decimal(None, target, mode),
            Ok(Assignment {
                value: None,
                warning: None
            })
        );
    }
    for (source, expected) in [(b"999.995".as_slice(), "999.99"), (b"-999.995", "-999.99")] {
        let value = Decimal::from_sql_text(source).unwrap();
        assert_eq!(
            assign_decimal(Some(&value), target, AssignmentMode::Strict),
            Err(DecimalError::OutOfRange)
        );
        let silent = assign_decimal(Some(&value), target, AssignmentMode::Clamp).unwrap();
        assert_eq!(silent.value.as_ref().unwrap().to_sql_text(), expected);
        assert_eq!(silent.warning, None);
        let warned =
            assign_decimal(Some(&value), target, AssignmentMode::ClampWithWarning).unwrap();
        assert_eq!(warned.value, silent.value);
        assert_eq!(warned.warning, Some(AssignmentWarning::OutOfRange));
    }
}
