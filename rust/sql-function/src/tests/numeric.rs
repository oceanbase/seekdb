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
use sql_types::{postgres::routines::Arithmetic, IntegerWidth};
use values::Decimal;

fn decimal(value: &str) -> ScalarValue {
    ScalarValue::decimal(Decimal::from_sql_text(value.as_bytes()).unwrap()).unwrap()
}

#[test]
fn direct_calls_and_operators_use_the_same_implementation_and_check_result_width() {
    let mut call = description(procedure::INT4PL);
    let direct = FunctionManager::prepare(call.clone()).unwrap();
    call.operator_oid = Some(
        sql_types::postgres::builtins::OPERATORS
            .iter()
            .find(|operator| operator.procedure.oid == procedure::INT4PL)
            .unwrap()
            .oid,
    );
    let operator = FunctionManager::prepare(call).unwrap();
    assert_ne!(direct, operator);
    with_context(|context| {
        for info in [direct, operator] {
            let one = ScalarValue::integer(1);
            assert_eq!(
                info.invoke(&[one.clone(), one.clone()], &context),
                Ok(ScalarValue::integer(2))
            );
            assert_eq!(
                info.invoke(&[ScalarValue::NULL, one.clone()], &context),
                Ok(ScalarValue::NULL)
            );
            assert_eq!(
                info.invoke(&[ScalarValue::integer(i32::MAX), one], &context),
                Err(FunctionError::SignedOutOfRange {
                    width: IntegerWidth::I32,
                    value: i128::from(i32::MAX) + 1,
                })
            );
        }
    });
    let mixed = [ScalarValue::smallint(i16::MAX), ScalarValue::integer(1)];
    assert_eq!(
        invoke(procedure::INT24PL, &mixed),
        Ok(ScalarValue::integer(32768))
    );
    assert_eq!(
        invoke(procedure::INT2PL, &mixed),
        Err(FunctionError::SignedOutOfRange {
            width: IntegerWidth::I16,
            value: i128::from(i16::MAX) + 1,
        })
    );
}

#[test]
fn integer_operators_enforce_the_catalog_result_width() {
    let mut checked = 0;
    for operator in sql_types::postgres::builtins::OPERATORS {
        let signature = operator.procedure;
        let integer = |oid: &Oid| matches!(*oid, Oid::INT2 | Oid::INT4 | Oid::INT8);
        if signature.args().len() != 2 || !signature.args().iter().all(integer) {
            continue;
        }
        let expected = match operator.name.symbol() {
            "+" => 23,
            "-" => 11,
            "*" => 102,
            "/" => 2,
            "%" => 5,
            _ => continue,
        };
        let f = prepare(signature.oid);
        let int = ScalarValue::bigint;
        with_context(|context| {
            assert_eq!(f.invoke(&[int(17), int(6)], &context), Ok(int(expected)));
            assert_eq!(f.invoke(&[ScalarValue::NULL, int(0)], &context), Ok(ScalarValue::NULL));
            if matches!(operator.name.symbol(), "/" | "%") {
                assert_eq!(f.invoke(&[int(17), int(0)], &context), Err(FunctionError::DivisionByZero));
            }
            if !matches!(operator.name.symbol(), "+" | "-" | "*") {
                return;
            }
            let width = signature.result.sql_type().integer_width().unwrap();
            let a = signature.args()[0].sql_type().integer_bounds().unwrap().1;
            let b = signature.args()[1].sql_type().integer_bounds().unwrap().1;
            let (b, value) = match operator.name.symbol() {
                "+" => (b, a + b),
                "-" => (-b, a + b),
                _ => (b, a * b),
            };
            let result = f.invoke(&[int(a as i64), int(b as i64)], &context);
            if width == IntegerWidth::I64 {
                assert!(matches!(result, Err(FunctionError::Overflow { .. })));
            } else {
                assert_eq!(result, Err(FunctionError::SignedOutOfRange { width, value }));
            }
        });
        checked += 1;
    }
    assert_eq!(checked, 3 * 3 * 4 + 3);
}

