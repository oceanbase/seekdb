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

type Node = PhysicalExprKind<usize>;

#[test]
fn membership_stops_on_cancellation_and_disconnect() {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let member = PhysicalExpr::input(InputSlot(1));
    let expression = PhysicalExpr::try_new(PhysicalExprKind::In {
        input: PhysicalExpr::input(InputSlot(0)), members: vec![member; 200],
        collation: None, fixed_scales: Vec::new(), operator: Comparison::Eq, all: false,
    }).unwrap();
    let cancelled = AtomicBool::new(false);
    let disconnected = AtomicBool::new(false);
    let control = ExecControl::new(Instant::now() + Duration::from_secs(1), false, Some(&cancelled))
        .with_disconnect(Some(&disconnected));
    for (signal, reason) in [(&cancelled, ExecutionInterruption::Cancelled), (&disconnected, ExecutionInterruption::Disconnected)] {
        let reads = Cell::new(0);
        let eval = EvalContext { control, ..EvalContext::default() };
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
}

fn prepare_expressions(nodes: Vec<Node>) -> Result<Vec<Arc<PhysicalExpr>>, Error> {
    let mut expressions = Vec::<Arc<PhysicalExpr>>::with_capacity(nodes.len());
    for node in nodes {
        let kind = node.try_map_children(|index| {
            expressions.get(index).cloned().ok_or(Error::InvalidProgram)
        })?;
        expressions.push(PhysicalExpr::try_new(kind)?);
    }
    Ok(expressions)
}

fn signed(value: i64) -> Node {
    Node::Constant(ScalarValue::bigint(value))
}

#[test]
fn postgres_numeric_uses_value_scale_and_rejects_unrepresentable_products() {
    use types::postgres::{
        routines::{Arithmetic, Implementation},
        Builtin,
    };
    let numeric = Builtin::Numeric.logical_type();
    let number = |text: &str| {
        ScalarValue::decimal(Decimal::from_sql_text(text.as_bytes()).unwrap()).unwrap()
    };
    for function in [Implementation::Abs, Implementation::Negate] {
        let expression = PhysicalExpr::try_new(PhysicalExprKind::Unary {
            function,
            source: Builtin::Numeric,
            result: numeric.clone(),
            input: PhysicalExpr::input(InputSlot(0)),
        })
        .unwrap();
        assert_eq!(
            expression.evaluate(&[number("-1.2300")]),
            Ok(number("1.2300"))
        );
    }
    let product = BinaryOp::Numeric(Arithmetic::Multiply);
    assert_eq!(
        product.apply(&number("0.0000000000000001"), &number("0.0000000000000001")),
        Err(Error::Decimal(DecimalError::OutOfRange))
    );
}

#[test]
fn postgres_character_casts_apply_width_in_characters_and_preserve_collation() {
    use types::postgres::{routines::Implementation, Builtin};
    let source =
        ScalarValue::from_bytes(&Builtin::Text.logical_type(), "海星a".as_bytes()).unwrap();
    for (ty, width, expected) in [
        (Builtin::Varchar, 2, "海星"),
        (Builtin::Bpchar, 4, "海星a "),
    ] {
        let result = ty.declared(width).unwrap();
        let cast = PhysicalExpr::try_new(PhysicalExprKind::Unary {
            function: Implementation::Convert,
            source: Builtin::Text,
            result: result.clone(),
            input: PhysicalExpr::input(InputSlot(0)),
        })
        .unwrap();
        let value = cast.evaluate(std::slice::from_ref(&source)).unwrap();
        assert_eq!(value.as_bytes().unwrap(), Some(expected.as_bytes()));
        assert_eq!(value.to_logical_type(), result);
    }
}

#[test]
fn numeric_functions_reject_non_numeric_results_with_the_same_payload_width() {
    let absolute = |value, result| {
        let expr = PhysicalExpr::try_new(PhysicalExprKind::Absolute {
            input: PhysicalExpr::constant(value), result,
        })?;
        expr.evaluate(&[])
    };
    let time = LogicalType::time(6).unwrap();
    let bit = LogicalType::bit(8).unwrap();
    assert_eq!(
        absolute(ScalarValue::bigint(-3), LogicalType::I32),
        Ok(ScalarValue::bigint(3))
    );
    assert_eq!(
        absolute(ScalarValue::unsigned(u64::MAX), LogicalType::U64),
        Ok(ScalarValue::unsigned(u64::MAX))
    );
    assert_eq!(
        absolute(ScalarValue::bigint(-3), time),
        Err(Error::TypeMismatch)
    );
    assert_eq!(
        absolute(ScalarValue::unsigned(1), bit),
        Err(Error::TypeMismatch)
    );
    for precision in [9, 18, 38, 65] {
        let decimal = LogicalType::decimal(precision, 2).unwrap();
        let target = decimal.clone();
        let kind = Node::assignment(0, &target, OverflowPolicy::Error).unwrap();
        assert!(matches!(kind, Node::AssignDecimal { target, .. } if target == decimal));
        assert_eq!(
            absolute(ScalarValue::bigint(-3), target.clone()),
            Err(Error::TypeMismatch)
        );
        let input = ScalarValue::decimal(Decimal::from_sql_text(b"-3.25").unwrap()).unwrap();
        let expected =
            ScalarValue::decimal_with_type(&target, Decimal::from_sql_text(b"3.25").unwrap())
                .unwrap();
        assert_eq!(absolute(input, target), Ok(expected));
    }
}

#[test]
fn assignments_preserve_time_units_bit_limits_and_enum_domains() {
    let assign = |value, target| {
        let input = PhysicalExpr::constant(value);
        let kind = PhysicalExprKind::assignment(input, &target, OverflowPolicy::Error).unwrap();
        PhysicalExpr::try_new(kind)?.evaluate(&[])
    };
    let time = LogicalType::time(3).unwrap();
    assert_eq!(
        assign(ScalarValue::temporal(Temporal::time(123_600).unwrap()), time),
        Ok(ScalarValue::temporal_at(Temporal::time(124_000).unwrap(), 3).unwrap())
    );
    assert_eq!(
        assign(
            ScalarValue::temporal(Temporal::year(2026)),
            LogicalType::YEAR
        ),
        Ok(ScalarValue::temporal(Temporal::year(2026)))
    );
    let bit = LogicalType::bit(2).unwrap();
    assert_eq!(
        assign(ScalarValue::unsigned(4), bit),
        Err(Error::ValueTooLong)
    );
    for kind in [
        types::LogicalTypeId::Enum,
        types::LogicalTypeId::Set,
    ] {
        let domain = (if kind == types::LogicalTypeId::Enum {
            LogicalType::enumeration
        } else {
            LogicalType::set
        })(vec![Arc::from(&b"x"[..])], TextCollation::DEFAULT)
        .unwrap();
        // These require label-aware conversion, never a YEAR or BIT assignment.
        assert!(Node::assignment(0, &domain, OverflowPolicy::Error).is_none());
    }
}

#[test]
fn mixed_integer_operators_use_the_declared_result_sign() {
    let strict = DivisionByZero::Error;
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::Input(crate::InputSlot(1)),
        Node::Binary(BinaryOp::Unsigned(IntegerOperation::Div, strict), 0, 1),
        Node::Binary(BinaryOp::ModSigned(strict), 0, 1),
        Node::Binary(BinaryOp::Unsigned(IntegerOperation::Mod, strict), 0, 1),
        Node::Binary(BinaryOp::SubSigned, 0, 1),
    ])
    .unwrap();

    assert_eq!(
        program[2].evaluate(&[ScalarValue::bigint(-1), ScalarValue::unsigned(4)]),
        Ok(ScalarValue::unsigned(0)),
    );
    assert_eq!(
        program[2].evaluate(&[ScalarValue::bigint(-11), ScalarValue::unsigned(4)]),
        Err(Error::MixedIntegerOverflow {
            operation: IntegerOperation::Div,
            signed: -11,
            unsigned: 4,
            signed_left: true,
        }),
    );
    assert_eq!(
        program[2].evaluate(&[ScalarValue::unsigned(1), ScalarValue::bigint(0)]),
        Err(Error::DivisionByZero),
    );
    assert_eq!(
        program[3].evaluate(&[ScalarValue::bigint(i64::MIN), ScalarValue::unsigned(u64::MAX)]),
        Ok(ScalarValue::bigint(i64::MIN)),
    );
    assert_eq!(
        program[4].evaluate(&[ScalarValue::unsigned(11), ScalarValue::bigint(i64::MIN)]),
        Ok(ScalarValue::unsigned(11)),
    );
    assert_eq!(
        program[5].evaluate(&[ScalarValue::unsigned(u64::MAX - 1), ScalarValue::unsigned(u64::MAX)]),
        Ok(ScalarValue::bigint(-1)),
    );
}

