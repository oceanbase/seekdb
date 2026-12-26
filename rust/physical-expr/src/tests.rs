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
use crate::{evaluate::cast_integer, expression::MAX_DEPTH};
use charset::{CharacterSet, TextCollation};
use sql_function::ExecutionInterruption;
use sql_types::{postgres::{builtins::procedure, routines::Arithmetic, Comparison}, IntegerWidth, Oid, SqlType};
use std::sync::Arc;
use values::{Decimal, DecimalError, OverflowPolicy};

mod operations;

pub(super) fn bound_call<const N: usize>(
    oid: Oid,
    arguments: [Arc<PhysicalExpr>; N],
) -> Arc<PhysicalExpr> {
    let node = test_call(oid, arguments);
    let PhysicalExprKind::Call {
        function,
        ..
    } = &node
    else {
        unreachable!()
    };
    let result = function.description().return_type.clone();
    PhysicalExpr::try_new(node, result).unwrap()
}

type Node = PhysicalExprKind<usize>;

const INTEGER: SqlType = Oid::INT4.sql_type();
const BIGINT: SqlType = Oid::INT8.sql_type();
const BOOLEAN: SqlType = Oid::BOOL.sql_type();
const DOUBLE: SqlType = Oid::FLOAT8.sql_type();
const NUMERIC: SqlType = Oid::NUMERIC.sql_type();
const TEXT: SqlType = Oid::TEXT.sql_type();
const BYTEA: SqlType = Oid::BYTEA.sql_type();

#[test]
fn array_membership_observes_rebound_values_in_nested_evaluations() {
    with_test_context(|context| {
        let array = PhysicalExpr::try_new(
            PhysicalExprKind::Parameter { slot: 0 }, Oid::TEXT_ARRAY.sql_type(),
        ).unwrap();
        let expression = PhysicalExpr::try_new(PhysicalExprKind::ArrayAccess {
            array, key: PhysicalExpr::input(InputSlot(0), TEXT), ty: Oid::TEXT_ARRAY, membership: true,
        }, BOOLEAN).unwrap();
        let text = |s: &str| postgres::text(s.to_owned());
        let eval = |v: ScalarValue, a: ScalarValue| expression.evaluate_with_values(&[v], &[a], context);
        let first = text("{blue,blue,NULL}");
        assert_eq!(eval(text("blue"), first.clone()), Ok(ScalarValue::boolean(true)));
        assert_eq!(eval(text("red"), first.clone()), Ok(ScalarValue::NULL));
        assert_eq!(eval(text("blue"), text("{red}")), Ok(ScalarValue::boolean(false)));
        assert_eq!(eval(text("blue"), first), Ok(ScalarValue::boolean(true)));
        assert_eq!(eval(ScalarValue::NULL, text("{}")), Ok(ScalarValue::boolean(false)));
        assert_eq!(eval(ScalarValue::NULL, text("{red}")), Ok(ScalarValue::NULL));
        assert_eq!(eval(text("blue"), ScalarValue::NULL), Ok(ScalarValue::NULL));
    });
}

#[test]
fn membership_stops_on_cancellation_and_disconnect() {
    with_test_context(|context| {
        use std::cell::Cell;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let member = PhysicalExpr::input(InputSlot(1), BIGINT);
        let expression = PhysicalExpr::try_new(PhysicalExprKind::In {
            input: PhysicalExpr::input(InputSlot(0), BIGINT), members: vec![member; 200],
            index: None, operator: PreparedComparison::Native(Comparison::Eq, None), all: false,
        }, BOOLEAN).unwrap();
        let cancelled = AtomicBool::new(false);
        let disconnected = AtomicBool::new(false);
        let control = ExecControl::new(Instant::now() + Duration::from_secs(1), false, Some(&cancelled))
            .with_disconnect(Some(&disconnected));
        for (signal, reason) in [(&cancelled, ExecutionInterruption::Cancelled), (&disconnected, ExecutionInterruption::Disconnected)] {
            let reads = Cell::new(0);
            let eval = context.with_control(&control);
            let result = expression.evaluate_with_input(|slot| {
                if slot.0 == 0 {
                    return Ok(ScalarValue::bigint(1));
                }
                reads.set(reads.get() + 1);
                if reads.get() == 12 {
                    signal.store(true, Ordering::Release);
                }
                Ok(ScalarValue::bigint(2))
            }, &[], eval);
            assert_eq!(result, Err(Error::Interrupted(reason)));
            assert!((12..200).contains(&reads.get()));
            signal.store(false, Ordering::Release);
        }
    })
}

fn prepare_expressions<const N: usize>(
    nodes: [Node; N],
    declarations: [SqlType; N],
) -> Result<Vec<Arc<PhysicalExpr>>, Error> {
    let mut expressions = Vec::<Arc<PhysicalExpr>>::with_capacity(nodes.len());
    for (node, declaration) in nodes.into_iter().zip(declarations) {
        let kind = node.try_map_children(|index| {
            expressions.get(index).cloned().ok_or(Error::InvalidProgram)
        })?;
        expressions.push(PhysicalExpr::try_new(kind, declaration)?);
    }
    Ok(expressions)
}

fn signed(value: i64) -> Node {
    Node::Constant(ScalarValue::bigint(value))
}

#[test]
fn regtype_output_uses_registered_names_and_preserves_unknown_object_numbers() {
    let cast = PhysicalExpr::try_new(PhysicalExprKind::Convert {
        input: PhysicalExpr::input(InputSlot(0), Oid::REGTYPE.sql_type()),
    }, TEXT)
    .unwrap();
    for (oid, expected) in [
        (Oid::INVALID, "-"),
        (Oid::INT4, "integer"),
        (Oid(987654321), "987654321"),
    ] {
        let value = ScalarValue::bigint(oid.into());
        let text = cast.evaluate(&[value]).unwrap();
        assert_eq!(cast.result_type(), &TEXT);
        assert_eq!(text.as_bytes().unwrap(), Some(expected.as_bytes()));
    }
}

#[test]
fn postgres_numeric_uses_value_scale_and_rejects_unrepresentable_products() {
    let number = |text: &str| {
        ScalarValue::decimal(Decimal::from_sql_text(text.as_bytes()).unwrap()).unwrap()
    };
    for function in [procedure::ABS_NUMERIC, procedure::NUMERIC_UMINUS] {
        let expression = PhysicalExpr::try_new(test_call(function, [PhysicalExpr::input(InputSlot(0), NUMERIC)]), NUMERIC).unwrap();
        assert_eq!(expression.evaluate(&[number("-1.2300")]), Ok(number("1.2300")));
    }
    let factor = PhysicalExpr::constant(number("0.0000000000000001"), NUMERIC);
    let product = PhysicalExpr::try_new(test_call(procedure::NUMERIC_MUL, [factor.clone(), factor]), NUMERIC).unwrap();
    assert_eq!(product.evaluate(&[]), Ok(number("0.00000000000000000000000000000001")));
    let factor = PhysicalExpr::constant(number("0.000000000000000000000000000000001"), NUMERIC);
    let product = PhysicalExpr::try_new(test_call(procedure::NUMERIC_MUL, [factor.clone(), factor]), NUMERIC).unwrap();
    assert_eq!(product.evaluate(&[]), Ok(number(&format!("0.{}1", "0".repeat(65)))));
    let large = number(&format!("1{}", "0".repeat(Decimal::MAX_INTEGER_DIGITS / 2)));
    let factor = PhysicalExpr::constant(large, NUMERIC);
    let product = PhysicalExpr::try_new(test_call(procedure::NUMERIC_MUL, [factor.clone(), factor]), NUMERIC).unwrap();
    assert!(matches!(product.evaluate(&[]), Err(Error::Function(d))
        if d.state == sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE));
}