#[test]
fn signed_arithmetic_reports_overflow_and_division_by_zero() {
    let minimum = ScalarValue::bigint(i64::MIN);
    for (function, operation) in [
        (procedure::INT8PL, Arithmetic::Add),
        (procedure::INT8DIV, Arithmetic::Divide),
    ] {
        assert_eq!(
            invoke(function, &[minimum.clone(), ScalarValue::bigint(-1)]),
            Err(FunctionError::Overflow {
                operation,
                left: i64::MIN,
                right: -1
            })
        );
    }
    for function in [procedure::INT8DIV, procedure::INT8MOD] {
        assert_eq!(
            invoke(function, &[minimum.clone(), ScalarValue::bigint(0)]),
            Err(FunctionError::DivisionByZero)
        );
    }
    assert_eq!(
        invoke(procedure::INT8MOD, &[minimum, ScalarValue::bigint(-1)]),
        Ok(ScalarValue::bigint(0))
    );
}

#[test]
fn mixed_integer_arithmetic_keeps_operand_order_and_result_width() {
    use ScalarValue as V;

    let wide = i64::from(i32::MAX) + 1;
    assert_eq!(
        invoke(procedure::INT84PL, &[V::bigint(wide), V::integer(1)]),
        Ok(V::bigint(wide + 1))
    );
    assert_eq!(
        invoke(procedure::INT48MI, &[V::integer(-1), V::bigint(wide)]),
        Ok(V::bigint(-1 - wide))
    );
    assert_eq!(
        invoke(procedure::INT24MUL, &[V::smallint(2), V::integer(i32::MAX)]),
        Err(FunctionError::SignedOutOfRange {
            width: IntegerWidth::I32,
            value: i128::from(i32::MAX) * 2,
        })
    );
    assert_eq!(
        invoke(procedure::INT82DIV, &[V::bigint(-7), V::smallint(2)]),
        Ok(V::bigint(-3))
    );
    assert_eq!(
        invoke(procedure::INT82DIV, &[V::NULL, V::smallint(0)]),
        Ok(V::NULL)
    );
}

#[test]
fn mixed_float_overloads_keep_distinct_argument_types() {
    let info = prepare(procedure::FLOAT48PL);
    assert_eq!(
        info.description().argument_types.as_ref(),
        &[Oid::FLOAT4.sql_type(), Oid::FLOAT8.sql_type()]
    );
    let arguments = [ScalarValue::float(16_777_216.0), ScalarValue::double(1.0)];
    with_context(|context| {
        assert_eq!(
            info.invoke(&arguments, &context),
            Ok(ScalarValue::double(16_777_217.0))
        )
    });
    assert_eq!(
        invoke(procedure::SQRT_FLOAT8, &[ScalarValue::double(4.0)]),
        Ok(ScalarValue::double(2.0))
    );
    assert_eq!(
        invoke(procedure::SQRT_FLOAT8, &[ScalarValue::double(-1.0)]),
        Err(FunctionError::NegativeSquareRoot)
    );
    assert_eq!(
        invoke(procedure::SQRT_NUMERIC, &[decimal("4")]),
        Ok(decimal("2.000000000000000"))
    );
}

#[test]
fn numeric_functions_check_their_declared_domains() {
    for (function, input) in [
        (procedure::ABS_INT2, ScalarValue::smallint(i16::MIN)),
        (procedure::ABS_INT4, ScalarValue::integer(i32::MIN)),
        (procedure::ABS_INT8, ScalarValue::bigint(i64::MIN)),
    ] {
        let value = i128::from(input.as_i64().unwrap().unwrap()).abs();
        let width = prepare(function).description().return_type.integer_width().unwrap();
        assert_eq!(
            invoke(function, &[input]),
            Err(FunctionError::SignedOutOfRange { width, value })
        );
    }
    for target in [Oid::BOOL, Oid::OID, Oid::INT4, Oid::NUMERIC] {
        let mut call = description(procedure::ABS_INT8);
        call.return_type = target.sql_type();
        assert_eq!(
            FunctionManager::prepare(call),
            Err(PrepareError::ReturnType)
        );
    }
    for precision in [9, 18, 38, 65] {
        let mut call = description(procedure::ABS_NUMERIC);
        call.return_type = SqlType::decimal(precision, 2).unwrap();
        let info = FunctionManager::prepare(call).unwrap();
        with_context(|context| {
            assert_eq!(
                info.invoke(&[decimal("-3.25")], &context),
                Ok(decimal("3.25"))
            )
        });
    }
}