#[test]
fn c_comparison_strips_only_spaces_and_only_between_fixed_char_values() {
    let rule = TextCollation::C;
    let short = LogicalType::char(1, rule);
    let long = LogicalType::char(8, rule);
    let varchar = LogicalType::varchar(8, rule);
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
        assert_eq!(crate::compare_with_collation(value, right, Some(rule)).unwrap(), expected);
    }
}

#[test]
fn enum_and_set_casts_resolve_labels_and_numeric_fallback() {
    let text_type = TextCollation::C;
    let definition = |kind, labels: &[&[u8]]| {
        (if kind == types::LogicalTypeId::Enum {
            LogicalType::enumeration
        } else {
            LogicalType::set
        })(
            labels.iter().map(|&bytes| Arc::from(bytes)).collect(),
            TextCollation::C,
        )
        .unwrap()
    };
    let enumeration = definition(types::LogicalTypeId::Enum, &[b"z", b"a", b"3", b""]);
    let set = definition(types::LogicalTypeId::Set, &[b"z", b"a", b"b", b""]);
    let enum_type = enumeration.clone();
    let set_type = set.clone();
    let varchar = LogicalType::varchar(32, text_type);
    let text = |bytes| ScalarValueView::try_bytes(&varchar, bytes).unwrap();
    for (input, expected) in [
        (&b"z"[..], ScalarValue::enumeration(&enum_type, 1).unwrap()),
        (&b"2"[..], ScalarValue::enumeration(&enum_type, 2).unwrap()),
        (&b""[..], ScalarValue::enumeration(&enum_type, 4).unwrap()),
    ] {
        assert_eq!(
            crate::enumset::cast(&enum_type, text(input), OverflowPolicy::Error),
            Ok(expected)
        );
    }
    for label in ["Z", "z ", "Z  "] {
        assert_eq!(
            crate::enumset::cast(&enum_type, text(label.as_bytes()), OverflowPolicy::Error),
            Err(Error::DataTruncated)
        );
    }
    assert_eq!(
        crate::enumset::cast(&enum_type, text(b"-0"), OverflowPolicy::Error),
        Err(Error::DataTruncated)
    );
    assert_eq!(
        crate::enumset::cast(&set_type, text(b"a,z,invalid"), OverflowPolicy::Clamp),
        Ok(ScalarValue::set(&set_type, 3).unwrap())
    );
    assert_eq!(
        crate::enumset::cast(&set_type, text(b"a,z,invalid"), OverflowPolicy::Error),
        Err(Error::DataTruncated)
    );
    assert_eq!(
        crate::enumset::cast(&set_type, text(b"a ,z"), OverflowPolicy::Clamp),
        Ok(ScalarValue::set(&set_type, 1).unwrap())
    );
    assert_eq!(
        crate::enumset::cast(&set_type, text(b"9"), OverflowPolicy::Error),
        Ok(ScalarValue::set(&set_type, 9).unwrap())
    );
    assert_eq!(
        crate::enumset::to_text(
            &set,
            ScalarValue::set(&set_type, 9).unwrap().view(),
            text_type
        ),
        Ok(ScalarValue::text(Arc::from(&b"z,"[..]), text_type).unwrap())
    );
}