#[test]
fn postgres_character_casts_apply_width_in_characters_and_preserve_collation() {
    let source = ScalarValue::from_bytes(&Oid::TEXT.sql_type(), "海星a".as_bytes()).unwrap();
    for (ty, width, expected) in [
        (Oid::VARCHAR, 2, "海星"),
        (Oid::BPCHAR, 4, "海星a "),
    ] {
        let result = ty.declared(width).unwrap();
        let cast = PhysicalExpr::try_new(PhysicalExprKind::Convert {
            input: PhysicalExpr::input(InputSlot(0), TEXT),
        }, result.clone())
        .unwrap();
        let value = cast.evaluate(std::slice::from_ref(&source)).unwrap();
        assert_eq!(value.as_bytes().unwrap(), Some(expected.as_bytes()));
        assert_eq!(cast.result_type(), &result);
    }
}

#[test]
fn numeric_functions_reject_non_numeric_results_with_the_same_payload_width() {
    let absolute = |value, source: SqlType, result: SqlType| {
        let oid = match source.oid() {
            Oid::INT2 => procedure::ABS_INT2,
            Oid::INT4 => procedure::ABS_INT4,
            Oid::INT8 => procedure::ABS_INT8,
            Oid::NUMERIC => procedure::ABS_NUMERIC,
            _ => unreachable!(),
        };
        let mut node = test_call(oid, [PhysicalExpr::constant(value, source)]);
        let PhysicalExprKind::Call { function, .. } = &mut node else { unreachable!() };
        let mut description = function.description().clone();
        description.return_type = result.clone();
        *function = Arc::new(sql_function::FunctionManager::prepare(description).map_err(|_| Error::TypeMismatch)?);
        let expr = PhysicalExpr::try_new(node, result)?;
        expr.evaluate(&[])
    };
    assert_eq!(
        absolute(ScalarValue::bigint(-3), BIGINT, Oid::INT4.sql_type()),
        Err(Error::TypeMismatch)
    );
    for (input, ty) in [
        (ScalarValue::smallint(i16::MIN), Oid::INT2.sql_type()),
        (ScalarValue::integer(i32::MIN), Oid::INT4.sql_type()),
        (ScalarValue::bigint(i64::MIN), BIGINT),
    ] {
        let width = ty.integer_width().unwrap();
        let value = i128::from(input.as_i64().unwrap().unwrap()).abs();
        assert_eq!(absolute(input, ty.clone(), ty), Err(Error::SignedOutOfRange { width, value }));
    }
    for target in [Oid::BOOL.sql_type(), Oid::OID.sql_type()] {
        assert_eq!(
            absolute(ScalarValue::bigint(-3), BIGINT, target),
            Err(Error::TypeMismatch)
        );
    }
    for precision in [9, 18, 38, 65] {
        let decimal = SqlType::decimal(precision, 2).unwrap();
        let target = decimal.clone();
        let kind = Node::assignment(0, &target, OverflowPolicy::Error).unwrap();
        assert!(matches!(kind, Node::AssignDecimal { target, .. } if target == decimal));
        assert_eq!(
            absolute(ScalarValue::bigint(-3), BIGINT, target.clone()),
            Err(Error::TypeMismatch)
        );
        let input = ScalarValue::decimal(Decimal::from_sql_text(b"-3.25").unwrap()).unwrap();
        let expected =
            ScalarValue::decimal_with_type(&target, Decimal::from_sql_text(b"3.25").unwrap())
                .unwrap();
        assert_eq!(absolute(input, NUMERIC, target), Ok(expected));
    }
}

#[test]
fn c_comparison_strips_only_spaces_and_only_between_fixed_char_values() {
    let rule = TextCollation::C;
    let short = SqlType::char(1, rule);
    let long = SqlType::char(8, rule);
    let varchar = SqlType::varchar(8, rule);
    let value = ScalarValueView::try_bytes(&short, b"a").unwrap();
    for (declaration, other, expected) in [
        (&long, "a  ", Ordering::Equal),
        (&long, "a\t ", Ordering::Less),
        (&long, "a\u{a0}", Ordering::Less),
        (&long, "A", Ordering::Greater),
        (&varchar, "a ", Ordering::Less),
    ] {
        let right = ScalarValueView::try_bytes(declaration, other.as_bytes()).unwrap();
        assert_eq!(value.compare(right).unwrap(), expected);
        assert_eq!(crate::evaluate::compare_with_collation(value, right, Some(rule)).unwrap(), expected);
    }
}

#[test]
fn logical_nodes_preserve_nulls_and_short_circuit() {
    let program = prepare_expressions([
        Node::Constant(ScalarValue::NULL),
        signed(0),
        signed(1),
        test_call(procedure::INT8DIV, [2, 1]),
        Node::And(vec![0, 1, 3]),
        Node::Or(vec![0, 2, 3]),
        Node::And(vec![0, 2]),
        Node::Or(vec![0, 1]),
        Node::Or(vec![0, 3]),
        Node::NativeCompare(Comparison::Eq, None, 0, 3),
        Node::NativeCompare(Comparison::NullSafeEq, None, 0, 0),
        Node::Case {
            selector: None,
            arms: vec![(0, 3), (2, 1)],
            otherwise: Some(3),
            text_type: None,
        },
        Node::Case {
            selector: Some(CaseSelector { input: 0, comparisons: vec![PreparedComparison::Native(Comparison::Eq, None).into(); 1].into() }),
            arms: vec![(1, 3)],
            otherwise: Some(2),
            text_type: None,
        },
    ], [SqlType::NULL, BIGINT, BIGINT, BIGINT, BOOLEAN, BOOLEAN, BOOLEAN, BOOLEAN, BOOLEAN, BOOLEAN, BOOLEAN, BIGINT, BIGINT])
    .unwrap();

    for (root, expected) in [
        (4, Ok(ScalarValue::boolean(false))),
        (5, Ok(ScalarValue::boolean(true))),
        (6, Ok(ScalarValue::NULL)),
        (7, Ok(ScalarValue::NULL)),
        (8, Err(Error::DivisionByZero)),
        (9, Ok(ScalarValue::NULL)),
        (10, Ok(ScalarValue::boolean(true))),
        (11, Ok(ScalarValue::bigint(0))),
        (12, Ok(ScalarValue::bigint(1))),
    ] {
        assert_eq!(program[root].evaluate(&[]), expected, "root {root}");
    }
}

#[test]
fn text_nodes_keep_bytes_and_apply_their_null_evaluation_rules() {
    let text_type = TextCollation::C;
    let program = prepare_expressions([
        Node::Constant(ScalarValue::NULL),
        Node::Constant(ScalarValue::text(Arc::from("首".as_bytes()), text_type).unwrap()),
        signed(-42),
        Node::Convert { input: 2 },
        test_call(procedure::TEXTCAT, [1, 3]),
        test_call(procedure::OCTET_LENGTH_TEXT, [4]),
        signed(0),
        test_call(procedure::INT8DIV, [2, 6]),
        Node::FirstNonNull { inputs: vec![0, 1, 7], text_type: Some(text_type) },
        test_call(procedure::TEXTCAT, [0, 1]),
        test_call(procedure::LENGTH_TEXT, [4]),
    ], [SqlType::NULL, TEXT, BIGINT, TEXT, TEXT, INTEGER, BIGINT, BIGINT, TEXT, TEXT, INTEGER])
    .unwrap();
    assert_eq!(program[4].evaluate(&[]).unwrap().as_bytes().unwrap(), Some("首-42".as_bytes()));
    assert_eq!(program[5].evaluate(&[]), Ok(ScalarValue::integer(6)));
    assert_eq!(
        program[8].evaluate(&[]),
        Ok(ScalarValue::text(Arc::from("首".as_bytes()), text_type).unwrap()),
    );
    assert_eq!(program[9].evaluate(&[]), Ok(ScalarValue::NULL));
    assert_eq!(program[10].evaluate(&[]), Ok(ScalarValue::integer(4)));
}