#[test]
fn numeric_arithmetic_preserves_precision_scale_and_full_width_integer_operands() {
    for function in [procedure::ABS_NUMERIC, procedure::NUMERIC_UMINUS] {
        assert_eq!(
            invoke(function, &[decimal("-1.2300")]),
            Ok(decimal("1.2300"))
        );
    }
    let tiny = decimal("0.0000000000000001");
    assert_eq!(
        invoke(procedure::NUMERIC_MUL, &[tiny.clone(), tiny]),
        Ok(decimal("0.00000000000000000000000000000001"))
    );
    let tiny = decimal("0.000000000000000000000000000000001");
    assert_eq!(
        invoke(procedure::NUMERIC_MUL, &[tiny.clone(), tiny]),
        Ok(decimal(&format!("0.{}1", "0".repeat(65))))
    );
    let large = decimal(&format!("1{}", "0".repeat(Decimal::MAX_INTEGER_DIGITS / 2)));
    assert!(matches!(
        invoke(procedure::NUMERIC_MUL, &[large.clone(), large]),
        Err(FunctionError::Function(d)) if d.state == sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE
    ));
    let maximum = invoke(
        procedure::NUMERIC_FROM_INT8,
        &[ScalarValue::bigint(i64::MAX)],
    )
    .unwrap();
    assert_eq!(
        invoke(procedure::NUMERIC_ADD, &[decimal("0.2345"), maximum]),
        Ok(decimal("9223372036854775807.2345"))
    );
    let left = decimal("123456789012345678901234567890123456789.25");
    assert_eq!(
        invoke(procedure::NUMERIC_ADD, &[left, decimal("-0.25")]),
        Ok(decimal("123456789012345678901234567890123456789.00"))
    );
}

#[test]
fn division_retains_calculation_scale_before_assignment() {
    let quotient = invoke(procedure::NUMERIC_DIV, &[decimal("-1.00"), decimal("6.00")]).unwrap();
    assert_eq!(quotient, decimal("-0.16666666666666666667"));
    let target = SqlType::decimal(12, 4).unwrap();
    let arguments = [quotient, ScalarValue::integer(target.typmod())];
    assert_eq!(
        invoke(procedure::NUMERIC_TYPMOD, &arguments),
        Ok(decimal("-0.1667"))
    );
    assert_eq!(
        invoke(procedure::NUMERIC_DIV, &[decimal("1.00"), decimal("0.00")]),
        Err(FunctionError::DivisionByZero)
    );
}

#[test]
fn decimal_rounding_and_truncation_have_separate_overloads() {
    for (function, expected) in [
        (procedure::ROUND_NUMERIC, "-2"),
        (procedure::TRUNC_NUMERIC, "-1"),
        (procedure::SIGN_NUMERIC, "-1"),
        (procedure::CEIL_NUMERIC, "-1"),
        (procedure::FLOOR_NUMERIC, "-2"),
    ] {
        assert_eq!(invoke(function, &[decimal("-1.56")]), Ok(decimal(expected)));
    }
    let arguments = [decimal("-1.56"), ScalarValue::integer(1)];
    assert_eq!(
        invoke(procedure::ROUND_NUMERIC_INT4, &arguments),
        Ok(decimal("-1.6"))
    );
    assert_eq!(
        invoke(procedure::TRUNC_NUMERIC_INT4, &arguments),
        Ok(decimal("-1.5"))
    );
}

#[test]
fn integer_conversions_honor_the_declared_width_and_propagate_nulls() {
    use procedure::*;
    for (oid, source, target) in [
        (INT2_FROM_INT4, IntegerWidth::I32, IntegerWidth::I16),
        (INT2_FROM_INT8, IntegerWidth::I64, IntegerWidth::I16),
        (INT4_FROM_INT2, IntegerWidth::I16, IntegerWidth::I32),
        (INT4_FROM_INT8, IntegerWidth::I64, IntegerWidth::I32),
        (INT8_FROM_INT2, IntegerWidth::I16, IntegerWidth::I64),
        (INT8_FROM_INT4, IntegerWidth::I32, IntegerWidth::I64),
    ] {
        let (low, high) = target.bounds();
        let (from_min, from_max) = source.bounds();
        assert_eq!(invoke(oid, &[ScalarValue::NULL]), Ok(ScalarValue::NULL));
        for value in [from_min, low - 1, low, -1, 0, high, high + 1, from_max] {
            if !(from_min..=from_max).contains(&value) {
                continue;
            }
            let n = ScalarValue::bigint(value as i64);
            let result = invoke(oid, std::slice::from_ref(&n));
            if (low..=high).contains(&value) {
                assert_eq!(result, Ok(n));
            } else {
                assert_eq!(result, Err(FunctionError::SignedOutOfRange { width: target, value }));
            }
        }
    }
}