#[test]
fn logical_nodes_preserve_nulls_and_short_circuit() {
    let program = prepare_expressions(vec![
        Node::Constant(ScalarValue::NULL),
        signed(0),
        signed(1),
        Node::Binary(BinaryOp::DivSigned(DivisionByZero::Error), 2, 1),
        Node::And(vec![0, 1, 3]),
        Node::Or(vec![0, 2, 3]),
        Node::And(vec![0, 2]),
        Node::Or(vec![0, 1]),
        Node::Or(vec![0, 3]),
        Node::Binary(BinaryOp::Compare(Comparison::Eq), 0, 3),
        Node::Binary(BinaryOp::Compare(Comparison::NullSafeEq), 0, 0),
        Node::Case {
            selector: None,
            arms: vec![(0, 3), (2, 1)],
            otherwise: Some(3),
            text_type: None,
            fixed_scales: Vec::new(),
        },
        Node::Case {
            selector: Some(CaseSelector { input: 0, collation: None }),
            arms: vec![(3, 1)],
            otherwise: Some(2),
            text_type: None,
            fixed_scales: Vec::new(),
        },
    ])
    .unwrap();

    for (root, expected) in [
        (4, Ok(ScalarValue::bigint(0))),
        (5, Ok(ScalarValue::bigint(1))),
        (6, Ok(ScalarValue::NULL)),
        (7, Ok(ScalarValue::NULL)),
        (8, Err(Error::DivisionByZero)),
        (9, Ok(ScalarValue::NULL)),
        (10, Ok(ScalarValue::bigint(1))),
        (11, Ok(ScalarValue::bigint(0))),
        (12, Ok(ScalarValue::bigint(1))),
    ] {
        assert_eq!(program[root].evaluate(&[]), expected, "root {root}");
    }
}

#[test]
fn text_nodes_keep_bytes_and_apply_their_null_evaluation_rules() {
    let text_type = TextCollation::C;
    let program = prepare_expressions(vec![
        Node::Constant(ScalarValue::NULL),
        Node::Constant(ScalarValue::text(Arc::from("首".as_bytes()), text_type).unwrap()),
        signed(-42),
        Node::ToText { input: 2, target: text_type },
        Node::Concat {
            inputs: vec![1, 3],
            text_type: Some(text_type),
            max_bytes: 6,
        },
        Node::ByteLength(4),
        signed(0),
        Node::Binary(BinaryOp::DivSigned(DivisionByZero::Error), 2, 6),
        Node::FirstNonNull { inputs: vec![0, 1, 7], text_type: Some(text_type) },
        Node::Concat {
            inputs: vec![0, 1, 3],
            text_type: Some(text_type),
            max_bytes: 5,
        },
    ])
    .unwrap();
    assert_eq!(program[5].evaluate(&[]), Ok(ScalarValue::bigint(6)));
    assert_eq!(
        program[8].evaluate(&[]),
        Ok(ScalarValue::text(Arc::from("首".as_bytes()), text_type).unwrap()),
    );
    assert_eq!(program[9].evaluate(&[]), Err(Error::StringTooLong));
}

#[test]
fn signed_arithmetic_reports_overflow_and_handles_division_mode() {
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        signed(i64::MIN),
        signed(-1),
        signed(0),
        Node::Binary(BinaryOp::AddSigned, 0, 2),
        Node::Binary(BinaryOp::DivSigned(DivisionByZero::Null), 1, 3),
        Node::Binary(BinaryOp::DivSigned(DivisionByZero::Null), 1, 2),
        Node::Binary(BinaryOp::ModSigned(DivisionByZero::Null), 1, 2),
        Node::Binary(BinaryOp::ModSigned(DivisionByZero::Error), 1, 3),
    ])
    .unwrap();

    assert_eq!(
        program[4].evaluate(&[ScalarValue::bigint(7)]),
        Ok(ScalarValue::bigint(6))
    );
    assert_eq!(program[4].evaluate(&[ScalarValue::NULL]), Ok(ScalarValue::NULL));
    assert_eq!(
        program[4].evaluate(&[ScalarValue::bigint(i64::MIN)]),
        Err(Error::Overflow {
            operation: IntegerOperation::Add,
            left: i64::MIN,
            right: -1
        })
    );
    assert_eq!(program[5].evaluate(&[]), Ok(ScalarValue::NULL));
    assert_eq!(
        program[6].evaluate(&[]),
        Err(Error::Overflow {
            operation: IntegerOperation::Div,
            left: i64::MIN,
            right: -1
        })
    );
    assert_eq!(program[7].evaluate(&[]), Ok(ScalarValue::bigint(0)));
    assert_eq!(program[8].evaluate(&[]), Err(Error::DivisionByZero));
}

#[test]
fn resolved_comparisons_keep_integer_precision_and_binary_bytes() {
    assert_eq!(
        ScalarValue::bit_value(9, 0x101)
            .unwrap()
            .view()
            .compare(ScalarValue::bit_value(9, 1).unwrap().view()),
        Ok(Ordering::Greater)
    );
    let program = prepare_expressions(vec![
        signed(-1),
        signed(i64::MAX),
        Node::Constant(ScalarValue::unsigned(u64::MAX)),
        Node::Constant(ScalarValue::unsigned(i64::MAX as u64)),
        Node::Input(crate::InputSlot(0)),
        Node::Input(crate::InputSlot(1)),
        Node::Binary(BinaryOp::Compare(Comparison::Lt), 0, 2),
        Node::Binary(BinaryOp::Compare(Comparison::Eq), 1, 3),
        Node::Binary(BinaryOp::Compare(Comparison::Lt), 4, 5),
    ])
    .unwrap();
    let bytes = [
        ScalarValue::binary(Arc::from([0, 255])),
        ScalarValue::binary(Arc::from([1, 0])),
    ];

    assert_eq!(program[6].evaluate(&[]), Ok(ScalarValue::bigint(1)));
    assert_eq!(program[7].evaluate(&[]), Ok(ScalarValue::bigint(1)));
    assert_eq!(program[8].evaluate(&bytes), Ok(ScalarValue::bigint(1)));
}