#[test]
fn signed_arithmetic_reports_overflow_and_division_by_zero() {
    let program = prepare_expressions([
        Node::Input(crate::InputSlot(0)),
        signed(i64::MIN),
        signed(-1),
        signed(0),
        test_call(procedure::INT8PL, [0, 2]),
        test_call(procedure::INT8DIV, [1, 3]),
        test_call(procedure::INT8DIV, [1, 2]),
        test_call(procedure::INT8MOD, [1, 2]),
        test_call(procedure::INT8MOD, [1, 3]),
    ], [BIGINT; 9])
    .unwrap();

    assert_eq!(
        program[4].evaluate(&[ScalarValue::bigint(7)]),
        Ok(ScalarValue::bigint(6))
    );
    assert_eq!(program[4].evaluate(&[ScalarValue::NULL]), Ok(ScalarValue::NULL));
    assert_eq!(
        program[4].evaluate(&[ScalarValue::bigint(i64::MIN)]),
        Err(Error::Overflow {
            operation: Arithmetic::Add,
            left: i64::MIN,
            right: -1
        })
    );
    assert_eq!(program[5].evaluate(&[]), Err(Error::DivisionByZero));
    let division = program[6].evaluate(&[]).unwrap_err();
    assert_eq!(
        division,
        Error::Overflow {
            operation: Arithmetic::Divide,
            left: i64::MIN,
            right: -1
        }
    );
    assert_eq!(
        overflow_details(division),
        Some(("BIGINT", "'(-9223372036854775808 div -1)'".into()))
    );
    assert_eq!(program[7].evaluate(&[]), Ok(ScalarValue::bigint(0)));
    assert_eq!(program[8].evaluate(&[]), Err(Error::DivisionByZero));
}

#[test]
fn floating_overflow_reports_operator_precision_and_operands() {
    for (function, left, right, type_name, detail) in [
        (
            procedure::FLOAT4DIV,
            ScalarValue::float(f32::MAX),
            ScalarValue::float(0.5),
            "BINARY_FLOAT",
            "'(3.402823e+38 / 5.000000e-01)'",
        ),
        (
            procedure::FLOAT4MUL,
            ScalarValue::float(f32::MAX),
            ScalarValue::float(2.0),
            "FLOAT",
            "'(3.402823e+38 * 2.000000e+00)'",
        ),
        (
            procedure::FLOAT8DIV,
            ScalarValue::double(f64::MAX),
            ScalarValue::double(0.5),
            "DOUBLE",
            "'(1.797693e+308 / 5.000000e-01)'",
        ),
    ] {
        let signature = procedure::signature(function).unwrap();
        let result = signature.result.sql_type();
        let arguments = [left, right].map(|value| PhysicalExpr::constant(value, result.clone()));
        let expression = PhysicalExpr::try_new(test_call(function, arguments), result).unwrap();
        assert_eq!(
            overflow_details(expression.evaluate(&[]).unwrap_err()),
            Some((type_name, detail.into()))
        );
    }
}

#[test]
fn resolved_comparisons_keep_integer_precision_and_binary_bytes() {
    let program = prepare_expressions([
        signed(i64::MAX - 1),
        signed(i64::MAX),
        signed(i64::MAX),
        signed(i64::MAX),
        Node::Input(crate::InputSlot(0)),
        Node::Input(crate::InputSlot(1)),
        Node::NativeCompare(Comparison::Lt, None, 0, 2),
        Node::NativeCompare(Comparison::Eq, None, 1, 3),
        Node::NativeCompare(Comparison::Lt, None, 4, 5),
    ], [BIGINT, BIGINT, BIGINT, BIGINT, BYTEA, BYTEA, BOOLEAN, BOOLEAN, BOOLEAN])
    .unwrap();
    let bytes = [
        ScalarValue::binary(Arc::from([0, 255])),
        ScalarValue::binary(Arc::from([1, 0])),
    ];

    assert_eq!(program[6].evaluate(&[]), Ok(ScalarValue::boolean(true)));
    assert_eq!(program[7].evaluate(&[]), Ok(ScalarValue::boolean(true)));
    assert_eq!(program[8].evaluate(&bytes), Ok(ScalarValue::boolean(true)));
}

#[test]
fn physical_expressions_limit_depth_and_evaluation_work() {
    let mut root = PhysicalExpr::constant(ScalarValue::bigint(0), BIGINT);
    for _ in 1..MAX_DEPTH {
        root = PhysicalExpr::try_new(PhysicalExprKind::Not(root), BOOLEAN).unwrap();
    }
    assert!(matches!(
        PhysicalExpr::try_new(PhysicalExprKind::Not(root), BOOLEAN),
        Err(Error::ProgramLimit)
    ));

    let mut shared = PhysicalExpr::constant(ScalarValue::bigint(1), BIGINT);
    for _ in 0..15 {
        shared = PhysicalExpr::try_new(test_call(procedure::INT8PL, [shared.clone(), shared]), BIGINT).unwrap();
    }
    assert!(matches!(
        PhysicalExpr::try_new(test_call(procedure::INT8PL, [shared.clone(), shared]), BIGINT),
        Err(Error::ProgramLimit)
    ));
}

#[test]
fn decimal_arithmetic_preserves_the_carry_and_full_width_integer_operand() {
    let left = Decimal::from_sql_text(b"0.2345").unwrap();
    assert_eq!((left.required_precision(), left.scale()), (4, 4));
    let result_type = SqlType::decimal(25, 4).unwrap();
    let program = prepare_expressions([
        Node::Input(crate::InputSlot(0)),
        Node::Input(crate::InputSlot(1)),
        Node::Convert { input: 1 },
        test_call(procedure::NUMERIC_ADD, [0, 2]),
        Node::assignment(3, &result_type, OverflowPolicy::Error).unwrap(),
    ], [NUMERIC, BIGINT, NUMERIC, NUMERIC, result_type.clone()])
    .unwrap();
    assert_eq!(
        program[4].evaluate(&[
            ScalarValue::decimal(left).unwrap(),
            ScalarValue::bigint(i64::MAX)
        ]),
        Ok(ScalarValue::decimal_with_type(
            &result_type,
            Decimal::from_sql_text(b"9223372036854775807.2345").unwrap()
        )
        .unwrap()),
    );
}

#[test]
fn numeric_division_preserves_calculation_scale_before_assignment() {
    let destination = SqlType::decimal(12, 4).unwrap();
    let program = prepare_expressions([
        Node::Input(crate::InputSlot(0)),
        Node::Input(crate::InputSlot(1)),
        test_call(procedure::NUMERIC_DIV, [0, 1]),
        Node::assignment(2, &destination, OverflowPolicy::Error).unwrap(),
    ], [NUMERIC, NUMERIC, NUMERIC, destination])
    .unwrap();
    let value = |text: &[u8]| ScalarValue::decimal(Decimal::from_sql_text(text).unwrap()).unwrap();
    let input = [value(b"-1.00"), value(b"6.00")];
    assert_eq!(
        program[2].evaluate(&input),
        Ok(value(b"-0.16666666666666666667"))
    );
    assert_eq!(
        program[3].evaluate(&input),
        Ok(value(b"-0.1667"))
    );
    assert_eq!(
        program[2].evaluate(&[value(b"1.00"), value(b"0.00")]),
        Err(Error::DivisionByZero)
    );
}