#[test]
fn physical_expressions_limit_depth_and_evaluation_work() {
    let mut root = PhysicalExpr::constant(ScalarValue::bigint(0));
    for _ in 1..MAX_DEPTH {
        root = PhysicalExpr::try_new(PhysicalExprKind::Not(root)).unwrap();
    }
    assert!(matches!(
        PhysicalExpr::try_new(PhysicalExprKind::Not(root)),
        Err(Error::ProgramLimit)
    ));

    let mut shared = PhysicalExpr::constant(ScalarValue::bigint(1));
    for _ in 0..15 {
        shared = PhysicalExpr::try_new(PhysicalExprKind::Binary(
            BinaryOp::AddSigned, shared.clone(), shared,
        )).unwrap();
    }
    assert!(matches!(
        PhysicalExpr::try_new(PhysicalExprKind::Binary(BinaryOp::AddSigned, shared.clone(), shared)),
        Err(Error::ProgramLimit)
    ));
}

#[test]
fn decimal_arithmetic_preserves_the_carry_and_full_width_integer_operand() {
    let left = Decimal::from_sql_text(b"0.2345").unwrap();
    assert_eq!((left.required_precision(), left.scale()), (4, 4));
    let result_type = LogicalType::decimal(25, 4).unwrap();
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::Input(crate::InputSlot(1)),
        Node::Binary(BinaryOp::Decimal(DecimalOp::Add, result_type.clone()), 0, 1),
    ])
    .unwrap();
    assert_eq!(
        program[2].evaluate(&[
            ScalarValue::decimal(left).unwrap(),
            ScalarValue::unsigned(u64::MAX)
        ]),
        Ok(ScalarValue::decimal_with_type(
            &result_type,
            Decimal::from_sql_text(b"18446744073709551615.2345").unwrap()
        )
        .unwrap()),
    );
}

#[test]
fn sql_division_truncates_at_the_calculation_scale_before_assignment() {
    // The binding rule for two DECIMAL(8,2) operands with increment 4.
    let calculation_type = LogicalType::decimal(26, 18).unwrap();
    let destination = LogicalType::decimal(12, 4).unwrap();
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::Input(crate::InputSlot(1)),
        Node::Binary(
            BinaryOp::Decimal(
                DecimalOp::DivTruncate(DivisionByZero::Null),
                calculation_type.clone(),
            ),
            0,
            1,
        ),
        Node::assignment(2, &destination, OverflowPolicy::Error).unwrap(),
    ])
    .unwrap();
    let value = |text: &[u8]| ScalarValue::decimal(Decimal::from_sql_text(text).unwrap()).unwrap();
    let input = [value(b"-1.00"), value(b"6.00")];
    assert_eq!(
        program[2].evaluate(&input),
        Ok(value(b"-0.166666666666666666")
            .with_type(&calculation_type)
            .unwrap())
    );
    assert_eq!(
        program[3].evaluate(&input),
        Ok(value(b"-0.1667").with_type(&destination).unwrap())
    );
    assert_eq!(
        program[2].evaluate(&[value(b"1.00"), ScalarValue::bigint(0)]),
        Ok(ScalarValue::NULL)
    );
}