#[test]
fn decimal_arithmetic_keeps_precision_and_uses_the_resolved_scale() {
    let wide = SqlType::decimal(65, 2).unwrap();
    let unit = SqlType::decimal(65, 0).unwrap();
    let left =
        Decimal::parse_literal(b"123456789012345678901234567890123456789.25", &wide).unwrap();
    let addend = Decimal::parse_literal(b"-0.25", &wide).unwrap();
    let sum = Decimal::parse_literal(b"123456789012345678901234567890123456789", &wide).unwrap();

    let program = prepare_expressions([
        Node::Input(crate::InputSlot(0)),
        Node::Input(crate::InputSlot(1)),
        Node::Constant(ScalarValue::decimal(sum.clone()).unwrap()),
        test_call(procedure::NUMERIC_ADD, [0, 1]),
        Node::NativeCompare(Comparison::Eq, None, 3, 2),
        test_call(procedure::NUMERIC_DIV, [0, 1]),
        Node::assignment(5, &unit, OverflowPolicy::Error).unwrap(),
    ], [NUMERIC, NUMERIC, NUMERIC, NUMERIC, BOOLEAN, NUMERIC, unit.clone()])
    .unwrap();
    let inputs = [
        ScalarValue::decimal(left).unwrap(),
        ScalarValue::decimal(addend).unwrap(),
    ];

    assert_eq!(
        program[3].evaluate(&inputs),
        Ok(ScalarValue::decimal_with_type(&wide, sum).unwrap())
    );
    assert_eq!(program[4].evaluate(&inputs), Ok(ScalarValue::boolean(true)));

    let one = Decimal::parse_literal(b"1.00", &wide).unwrap();
    let negative_two =
        Decimal::parse_literal(b"-2.0", &SqlType::decimal(65, 1).unwrap()).unwrap();
    assert_eq!(
        program[6].evaluate(&[
            ScalarValue::decimal(one).unwrap(),
            ScalarValue::decimal(negative_two).unwrap()
        ]),
        Ok(
            ScalarValue::decimal_with_type(&unit, Decimal::parse_literal(b"-1", &unit).unwrap())
                .unwrap()
        )
    );
}

#[test]
fn decimal_cast_checks_rounding_overflow_and_preserves_sign_at_the_boundary() {
    let wide = SqlType::decimal(65, 2).unwrap();
    let narrow = SqlType::decimal(3, 1).unwrap();
    let value = Decimal::parse_literal(b"-99.95", &wide).unwrap();
    assert_eq!(value.cast(&narrow), Err(DecimalError::OutOfRange));
    assert_eq!(
        Decimal::from_signed_bytes(&value.signed_bytes(), value.scale()),
        Ok(value)
    );
    assert!(Decimal::parse_literal(b"-000.000", &wide)
        .unwrap()
        .is_zero());
    assert_eq!(
        SqlType::decimal(65, 31),
        Err(sql_types::DecimalDeclarationError::ScaleTooLarge)
    );
}

#[test]
fn signed_casts_use_the_resolved_width_and_overflow_policy() {
    let target = IntegerWidth::I16;
    let program = prepare_expressions([
        Node::Input(crate::InputSlot(0)),
        Node::CastInteger {
            input: 0,
            target,
            overflow: OverflowPolicy::Error,
        },
        Node::CastInteger {
            input: 0,
            target,
            overflow: OverflowPolicy::Clamp,
        },
    ], [BIGINT, Oid::INT2.sql_type(), Oid::INT2.sql_type()])
    .unwrap();
    assert_eq!(
        program[1].evaluate(&[ScalarValue::bigint(32767)]),
        Ok(ScalarValue::smallint(i16::MAX))
    );
    assert_eq!(
        program[1].evaluate(&[ScalarValue::bigint(32768)]),
        Err(Error::SignedOutOfRange {
            width: target,
            value: 32768
        })
    );
    assert_eq!(
        program[2].evaluate(&[ScalarValue::bigint(32768)]),
        Ok(ScalarValue::smallint(i16::MAX))
    );
    assert_eq!(
        program[2].evaluate(&[ScalarValue::bigint(-32769)]),
        Ok(ScalarValue::smallint(i16::MIN))
    );
    assert_eq!(
        program[2].evaluate(&[ScalarValue::NULL]),
        Ok(ScalarValue::NULL)
    );
}

#[test]
fn unregistered_integer_widths_cannot_reuse_a_registered_type() {
    for width in [IntegerWidth::I8, IntegerWidth::I24, IntegerWidth::U64] {
        for value in [ScalarValue::bigint(1), ScalarValue::NULL] {
            assert_eq!(
                cast_integer(width, value.view(&BIGINT).unwrap(), OverflowPolicy::Clamp),
                Err(Error::TypeMismatch)
            );
        }
    }
    // BOOL can use the same physical storage as integral values, but accepts
    // only a boolean payload.
    let program = prepare_expressions([
        Node::Input(InputSlot(0)),
        Node::assignment(0, &Oid::BOOL.sql_type(), OverflowPolicy::Error).unwrap(),
    ], [BIGINT, BOOLEAN])
    .unwrap();
    let assign = |value| program[1].evaluate(&[value]);
    assert_eq!(
        assign(ScalarValue::boolean(true)),
        Ok(ScalarValue::boolean(true))
    );
    assert_eq!(assign(ScalarValue::bigint(2)), Err(Error::TypeMismatch));
}

#[test]
fn exact_numeric_casts_round_before_checking_width() {
    let cast = |text: &str, overflow| {
        let value = ScalarValue::decimal(Decimal::from_sql_text(text.as_bytes()).unwrap()).unwrap();
        cast_integer(IntegerWidth::I16, value.view(&NUMERIC).unwrap(), overflow)
    };
    assert_eq!(
        cast("-2.5", OverflowPolicy::Error),
        Ok(ScalarValue::smallint(-3))
    );
    assert_eq!(
        cast("32767.49", OverflowPolicy::Error),
        Ok(ScalarValue::smallint(i16::MAX))
    );
    assert_eq!(
        cast("32767.5", OverflowPolicy::Error),
        Err(Error::SignedOutOfRange {
            width: IntegerWidth::I16,
            value: 32768
        })
    );
    assert_eq!(
        cast(
            "9999999999999999999999999999999999999999",
            OverflowPolicy::Clamp
        ),
        Ok(ScalarValue::smallint(i16::MAX))
    );
}

#[test]
fn c_collation_distinguishes_normalization_and_trailing_bytes() {
    for (left, right) in [
        ("abc", "abc "), ("abc", "abc\0"), ("abc", "abc \0"),
        ("A", "a"), ("A\u{301}", "Á"), ("e\u{301}", "é"), ("海", "海x"),
        ("Straße", "strasse"), ("😀", "🚀"), ("", "\0"),
    ] {
        assert_eq!(TextCollation::C.compare(left.as_bytes(), right.as_bytes()), Ordering::Less);
    }
}

#[test]
fn decimal_structure_preserves_scale_and_sql_compares_magnitudes() {
    let value = Decimal::from_sql_text(b"3.50").unwrap();
    let shorter = Decimal::from_sql_text(b"3.5").unwrap();
    assert_ne!(value, shorter);
    assert_eq!(value.to_sql_text(), "3.50");
    assert_eq!(value.compare(&shorter), Ordering::Equal);
    assert_eq!(Decimal::from_sql_text(b"0.00").unwrap().to_sql_text(), "0.00");
}

#[test]
fn real_assignment_uses_the_binary_width_without_decimal_rounding() {
    let program = prepare_expressions([
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &Oid::FLOAT4.sql_type(), OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &Oid::FLOAT4.sql_type(), OverflowPolicy::Clamp).unwrap(),
    ], [DOUBLE, Oid::FLOAT4.sql_type(), Oid::FLOAT4.sql_type()])
    .unwrap();
    assert_eq!(
        program[1].evaluate(&[ScalarValue::double(1.125)]),
        Ok(ScalarValue::float(1.125))
    );
    assert_eq!(
        program[1].evaluate(&[ScalarValue::double(f64::MAX)]),
        Err(Error::FloatOutOfRange)
    );
    assert_eq!(
        program[2].evaluate(&[ScalarValue::double(-f64::MAX)]),
        Ok(ScalarValue::float(-f32::MAX))
    );
}