#[test]
fn decimal_arithmetic_keeps_precision_and_uses_the_resolved_scale() {
    let wide = LogicalType::decimal(65, 2).unwrap();
    let unit = LogicalType::decimal(65, 0).unwrap();
    let left =
        Decimal::parse_literal(b"123456789012345678901234567890123456789.25", &wide).unwrap();
    let addend = Decimal::parse_literal(b"-0.25", &wide).unwrap();
    let sum = Decimal::parse_literal(b"123456789012345678901234567890123456789", &wide).unwrap();

    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::Input(crate::InputSlot(1)),
        Node::Constant(ScalarValue::decimal(sum.clone()).unwrap()),
        Node::Binary(BinaryOp::Decimal(DecimalOp::Add, wide.clone()), 0, 1),
        Node::Binary(BinaryOp::Compare(Comparison::Eq), 3, 2),
        Node::Binary(
            BinaryOp::Decimal(DecimalOp::Div(DivisionByZero::Error), unit.clone()),
            0,
            1,
        ),
    ])
    .unwrap();
    let inputs = [
        ScalarValue::decimal(left).unwrap(),
        ScalarValue::decimal(addend).unwrap(),
    ];

    assert_eq!(
        program[3].evaluate(&inputs),
        Ok(ScalarValue::decimal_with_type(&wide, sum).unwrap())
    );
    assert_eq!(program[4].evaluate(&inputs), Ok(ScalarValue::bigint(1)));

    let one = Decimal::parse_literal(b"1.00", &wide).unwrap();
    let negative_two =
        Decimal::parse_literal(b"-2.0", &LogicalType::decimal(65, 1).unwrap()).unwrap();
    assert_eq!(
        program[5].evaluate(&[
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
    let wide = LogicalType::decimal(65, 2).unwrap();
    let narrow = LogicalType::decimal(3, 1).unwrap();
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
        LogicalType::decimal(65, 31),
        Err(types::DecimalDeclarationError::ScaleTooLarge)
    );
}

#[test]
fn signed_casts_use_the_resolved_width_and_overflow_policy() {
    let width = types::LogicalTypeId::I8;
    let target = width;
    let program = prepare_expressions(vec![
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
    ])
    .unwrap();
    assert_eq!(
        program[1].evaluate(&[ScalarValue::bigint(127)]),
        Ok(ScalarValue::bigint(127))
    );
    assert_eq!(
        program[1].evaluate(&[ScalarValue::bigint(128)]),
        Err(Error::SignedOutOfRange { width, value: 128 })
    );
    assert_eq!(
        program[2].evaluate(&[ScalarValue::bigint(128)]),
        Ok(ScalarValue::bigint(127))
    );
    assert_eq!(
        program[2].evaluate(&[ScalarValue::bigint(-129)]),
        Ok(ScalarValue::bigint(-128))
    );
    assert_eq!(program[2].evaluate(&[ScalarValue::NULL]), Ok(ScalarValue::NULL));
}

#[test]
fn unsigned_casts_use_the_resolved_width_and_preserve_u64_values() {
    let width = types::LogicalTypeId::U24;
    let narrow = width;
    let full_range = ScalarValue::unsigned(u64::MAX);
    assert_eq!(
        cast_integer(narrow, &full_range, OverflowPolicy::Error),
        Err(Error::UnsignedOutOfRange { width, value: u64::MAX })
    );
    assert_eq!(
        cast_integer(narrow, &full_range, OverflowPolicy::Clamp),
        Ok(ScalarValue::unsigned(16_777_215))
    );
    assert_eq!(
        cast_integer(
            types::LogicalTypeId::U64,
            &full_range,
            OverflowPolicy::Error
        ),
        Ok(full_range)
    );
}

#[test]
fn exact_numeric_casts_round_before_checking_width_and_preserve_unsigned_magnitude() {
    let signed = types::LogicalTypeId::I8;
    let unsigned = types::LogicalTypeId::U64;
    let decimal =
        |text: &str| ScalarValue::decimal(Decimal::from_sql_text(text.as_bytes()).unwrap()).unwrap();
    let strict = OverflowPolicy::Error;
    let loose = OverflowPolicy::Clamp;

    assert_eq!(
        cast_integer(signed, &decimal("-2.5"), strict),
        Ok(ScalarValue::bigint(-3))
    );
    assert_eq!(
        cast_integer(signed, &decimal("127.49"), strict),
        Ok(ScalarValue::bigint(127))
    );
    assert_eq!(
        cast_integer(signed, &decimal("127.5"), strict),
        Err(Error::SignedOutOfRange {
            width: types::LogicalTypeId::I8,
            value: 128
        }),
    );
    assert_eq!(
        cast_integer(unsigned, &decimal("-0.4"), strict),
        Err(Error::IntegerDomainOutOfRange)
    );
    assert_eq!(
        cast_integer(unsigned, &decimal("-0.4"), loose),
        Ok(ScalarValue::unsigned(0))
    );
    assert_eq!(
        cast_integer(unsigned, &ScalarValue::bigint(-1), strict),
        Err(Error::IntegerDomainOutOfRange)
    );
    assert_eq!(
        cast_integer(signed, &ScalarValue::unsigned(200), loose),
        Ok(ScalarValue::bigint(127))
    );
    assert_eq!(
        cast_integer(unsigned, &decimal("18446744073709551615.49"), strict),
        Ok(ScalarValue::unsigned(u64::MAX)),
    );
    assert_eq!(
        cast_integer(unsigned, &decimal("18446744073709551615.5"), strict),
        Err(Error::IntegerDomainOutOfRange),
    );
    assert_eq!(
        cast_integer(unsigned, &decimal("9999999999999999999999999999999999999999"), loose),
        Ok(ScalarValue::unsigned(u64::MAX)),
    );
}

#[test]
fn bit_assignment_preserves_full_width_and_checks_narrow_targets() {
    let strict = OverflowPolicy::Error;
    let loose = OverflowPolicy::Clamp;
    let full = LogicalType::declare_bit(64).unwrap().bit_width().unwrap();
    let narrow = 9;
    let default_width = LogicalType::declare_bit(0).unwrap().bit_width().unwrap();
    assert_eq!(LogicalType::declare_bit(65), None);
    assert_eq!(
        cast_bit(full, &ScalarValue::bigint(-1), strict),
        Ok(ScalarValue::bit_value(full, u64::MAX).unwrap())
    );
    assert_eq!(
        cast_bit(narrow, &ScalarValue::bigint(-1), strict),
        Err(Error::ValueTooLong)
    );
    assert_eq!(
        cast_bit(narrow, &ScalarValue::bigint(-1), loose),
        Ok(ScalarValue::bit_value(narrow, 511).unwrap())
    );
    assert_eq!(
        cast_bit(default_width, &ScalarValue::unsigned(2), strict),
        Err(Error::ValueTooLong)
    );
    assert_eq!(
        cast_bit(narrow, &ScalarValue::binary(Arc::from([1, 1])), strict),
        Ok(ScalarValue::bit_value(narrow, 257).unwrap())
    );
    assert_eq!(
        cast_integer(
            types::LogicalTypeId::I64,
            &ScalarValue::bit_value(full, u64::MAX).unwrap(),
            strict
        ),
        Ok(ScalarValue::bigint(-1)),
    );
}

#[test]
fn bit_division_retains_the_out_of_range_condition_for_negative_quotients() {
    let operation = BinaryOp::BitDivision(DivisionByZero::Null);
    assert_eq!(
        operation.apply(&ScalarValue::unsigned(257), &ScalarValue::bigint(-2)),
        Err(Error::BitDivisionOutOfRange),
    );
    assert_eq!(
        operation.apply(&ScalarValue::bigint(-1), &ScalarValue::unsigned(2)),
        Ok(ScalarValue::unsigned(0)),
    );
    assert_eq!(operation.apply(&ScalarValue::unsigned(1), &ScalarValue::bigint(0)), Ok(ScalarValue::NULL));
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
fn fixed_real_assignment_uses_the_target_width_and_rounds_midpoints_to_even() {
    let target = LogicalType::declare_floating(types::LogicalTypeId::F32, 5, Some(2)).unwrap();
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &target, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &target, OverflowPolicy::Clamp).unwrap(),
    ])
    .unwrap();
    assert_eq!(
        program[1].evaluate(&[ScalarValue::double(1.125)]),
        Ok(ScalarValue::float(1.12).with_type(&target).unwrap())
    );
    assert_eq!(
        program[1].evaluate(&[ScalarValue::double(999.990001)]),
        Ok(ScalarValue::float(999.99).with_type(&target).unwrap())
    );
    assert_eq!(
        program[1].evaluate(&[ScalarValue::double(1000.0)]),
        Err(Error::FloatOutOfRange)
    );
    assert_eq!(
        program[2].evaluate(&[ScalarValue::double(-1000.0)]),
        Ok(ScalarValue::float(-999.99).with_type(&target).unwrap())
    );
}