#[test]
fn real_integer_assignment_rounds_before_checking_the_destination() {
    let signed = Oid::INT8.sql_type();
    let small = Oid::INT2.sql_type();
    let program = prepare_expressions([
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &signed, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &small, OverflowPolicy::Clamp).unwrap(),
    ], [DOUBLE, signed.clone(), small.clone()])
    .unwrap();
    let float_input = PhysicalExpr::input(InputSlot(0), Oid::FLOAT4.sql_type());
    let float_assignment = PhysicalExpr::try_new(
        PhysicalExprKind::assignment(float_input, &signed, OverflowPolicy::Error).unwrap(),
        signed,
    ).unwrap();
    assert_eq!(
        program[1].evaluate(&[ScalarValue::double(-1.5)]),
        Ok(ScalarValue::bigint(-2))
    );
    assert_eq!(
        float_assignment.evaluate(&[ScalarValue::float(2.5)]),
        Ok(ScalarValue::bigint(2))
    );
    assert_eq!(
        program[1].evaluate(&[ScalarValue::double(-0.5)]),
        Ok(ScalarValue::bigint(0))
    );
    assert_eq!(
        program[1].evaluate(&[ScalarValue::double(9_223_372_036_854_775_808.0)]),
        Ok(ScalarValue::bigint(i64::MAX))
    );
    assert_eq!(
        program[1].evaluate(&[ScalarValue::double(18_446_744_073_709_551_616.0)]),
        Err(Error::FloatOutOfRange)
    );
    assert_eq!(
        program[2].evaluate(&[ScalarValue::double(32767.5)]),
        Ok(ScalarValue::smallint(i16::MAX))
    );
}

#[test]
fn membership_and_case_convert_only_the_floating_comparison_pairs() {
    let program = prepare_expressions([
        Node::Input(crate::InputSlot(0)),
        Node::Input(crate::InputSlot(1)),
        Node::Input(crate::InputSlot(2)),
        signed(1),
        signed(2),
        signed(0),
        Node::In {
            index: None,
            input: 0,
            members: vec![1, 2],
            operator: PreparedComparison::Native(Comparison::Eq, None),
            all: false,
        },
        Node::Case {
            selector: Some(CaseSelector { input: 0, comparisons: vec![PreparedComparison::Native(Comparison::Eq, None).into(); 2].into() }),
            arms: vec![(1, 3), (2, 4)],
            otherwise: Some(5),
            text_type: None,
        },
    ], [BIGINT, DOUBLE, BIGINT, BIGINT, BIGINT, BIGINT, BOOLEAN, BIGINT]).unwrap();
    let mut values = [
        ScalarValue::bigint(9_007_199_254_740_993),
        ScalarValue::double(0.0),
        ScalarValue::bigint(9_007_199_254_740_992),
    ];
    assert_eq!(
        program[6].evaluate(&values),
        Ok(ScalarValue::boolean(false))
    );
    assert_eq!(program[7].evaluate(&values), Ok(ScalarValue::bigint(0)));

    values[1] = ScalarValue::double(9_007_199_254_740_992.0);
    assert_eq!(program[6].evaluate(&values), Ok(ScalarValue::boolean(true)));
    assert_eq!(program[7].evaluate(&values), Ok(ScalarValue::bigint(1)));
}

#[test]
fn varchar_assignment_measures_characters_and_retains_target_collation() {
    let target = SqlType::varchar(2, TextCollation::C);
    let program = prepare_expressions([
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &target, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &target, OverflowPolicy::Clamp).unwrap(),
    ], [TEXT, target.clone(), target.clone()])
    .unwrap();
    let input =
        |text: &str| ScalarValue::text(Arc::from(text.as_bytes()), TextCollation::C).unwrap();
    let narrowed = ScalarValue::from_bytes(&target, "中😀".as_bytes()).unwrap();
    assert_eq!(program[1].evaluate(&[input("中😀")]), Ok(narrowed.clone()));
    assert_eq!(
        program[1].evaluate(&[input("中😀  ")]),
        Ok(narrowed.clone())
    );
    assert_eq!(
        program[1].evaluate(&[input("中😀é")]),
        Err(Error::ValueTooLong)
    );
    assert_eq!(program[2].evaluate(&[input("中😀é")]), Ok(narrowed));
    assert_eq!(
        program[1].evaluate(&[ScalarValue::NULL]),
        Ok(ScalarValue::NULL)
    );
}

#[test]
fn text_assignment_measures_bytes_and_truncates_at_a_character_boundary() {
    let text = TextCollation::C;
    let target = SqlType::text(::sql_types::LobSize::Tiny, text);
    let program = prepare_expressions([
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &target, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &target, OverflowPolicy::Clamp).unwrap(),
    ], [TEXT, target.clone(), target.clone()])
    .unwrap();
    let prefix = "x".repeat(254);
    let input = ScalarValue::text(Arc::from(format!("{prefix}é").into_bytes()), text).unwrap();
    assert_eq!(
        program[1].evaluate(std::slice::from_ref(&input)),
        Err(Error::ValueTooLong)
    );
    assert_eq!(
        program[2].evaluate(&[input]),
        Ok(ScalarValue::from_bytes(&target, prefix.as_bytes()).unwrap())
    );
    let at_limit = "x".repeat(255);
    let extra_space = ScalarValue::text(Arc::from(format!("{at_limit} ").into_bytes()), text).unwrap();
    assert_eq!(
        program[1].evaluate(&[extra_space]),
        Ok(ScalarValue::from_bytes(&target, at_limit.as_bytes()).unwrap()),
    );
    assert_eq!(program[1].evaluate(&[ScalarValue::NULL]), Ok(ScalarValue::NULL));
}

#[test]
fn blob_assignment_preserves_raw_bytes_through_the_limit() {
    let target = SqlType::blob(::sql_types::LobSize::Tiny);
    let program = prepare_expressions([
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &target, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &target, OverflowPolicy::Clamp).unwrap(),
    ], [BYTEA, target.clone(), target.clone()]).unwrap();
    let mut bytes = vec![0; 254];
    bytes.extend([0xc3, 0xff]);
    let input = ScalarValue::binary(Arc::from(bytes.as_slice()));
    assert_eq!(program[1].evaluate(std::slice::from_ref(&input)), Err(Error::ValueTooLong));
    assert_eq!(program[2].evaluate(&[input]), Ok(ScalarValue::binary(Arc::from(&bytes[..255]))));
    assert_eq!(program[1].evaluate(&[ScalarValue::NULL]), Ok(ScalarValue::NULL));
}

#[test]
fn varbinary_assignment_counts_raw_bytes_and_keeps_spaces_significant() {
    let target = SqlType::varbinary(2);
    let program = prepare_expressions([
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &target, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &target, OverflowPolicy::Clamp).unwrap(),
    ], [BYTEA, target.clone(), target.clone()])
    .unwrap();
    let source = ScalarValue::binary(Arc::from("😀".as_bytes()));
    assert_eq!(program[1].evaluate(std::slice::from_ref(&source)), Err(Error::ValueTooLong));
    assert_eq!(program[2].evaluate(&[source]), Ok(ScalarValue::binary(Arc::from(&[0xf0, 0x9f][..]))));
    assert_eq!(
        program[1].evaluate(&[ScalarValue::binary(Arc::from(&b"a  "[..]))]),
        Err(Error::ValueTooLong),
    );
    assert_eq!(program[1].evaluate(&[ScalarValue::NULL]), Ok(ScalarValue::NULL));
}

#[test]
fn fixed_character_assignment_pads_to_character_width() {
    let target = SqlType::char(2, TextCollation::C);
    let program = prepare_expressions([
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &target, OverflowPolicy::Error).unwrap(),
    ], [TEXT, target.clone()]).unwrap();
    let value =
        |source: &str| ScalarValue::text(Arc::from(source.as_bytes()), target.collation().unwrap()).unwrap();
    for (input, expected) in [("", "  "), ("中", "中 "), ("a  ", "a "), ("中😀 ", "中😀")] {
        assert_eq!(program[1].evaluate(&[value(input)]), Ok(value(expected)));
    }
    assert_eq!(program[1].evaluate(&[value("中😀a")]), Err(Error::ValueTooLong));
    assert_eq!(program[1].evaluate(&[ScalarValue::NULL]), Ok(ScalarValue::NULL));
}

mod rows {
    use super::{prepare_expressions, BIGINT, Node};
    use sql_types::Oid;
    use std::cell::Cell;

    use crate::test_call;
    use sql_types::postgres::builtins::procedure;

    use sql_types::{ColumnDesc, RowLayout, SqlType};
    use values::{Error, Row, RowAccess, ScalarValue, ScalarValueView};

    struct BorrowedRow<'row> {
        row: &'row Row,
        reads: &'row Cell<[usize; 2]>,
    }

    impl RowAccess for BorrowedRow<'_> {
        fn column_count(&self) -> usize {
            self.row.column_count()
        }

        fn value<'a>(&'a self, slot: usize, declaration: &'a SqlType) -> Result<ScalarValueView<'a>, Error> {
            let mut reads = self.reads.get();
            *reads.get_mut(slot).ok_or(Error::MissingInput)? += 1;
            self.reads.set(reads);
            self.row.value(slot, declaration)
        }
    }

    #[test]
    fn bound_input_reads_only_referenced_slots() {
        let layout = RowLayout::new(vec![
            ColumnDesc {
                sql_type: Oid::INT2.sql_type(),
                nullable: true,
            },
            ColumnDesc {
                sql_type: SqlType::varbinary(32768),
                nullable: true,
            },
        ]);
        let payload = vec![b'x'; 32768];
        let mut row = Row::new(
            &layout,
            vec![ScalarValue::bigint(7), ScalarValue::binary(payload.into())],
        )
        .unwrap();
        let expr = prepare_expressions([
            Node::Input(crate::InputSlot(0)),
            Node::Constant(ScalarValue::bigint(1)),
            test_call(procedure::INT8PL, [0, 1]),
            Node::Input(crate::InputSlot(1)),
        ], [Oid::INT2.sql_type(), BIGINT, BIGINT, SqlType::varbinary(32768)])
        .unwrap();
        let reads = Cell::new([0, 0]);
        let borrowed = BorrowedRow {
            row: &row,
            reads: &reads,
        };
        assert_eq!(expr[2].evaluate_row(&borrowed), Ok(ScalarValue::bigint(8)));
        assert_eq!(reads.get(), [1, 0]);
        assert_eq!(expr[2].evaluate_row(&row), Ok(ScalarValue::bigint(8)));
        assert_eq!(expr[3].evaluate_row(&borrowed), Ok(row.values()[1].clone()));
        assert_eq!(reads.get(), [1, 1]);

        row.set_with_layout(&layout, 0, ScalarValue::NULL).unwrap();
        assert_eq!(expr[2].evaluate_row(&row), Ok(ScalarValue::NULL));
        assert_eq!(row.value(2, &BIGINT), Err(Error::MissingInput));
        assert!(matches!(
            Row::new(&layout, vec![ScalarValue::NULL]),
            Err(Error::InvalidRow)
        ));
    }
}

#[test]
fn convert_charset_warns_on_invalid_binary_input_and_cast_uses_bytea_output() {
    with_test_context(|context| {
        let src = ScalarValue::binary(Arc::from([b'A', 0xf0, 0x90]));
        let program = prepare_expressions([
            Node::Constant(src),
            Node::Convert { input: 0 },
            Node::ConvertCharset { input: 0, target: TextCollation::C },
        ], [BYTEA, TEXT, TEXT]).unwrap();
        let warnings = std::cell::RefCell::new(Vec::new());
        let warning = |warning: Warning<'_>| match warning {
            Warning::InvalidEncoding { charset, suffix } => warnings.borrow_mut().push((charset, suffix.to_vec())),
            Warning::Assignment(_) => panic!("unexpected assignment warning"),
        };
        let context = EvalContext { warning: Some(&warning), ..context };
        let cast = program[1].evaluate_with_context(&[], context).unwrap();
        assert_eq!(cast.as_bytes().unwrap(), Some(br"\x41f090".as_slice()));
        assert!(warnings.borrow().is_empty());
        assert_eq!(program[2].evaluate_with_context(&[], context), Ok(ScalarValue::NULL));
        assert_eq!(*warnings.borrow(), [(CharacterSet::Utf8mb4, vec![0xf0, 0x90])]);
    })
}

#[test]
fn selector_and_range_follow_the_same_char_padding_rule() {
    let rule = TextCollation::C;
    let fixed = SqlType::char(3, rule);
    let text = |s: &str| Node::Constant(ScalarValue::from_bytes(&fixed, s.as_bytes()).unwrap());
    let program = prepare_expressions([
        text("a"), text("a  "), signed(8),
        Node::Case {
            selector: Some(CaseSelector { input: 0, comparisons: vec![PreparedComparison::Native(Comparison::Eq, Some(rule)).into(); 1].into() }),
            arms: vec![(1, 2)], otherwise: None, text_type: None,
        },
        Node::Between {
            operators: [Comparison::Ge, Comparison::Le].map(|operation| PreparedComparison::Native(operation, Some(rule)).into()),
            input: 0,
            lower: 1,
            upper: 1,
            negated: false,
        },
    ], [fixed.clone(), fixed.clone(), BIGINT, BIGINT, BOOLEAN]).unwrap();
    assert_eq!(program[3].evaluate(&[]), Ok(ScalarValue::bigint(8)));
    assert_eq!(program[4].evaluate(&[]), Ok(ScalarValue::boolean(true)));
}

#[test]
fn character_count_checks_cancellation_after_retrieving_the_operand() {
    with_test_context(|context| {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};
        let cancelled = AtomicBool::new(false);
        let control = ExecControl::new(Instant::now() + Duration::from_secs(5), false, Some(&cancelled));
        let expr = PhysicalExpr::try_new(test_call(procedure::LENGTH_TEXT, [PhysicalExpr::input(InputSlot(0), TEXT)]), INTEGER).unwrap();
        let bytes = format!("a{}", "😀".repeat(4096)).into_bytes();
        let text = ScalarValue::text(bytes.into(), TextCollation::C).unwrap();
        assert_eq!(expr.evaluate(std::slice::from_ref(&text)), Ok(ScalarValue::integer(4097)));
        let result = expr.evaluate_with_input(|_| {
            cancelled.store(true, Ordering::Release);
            Ok(text.clone())
        }, &[], context.with_control(&control));
        assert_eq!(result, Err(Error::Interrupted(ExecutionInterruption::Cancelled)));
    })
}

#[test]
fn values_reuse_nested_argument_slots_without_reusing_values() {
    // A row of nested binary calls shares a workspace with a row containing only a unary call.
    let expressions = prepare_expressions([
        Node::Parameter { slot: 0 },
        Node::Parameter { slot: 1 },
        signed(10),
        test_call(procedure::INT8DIV, [2, 1]),
        test_call(procedure::INT8PL, [0, 3]),
        test_call(procedure::ABS_INT8, [0]),
    ], [BIGINT; 6]).unwrap();
    let expressions = [
        ExpressionGroup::values(vec![expressions[4].clone()]),
        ExpressionGroup::values(vec![expressions[5].clone()]),
    ];
    let workspace = ExpressionWorkspace::for_groups(expressions.iter());
    with_test_context(|context| {
        let evaluate = |group: usize, first, divisor| {
            expressions[group].evaluate_values(&[first, ScalarValue::bigint(divisor)], context, &workspace)
        };
        assert_eq!(evaluate(0, ScalarValue::bigint(8), 2), Ok(vec![ScalarValue::bigint(13)]));
        assert_eq!(evaluate(0, ScalarValue::NULL, 2), Ok(vec![ScalarValue::NULL]));
        // Strict calls still evaluate later arguments after a NULL first argument.
        assert_eq!(evaluate(0, ScalarValue::NULL, 0), Err(Error::DivisionByZero));
        assert_eq!(evaluate(1, ScalarValue::bigint(-6), 0), Ok(vec![ScalarValue::bigint(6)]));
        assert_eq!(evaluate(0, ScalarValue::bigint(1), 5), Ok(vec![ScalarValue::bigint(3)]));
    });
}