#[test]
fn real_integer_assignment_rounds_before_checking_the_destination() {
    let signed = LogicalType::I64;
    let unsigned = LogicalType::U64;
    let tiny = LogicalType::I8;
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &signed, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &unsigned, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &tiny, OverflowPolicy::Clamp).unwrap(),
    ]).unwrap();
    assert_eq!(program[1].evaluate(&[ScalarValue::double(-1.5)]), Ok(ScalarValue::bigint(-2)));
    assert_eq!(program[1].evaluate(&[ScalarValue::float(2.5)]), Ok(ScalarValue::bigint(2)));
    assert_eq!(program[2].evaluate(&[ScalarValue::double(-0.5)]), Ok(ScalarValue::unsigned(0)));
    assert_eq!(program[2].evaluate(&[ScalarValue::double(-0.500_000_000_000_000_1)]), Err(Error::FloatOutOfRange));
    assert_eq!(program[1].evaluate(&[ScalarValue::double(9_223_372_036_854_775_808.0)]), Ok(ScalarValue::bigint(i64::MAX)));
    assert_eq!(program[2].evaluate(&[ScalarValue::double(18_446_744_073_709_551_616.0)]), Err(Error::FloatOutOfRange));
    assert_eq!(program[3].evaluate(&[ScalarValue::double(127.5)]), Ok(ScalarValue::bigint(127)));
}

#[test]
fn set_mask_to_signed_bigint_checks_the_rounded_double() {
    let set_type = LogicalType::set(
        (0..64)
            .map(|n| Arc::from(n.to_string().into_bytes()))
            .collect(),
        TextCollation::DEFAULT,
    )
    .unwrap();
    let target = LogicalType::I64;
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::ToDouble(0),
        Node::assignment(1, &target, OverflowPolicy::Error).unwrap(),
        Node::assignment(1, &target, OverflowPolicy::Clamp).unwrap(),
    ])
    .unwrap();
    let high = 1_u64 << 63;
    for (input, expected) in [
        (ScalarValue::NULL, ScalarValue::NULL),
        (
            ScalarValue::set(&set_type, high - 1024).unwrap(),
            ScalarValue::bigint(i64::MAX - 1023),
        ),
        (
            ScalarValue::set(&set_type, high - 1).unwrap(),
            ScalarValue::bigint(i64::MAX),
        ),
        (
            ScalarValue::set(&set_type, high).unwrap(),
            ScalarValue::bigint(i64::MAX),
        ),
        (
            ScalarValue::set(&set_type, high + 1).unwrap(),
            ScalarValue::bigint(i64::MAX),
        ),
    ] {
        assert_eq!(program[2].evaluate(&[input]), Ok(expected));
    }
    for mask in [high + 4096, u64::MAX] {
        assert_eq!(
            program[2].evaluate(&[ScalarValue::set(&set_type, mask).unwrap()]),
            Err(Error::FloatOutOfRange)
        );
        assert_eq!(
            program[3].evaluate(&[ScalarValue::set(&set_type, mask).unwrap()]),
            Ok(ScalarValue::bigint(i64::MAX))
        );
    }
}

#[test]
fn membership_and_case_convert_only_the_floating_comparison_pairs() {
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::Input(crate::InputSlot(1)),
        Node::Input(crate::InputSlot(2)),
        signed(1),
        signed(2),
        signed(0),
        Node::In {
            input: 0,
            members: vec![1, 2],
            collation: None,
            operator: Comparison::Eq,
            all: false,
            fixed_scales: Vec::new(),
        },
        Node::Case {
            selector: Some(CaseSelector { input: 0, collation: None }),
            arms: vec![(1, 3), (2, 4)],
            otherwise: Some(5),
            text_type: None,
            fixed_scales: Vec::new(),
        },
    ]).unwrap();
    let mut values = [
        ScalarValue::bigint(9_007_199_254_740_993),
        ScalarValue::double(0.0),
        ScalarValue::bigint(9_007_199_254_740_992),
    ];
    assert_eq!(program[6].evaluate(&values), Ok(ScalarValue::bigint(0)));
    assert_eq!(program[7].evaluate(&values), Ok(ScalarValue::bigint(0)));

    values[1] = ScalarValue::double(9_007_199_254_740_992.0);
    assert_eq!(program[6].evaluate(&values), Ok(ScalarValue::bigint(1)));
    assert_eq!(program[7].evaluate(&values), Ok(ScalarValue::bigint(1)));
}