#[test]
fn bound_predicates_keep_three_valued_short_circuiting() {
    let expressions = prepare_expressions([
        Node::Input(InputSlot(0)),
        signed(1),
        Node::Parameter { slot: 0 },
        test_call(procedure::INT8DIV, [1, 2]),
        Node::NativeCompare(Comparison::Eq, None, 3, 1),
        Node::Or(vec![0, 4]),
    ], [BOOLEAN, BIGINT, BIGINT, BIGINT, BOOLEAN, BOOLEAN]).unwrap();
    let predicates = ExpressionGroup::predicates(vec![expressions[5].clone()]);
    let workspace = predicates.workspace();
    with_test_context(|context| {
        let evaluate = |flag, divisor| {
            predicates.matches(&[flag], &[ScalarValue::bigint(divisor)], context, &workspace)
        };
        assert_eq!(evaluate(ScalarValue::boolean(true), 0), Ok(true));
        assert_eq!(evaluate(ScalarValue::NULL, 0), Err(Error::DivisionByZero));
        assert_eq!(evaluate(ScalarValue::NULL, 1), Ok(true));
        assert_eq!(evaluate(ScalarValue::NULL, 2), Ok(false));
    });
}

#[test]
fn only_explicit_memo_slots_share_a_result_and_only_for_one_row() {
    use std::cell::Cell;

    let addition = test_call(procedure::INT8PL, [
        PhysicalExpr::input(InputSlot(0), BIGINT),
        PhysicalExpr::constant(ScalarValue::bigint(1), BIGINT),
    ]);
    let plain = PhysicalExpr::try_new(addition.clone(), BIGINT).unwrap();
    let shared = PhysicalExpr::with_projection_slot(addition, BIGINT, Some(0)).unwrap();
    let mut layout = WorkspaceLayout::default();
    let expressions = [shared.clone(), shared, plain.clone(), plain]
        .into_iter()
        .enumerate()
        .map(|(column, expression)| layout.bind_output(expression, column))
        .collect::<Vec<_>>();
    let workspace = layout.workspace(1);
    with_test_context(|context| {
        for (input, fail) in [(Some(1), true), (Some(4), false), (None, false), (Some(9), false)] {
            let source = input.map_or(ScalarValue::NULL, ScalarValue::bigint);
            let reads = Cell::new(0);
            let mut output = Vec::new();
            let result = workspace.evaluate_projection_into(
                expressions.iter().map(AsRef::as_ref),
                |_, declaration| {
                    reads.set(reads.get() + 1);
                    Ok(source.view(declaration)?)
                },
                &[],
                context,
                |column, value| {
                    if fail { return Err(Error::InvalidRow); }
                    assert_eq!(column, output.len());
                    output.push(value);
                    Ok(())
                },
            );
            if fail {
                assert_eq!(result, Err(Error::InvalidRow));
                assert_eq!(reads.get(), 1);
            } else {
                result.unwrap();
                let expected = input.map_or(ScalarValue::NULL, |value| ScalarValue::bigint(value + 1));
                assert_eq!(output, vec![expected; 4]);
                // A computed NULL must be reused too. Merely sharing an Arc is insufficient.
                assert_eq!(reads.get(), 3);
            }
        }
    });
}

#[test]
fn bound_case_selects_one_argument_and_sql_calls_keep_their_own_inputs() {
    let expressions = prepare_expressions([
        Node::Parameter { slot: 0 },
        Node::Parameter { slot: 1 },
        signed(6),
        test_call(procedure::INT8DIV, [2, 1]),
        Node::Case {
            selector: None,
            arms: vec![(0, 2)],
            otherwise: Some(3),
            text_type: None,
        },
        Node::SqlCall {
            function: Oid::INVALID,
            procedural: false,
            arguments: vec![4],
            body: PhysicalExpr::input(InputSlot(0), BIGINT),
            returns_set: false,
            strict: true,
            assertions: vec![],
            notices: vec![],
        },
        test_call(procedure::INT8PL, [2, 5]),
    ], [BOOLEAN, BIGINT, BIGINT, BIGINT, BIGINT, BIGINT, BIGINT]).unwrap();
    let group = ExpressionGroup::values(vec![expressions[6].clone()]);
    let workspace = group.workspace();
    with_test_context(|context| {
        let run = |flag, divisor| group.evaluate_values(&[flag, divisor], context, &workspace);
        assert_eq!(run(ScalarValue::boolean(true), ScalarValue::bigint(0)), Ok(vec![ScalarValue::bigint(12)]));
        assert_eq!(run(ScalarValue::NULL, ScalarValue::bigint(0)), Err(Error::DivisionByZero));
        assert_eq!(run(ScalarValue::boolean(false), ScalarValue::NULL), Ok(vec![ScalarValue::NULL]));
        assert_eq!(run(ScalarValue::NULL, ScalarValue::bigint(2)), Ok(vec![ScalarValue::bigint(9)]));
    });
}

#[test]
fn bitmap_rejection_index_is_relative_to_the_remaining_predicates() {
    let predicates = ExpressionGroup::predicates(vec![
        PhysicalExpr::constant(ScalarValue::boolean(true), BOOLEAN),
        PhysicalExpr::input(InputSlot(0), BOOLEAN),
        PhysicalExpr::input(InputSlot(1), BOOLEAN),
        PhysicalExpr::input(InputSlot(2), BOOLEAN),
    ]);
    with_test_context(|context| {
        assert!(matches!(predicates.bind_constants(0, &[], context), Ok(std::borrow::Cow::Borrowed(_))));
        let remaining = predicates.bind_constants(1, &[], context).unwrap();
        let mut rejected = Vec::new();
        let result = remaining.matches_observed(
            &[ScalarValue::boolean(true), ScalarValue::NULL],
            &[],
            context,
            &remaining.workspace(),
            |position| rejected.push(position),
        );
        assert_eq!(result, Ok(false));
        assert_eq!(rejected, [1]);
    });
}