#[test]
fn varchar_assignment_measures_characters_and_retains_target_collation() {
    let target = LogicalType::varchar(2, TextCollation::C);
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &target, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &target, OverflowPolicy::Clamp).unwrap(),
    ])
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
    let target = LogicalType::text(types::LogicalTypeId::TinyText, text).unwrap();
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &target, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &target, OverflowPolicy::Clamp).unwrap(),
    ])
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
    let target = LogicalType::blob(types::LogicalTypeId::TinyBlob).unwrap();
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &target, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &target, OverflowPolicy::Clamp).unwrap(),
    ]).unwrap();
    let mut bytes = vec![0; 254];
    bytes.extend([0xc3, 0xff]);
    let input = ScalarValue::binary(Arc::from(bytes.as_slice()));
    assert_eq!(program[1].evaluate(std::slice::from_ref(&input)), Err(Error::ValueTooLong));
    assert_eq!(program[2].evaluate(&[input]), Ok(ScalarValue::binary(Arc::from(&bytes[..255]))));
    assert_eq!(program[1].evaluate(&[ScalarValue::NULL]), Ok(ScalarValue::NULL));
}

#[test]
fn json_assignment_keeps_the_document_and_sql_null_distinct() {
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &LogicalType::JSON, OverflowPolicy::Error).unwrap(),
        Node::IsNull(1),
    ]).unwrap();
    let json_null = ScalarValue::json(Arc::from([0, 0]));
    let input = std::slice::from_ref(&json_null);
    assert_eq!(program[1].evaluate(input), Ok(json_null.clone()));
    assert_eq!(program[2].evaluate(input), Ok(ScalarValue::bigint(0)));
    assert_eq!(program[2].evaluate(&[ScalarValue::NULL]), Ok(ScalarValue::bigint(1)));
    assert_eq!(program[1].evaluate(&[ScalarValue::bigint(0)]), Err(Error::TypeMismatch));
}

#[test]
fn geometry_assignment_preserves_srid_and_wkb() {
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &LogicalType::GEOMETRY, OverflowPolicy::Error).unwrap(),
    ]).unwrap();
    let mut bytes = 4326_u32.to_le_bytes().to_vec();
    bytes.extend([1, 1, 0, 0, 0]);
    bytes.extend(1_f64.to_le_bytes());
    bytes.extend(2_f64.to_le_bytes());
    let bytes = Arc::<[u8]>::from(bytes);
    let shape = ScalarValue::geometry(bytes.clone());
    assert_eq!(program[1].evaluate(std::slice::from_ref(&shape)), Ok(shape.clone()));
    assert_eq!(program[1].evaluate(&[ScalarValue::NULL]), Ok(ScalarValue::NULL));
    assert_eq!(program[1].evaluate(&[ScalarValue::binary(bytes)]), Err(Error::TypeMismatch));
}

#[test]
fn varbinary_assignment_counts_raw_bytes_and_keeps_spaces_significant() {
    let target = LogicalType::varbinary(2);
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &target, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &target, OverflowPolicy::Clamp).unwrap(),
    ])
    .unwrap();
    let source = ScalarValue::binary(Arc::from("😀".as_bytes()));
    assert_eq!(program[1].evaluate(&[source.clone()]), Err(Error::ValueTooLong));
    assert_eq!(program[2].evaluate(&[source]), Ok(ScalarValue::binary(Arc::from(&[0xf0, 0x9f][..]))));
    assert_eq!(
        program[1].evaluate(&[ScalarValue::binary(Arc::from(&b"a  "[..]))]),
        Err(Error::ValueTooLong),
    );
    assert_eq!(program[1].evaluate(&[ScalarValue::NULL]), Ok(ScalarValue::NULL));
}

#[test]
fn fixed_character_assignment_measures_characters_and_pads_only_in_pad_mode() {
    let target = LogicalType::char(2, TextCollation::C);
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &target, OverflowPolicy::Error).unwrap(),
        Node::AssignCharacter {
            input: 0,
            target: target.clone(),
            overflow: OverflowPolicy::Error,
            assignment: CharacterAssignment::Fixed { pad: true },
        },
    ])
    .unwrap();
    let value =
        |source: &str| ScalarValue::text(Arc::from(source.as_bytes()), target.collation().unwrap()).unwrap();
    assert_eq!(
        program[1].evaluate(&[value("中")]),
        Ok(value("中").with_type(&target).unwrap())
    );
    assert_eq!(
        program[2].evaluate(&[value("中")]),
        Ok(value("中 ").with_type(&target).unwrap())
    );
    assert_eq!(
        program[1].evaluate(&[value("a  ")]),
        Ok(value("a").with_type(&target).unwrap())
    );
    assert_eq!(
        program[2].evaluate(&[value("a  ")]),
        Ok(value("a ").with_type(&target).unwrap())
    );
    assert_eq!(
        program[1].evaluate(&[value("中😀a")]),
        Err(Error::ValueTooLong)
    );
    assert_eq!(
        program[2].evaluate(&[ScalarValue::NULL]),
        Ok(ScalarValue::NULL)
    );
}

mod rows {
    use super::{prepare_expressions, Node};
    use std::cell::Cell;

    use crate::{BinaryOp};

    use crate::{ColumnDesc, Row, RowAccess, RowLayout, LogicalType, ScalarValue, ScalarValueView};
    use values::Error;

    struct BorrowedRow<'row> {
        row: &'row Row,
        reads: &'row Cell<[usize; 2]>,
    }

    impl RowAccess for BorrowedRow<'_> {
        fn column_count(&self) -> usize {
            self.row.column_count()
        }

        fn value(&self, slot: usize) -> Result<ScalarValueView<'_>, Error> {
            let mut reads = self.reads.get();
            *reads.get_mut(slot).ok_or(Error::MissingInput)? += 1;
            self.reads.set(reads);
            self.row.value(slot)
        }
    }

    #[test]
    fn bound_input_reads_only_referenced_slots() {
        let layout = RowLayout::new(vec![
            ColumnDesc {
                logical_type: LogicalType::I16,
                nullable: true,
            },
            ColumnDesc {
                logical_type: LogicalType::varbinary(32768),
                nullable: true,
            },
        ]);
        let payload = vec![b'x'; 32768];
        let mut row = Row::new(
            &layout,
            vec![ScalarValue::bigint(7), ScalarValue::binary(payload.into())],
        )
        .unwrap();
        let expr = prepare_expressions(vec![
            Node::Input(crate::InputSlot(0)),
            Node::Constant(ScalarValue::bigint(1)),
            Node::Binary(BinaryOp::AddSigned, 0, 1),
            Node::Input(crate::InputSlot(1)),
        ])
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

        row.set(0, ScalarValue::NULL).unwrap();
        assert_eq!(expr[2].evaluate_row(&row), Ok(ScalarValue::NULL));
        assert_eq!(row.value(2), Err(Error::MissingInput));
        assert!(matches!(
            Row::new(&layout, vec![ScalarValue::NULL]),
            Err(Error::InvalidRow)
        ));
    }
}

#[test]
fn set_labels_fit_the_mask_without_aliasing() {
    let labels = |n| {
        (1..=n)
            .map(|i| Arc::<[u8]>::from(format!("l{i}").into_bytes()))
            .collect()
    };
    let domain = |n| LogicalType::set(labels(n), TextCollation::DEFAULT);
    let parse = |t: &LogicalType, s: &[u8]| {
        let value = ScalarValue::text(s.into(), TextCollation::DEFAULT).unwrap();
        crate::enumset::cast(t, value.view(), OverflowPolicy::Error).unwrap()
    };
    assert!(domain(0).is_none());
    for (count, label, bit) in [(1, b"l1".as_slice(), 1), (64, b"l64", 1_u64 << 63)] {
        let target = domain(count).unwrap();
        assert_eq!(
            parse(&target, label),
            ScalarValue::set(&target, bit).unwrap()
        );
    }
    assert!(domain(65).is_none());
    assert!(LogicalType::enumeration(labels(65), TextCollation::DEFAULT).is_some());
}

#[test]
fn enum_cast_resolves_the_source_label_in_the_target_domain() {
    let labels = |a: &[u8], b: &[u8]| {
        LogicalType::enumeration(vec![a.into(), b.into()], TextCollation::DEFAULT).unwrap()
    };
    let source = labels(b"z", b"a");
    let target = labels(b"a", b"z");
    for (input, expected) in [(0, 0), (1, 2), (2, 1)] {
        let value = ScalarValue::enumeration(&source, input).unwrap();
        let converted = crate::enumset::cast(&target, value.view(), OverflowPolicy::Error).unwrap();
        assert_eq!(
            converted,
            ScalarValue::enumeration(&target, expected).unwrap()
        );
    }
}

#[test]
fn assignment_modes_never_enable_invalid_dates_or_truncate_pg_midpoints() {
    let target = LogicalType::datetime(3).unwrap();
    for strict in [false, true] {
        let context = EvalContext {
            assignment_mode: AssignmentMode { strict, truncate_fraction: true },
            ..Default::default()
        };
        let assign = |bytes: &[u8]| {
            let input = ScalarValue::binary(bytes.into());
            assignment::assign_temporal(input.view(), &target, context)
        };
        assert_eq!(assign(b"0000-00-00"), Err(Error::TemporalOutOfRange));
        assert_eq!(assign(b"2026-02-30"), Err(Error::TemporalOutOfRange));
        assert_eq!(assign(b"oops"), Err(Error::InvalidTemporal));
        assert_eq!(
            assign(b"1999-12-31 23:59:59.999500"),
            ScalarValue::temporal_at(Temporal::datetime(-1000).unwrap(), 3).map_err(Error::from)
        );
    }
}

#[test]
fn invalid_binary_text_conversion_is_strict_unless_explicit() {
    let src = ScalarValue::binary(Arc::from([b'A', 0xf0, 0x90]));
    let program = prepare_expressions(vec![
        Node::Constant(src),
        Node::ToText { input: 0, target: TextCollation::C },
        Node::ConvertCharset { input: 0, target: TextCollation::C },
    ]).unwrap();
    assert_eq!(program[1].evaluate(&[]), Err(Error::TypeMismatch));
    assert_eq!(program[2].evaluate(&[]), Ok(ScalarValue::NULL));
}

#[test]
fn selector_and_range_follow_the_same_char_padding_rule() {
    let rule = TextCollation::C;
    let fixed = LogicalType::char(3, rule);
    let text = |s: &str| Node::Constant(ScalarValue::from_bytes(&fixed, s.as_bytes()).unwrap());
    let program = prepare_expressions(vec![
        text("a"), text("a  "), signed(8),
        Node::Case {
            selector: Some(CaseSelector { input: 0, collation: Some(rule) }),
            arms: vec![(1, 2)], otherwise: None, text_type: None, fixed_scales: vec![],
        },
        Node::Between {
            operators: [Comparison::Ge, Comparison::Le],
            input: 0, lower: 1, upper: 1, collations: [Some(rule); 2], fixed_scales: [None; 2], negated: false,
        },
    ]).unwrap();
    assert_eq!(program[3].evaluate(&[]), Ok(ScalarValue::bigint(8)));
    assert_eq!(program[4].evaluate(&[]), Ok(ScalarValue::bigint(1)));
}

#[test]
fn character_count_checks_cancellation_after_retrieving_the_operand() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    let cancelled = AtomicBool::new(false);
    let control = ExecControl::new(Instant::now() + Duration::from_secs(5), false, Some(&cancelled));
    let expr = PhysicalExpr::try_new(PhysicalExprKind::CharacterLength(
        PhysicalExpr::input(InputSlot(0)),
    )).unwrap();
    let text = ScalarValue::text("😀".repeat(4096).into_bytes().into(), TextCollation::C).unwrap();
    let result = expr.evaluate_with_input(|_| {
        cancelled.store(true, Ordering::Release);
        Ok(text.clone())
    }, &[], EvalContext { control, ..EvalContext::default() });
    assert_eq!(result, Err(Error::Interrupted(ExecutionInterruption::Cancelled)));
}