#[test]
fn bound_projection_preserves_record_array_layouts() {
    let array = ScalarValue::record_array(br#"{"(42)"}"#.as_slice().into(), vec![INTEGER]);
    let group = ExpressionGroup::values(vec![
        PhysicalExpr::input(InputSlot(0), Oid::RECORD_ARRAY.sql_type()),
    ]);
    with_test_context(|context| {
        let mut written = 0;
        group.workspace().evaluate_projection_with_values_into(
            group.iter().map(AsRef::as_ref),
            |_| Ok(&array),
            &[],
            context,
            |column, value| {
                assert_eq!(column, 0);
                assert_eq!(value.record_array_types(), array.record_array_types());
                written += 1;
                Ok(())
            },
        ).unwrap();
        assert_eq!(written, 1);
    });
}

#[test]
fn mixed_row_outer_and_parameter_inputs_are_bound_only_when_reached() {
    let ty = Oid::INT4.sql_type();
    let local = PhysicalExpr::input(InputSlot(0), ty.clone());
    let outer = PhysicalExpr::try_new(PhysicalExprKind::OuterInput(InputSlot(0)), ty.clone()).unwrap();
    let parameter = PhysicalExpr::try_new(PhysicalExprKind::Parameter { slot: 0 }, ty.clone()).unwrap();
    let sum = bound_call(procedure::INT4PL, [local, outer]);
    let result = bound_call(procedure::INT4PL, [sum, parameter]);
    let int = ScalarValue::integer;
    with_test_context(|context| {
        assert_eq!(result.evaluate_with_values(&[int(1)], &[int(5)], context), Err(Error::MissingInput));
        for (a, b, c, expected) in [(2, 3, 5, 10), (-9, 6, -2, -5)] {
            let outer_row = [int(b)];
            let context = EvalContext { outer: Some(&outer_row), ..context };
            let row = [int(a)];
            let args = [int(c)];
            assert_eq!(result.evaluate_with_values(&row, &args, context), Ok(int(expected)));
            assert_eq!(result.evaluate_with_input(|_| Ok(int(a)), &args, context), Ok(int(expected)));
            let borrowed = result.evaluate_with_borrowed_input(
                |slot, ty| Ok(row[slot.0].view(ty)?), &args, context,
            );
            assert_eq!(borrowed, Ok(int(expected)));
            assert_eq!(result.evaluate_with_values(&[ScalarValue::NULL], &args, context), Ok(ScalarValue::NULL));
        }
    });
}

#[test]
fn selector_coercion_precedes_the_arm_and_keeps_the_original_subject() {
    let int = ScalarValue::integer;
    let ty = Oid::INT4.sql_type();
    let input = |slot| PhysicalExpr::input(InputSlot(slot), ty.clone());
    let equality = PreparedComparison::Native(Comparison::Eq, None);
    let PhysicalExprKind::Call { function, .. } = test_call(procedure::ABS_INT4, [()]) else {
        unreachable!()
    };
    let first = PreparedSubjectComparison {
        comparison: equality.clone(),
        cast: Some(Arc::new(SubjectCast { target: ty.clone(), function: Some(function) })),
    };
    let expression = PhysicalExpr::try_new(PhysicalExprKind::Case {
        selector: Some(CaseSelector {
            input: input(0),
            comparisons: Box::new([first, equality.into()]),
        }),
        arms: vec![(input(1), input(2)), (input(3), input(4))],
        otherwise: None,
        text_type: None,
    }, ty.clone()).unwrap();
    let abs = bound_call(procedure::ABS_INT4, [input(0)]);
    with_test_context(|context| {
        let run = |row: &[ScalarValue], expected: &[usize]| {
            let reads = std::cell::RefCell::new(Vec::new());
            let result = expression.evaluate_with_input(|slot| {
                reads.borrow_mut().push(slot.0);
                row.get(slot.0).cloned().ok_or(Error::MissingInput)
            }, &[], context);
            assert_eq!(reads.into_inner(), expected);
            result
        };
        let invalid = [int(i32::MIN)];
        let overflow = abs.evaluate_with_context(&invalid, context).unwrap_err();
        assert_eq!(run(&invalid, &[0]), Err(overflow));
        assert_eq!(run(&[int(-4), int(4), int(9)], &[0, 1, 2]), Ok(int(9)));
        let row = [int(-4), int(3), int(0), int(-4), int(7)];
        assert_eq!(run(&row, &[0, 1, 3, 4]), Ok(int(7)));
    });
}

#[test]
fn row_comparisons_stop_at_the_first_decisive_pair() {
    let ty = Oid::INT4.sql_type();
    let col = |slot| PhysicalExpr::input(InputSlot(slot), ty.clone());
    let row = |first, second| {
        let declaration = SqlType::anonymous_record(vec![
            ("a".into(), ty.clone()), ("b".into(), ty.clone()),
        ]).unwrap();
        PhysicalExpr::try_new(PhysicalExprKind::Record {
            inputs: vec![col(first), col(second)], types: vec![ty.clone(); 2],
        }, declaration).unwrap()
    };
    let compare = |op| {
        PhysicalExpr::try_new(
            PhysicalExprKind::NativeCompare(op, None, row(0, 2), row(1, 3)), Oid::BOOL.sql_type()
        ).unwrap()
    };
    let equal = compare(Comparison::Eq);
    let less = compare(Comparison::Lt);
    let null_safe = compare(Comparison::NullSafeEq);
    let int = ScalarValue::integer;
    let flag = ScalarValue::boolean;
    with_test_context(|context| {
        let pair = [int(1), int(2)];
        assert_eq!(less.evaluate_with_context(&pair, context), Ok(flag(true)));
        assert_eq!(equal.evaluate_with_context(&pair, context), Ok(flag(false)));
        let null = ScalarValue::NULL;
        let data = [null.clone(), int(2), int(3), int(4)];
        assert_eq!(less.evaluate_with_context(&data[..2], context), Ok(null.clone()));
        assert_eq!(null_safe.evaluate_with_context(&data[..2], context), Ok(flag(false)));
        assert_eq!(equal.evaluate_with_context(&data[..2], context), Err(Error::MissingInput));
        assert_eq!(equal.evaluate_with_context(&data, context), Ok(flag(false)));
        let tie = [null.clone(), null.clone(), int(4), int(4)];
        assert_eq!(equal.evaluate_with_context(&tie, context), Ok(null));
        assert_eq!(null_safe.evaluate_with_context(&tie, context), Ok(flag(true)));
    });
}

#[test]
fn null_subscripts_stop_and_failed_array_elements_leave_no_partial_dimensions() {
    use sql_types::postgres::{ArrayAxis, ArraySubscripts};
    let array_type = Oid::INT4_ARRAY.sql_type();
    let arrays = |slot| PhysicalExpr::input(InputSlot(slot), array_type.clone());
    let matrix = PhysicalExpr::try_new(PhysicalExprKind::Array {
        inputs: vec![arrays(0), arrays(1), arrays(2)], element: Oid::INT4_ARRAY,
    }, array_type.clone()).unwrap();
    let axes = ArraySubscripts::new(&[ArrayAxis::Index, ArrayAxis::Index]).unwrap();
    let index = |slot| PhysicalExpr::input(InputSlot(slot), Oid::INT4.sql_type());
    let item = PhysicalExpr::try_new(PhysicalExprKind::Subscript {
        array: arrays(0), bounds: Box::new([index(1), index(2)]), spec: axes,
    }, Oid::INT4.sql_type()).unwrap();
    let text = |s: &str| postgres::text(s.to_owned());
    with_test_context(|context| {
        let null = ScalarValue::NULL;
        assert_eq!(item.evaluate_with_context(&[null.clone()], context), Ok(null.clone()));
        let data = [text("{{1,2},{3,4}}"), null.clone()];
        assert_eq!(item.evaluate_with_context(&data, context), Ok(null));
        let mismatch = [text("{1,2}"), text("{3}")];
        let Error::Function(error) = matrix.evaluate_with_context(&mismatch, context).unwrap_err() else {
            panic!("the dimension mismatch must precede a read of the missing third element")
        };
        assert_eq!(error.state, sql_error::SqlState::ARRAY_SUBSCRIPT_ERROR);
        let rows = [text("{1,2}"), text("{3,4}"), text("{5,6}")];
        let values = matrix.evaluate_with_context(&rows, context).unwrap();
        let input = [values, ScalarValue::integer(2), ScalarValue::integer(1)];
        assert_eq!(item.evaluate_with_context(&input, context), Ok(ScalarValue::integer(3)));
    });
}

#[test]
fn a_reentrant_projection_has_its_own_shared_values_and_live_budget() {
    let mut layout = WorkspaceLayout::default();
    let shared = PhysicalExpr::input(InputSlot(0), BIGINT).with_memo_slot(0);
    let expressions = [
        layout.bind_output(shared.clone(), 0),
        layout.bind_output(shared, 1),
    ];
    let workspace = layout.workspace(1);
    with_test_context(|context| {
        let evaluate = |slots: usize| {
            let control = crate::ExecControl::default()
                .with_memory_budget_bytes(slots * size_of::<Option<ScalarValue>>());
            let context = context.with_control(&control);
            let outer = ScalarValue::bigint(11);
            let inner = ScalarValue::bigint(22);
            let mut result = Vec::new();
            workspace.evaluate_projection_with_values_into(
                expressions.iter().map(AsRef::as_ref),
                |_| Ok(&outer),
                &[],
                context,
                |column, value| {
                    result.push(value);
                    if column == 0 {
                        workspace.evaluate_projection_with_values_into(
                            expressions.iter().map(AsRef::as_ref),
                            |_| Ok(&inner),
                            &[],
                            context,
                            |_, value| {
                                result.push(value);
                                Ok(())
                            },
                        )?;
                    }
                    Ok(())
                },
            )?;
            Ok(result)
        };
        assert_eq!(evaluate(1), Err(Error::SpillMemory));
        assert_eq!(evaluate(2), Ok([11, 22, 22, 11].map(ScalarValue::bigint).to_vec()));
    });
}
