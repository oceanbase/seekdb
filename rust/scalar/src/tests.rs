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
        collation: None, fixed_scales: Vec::new(), negated: false,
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
                return Ok(TypedValue::bigint(1));
            }
            reads.set(reads.get() + 1);
            if reads.get() == 12 {
                signal.store(true, Ordering::Release);
            }
            Ok(TypedValue::bigint(2))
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
    Node::Constant(TypedValue::bigint(value))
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
        absolute(TypedValue::bigint(-3), LogicalType::I32),
        Ok(TypedValue::bigint(3))
    );
    assert_eq!(
        absolute(TypedValue::unsigned(u64::MAX), LogicalType::U64),
        Ok(TypedValue::unsigned(u64::MAX))
    );
    assert_eq!(
        absolute(TypedValue::bigint(-3), time),
        Err(Error::TypeMismatch)
    );
    assert_eq!(
        absolute(TypedValue::unsigned(1), bit),
        Err(Error::TypeMismatch)
    );
    for precision in [9, 18, 38, 65] {
        let decimal = LogicalType::decimal(precision, 2).unwrap();
        let target = decimal.clone();
        let kind = Node::assignment(0, &target, OverflowPolicy::Error).unwrap();
        assert!(matches!(kind, Node::AssignDecimal { target, .. } if target == decimal));
        assert_eq!(
            absolute(TypedValue::bigint(-3), target.clone()),
            Err(Error::TypeMismatch)
        );
        let input = TypedValue::decimal(Decimal::from_sql_text(b"-3.25").unwrap()).unwrap();
        let expected =
            TypedValue::decimal_with_type(&target, Decimal::from_sql_text(b"3.25").unwrap())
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
        assign(TypedValue::temporal(Temporal::Time(123_600)), time),
        Ok(TypedValue::temporal_at(Temporal::Time(124_000), 3).unwrap())
    );
    assert_eq!(
        assign(
            TypedValue::temporal(Temporal::Year(2026)),
            LogicalType::YEAR
        ),
        Ok(TypedValue::temporal(Temporal::Year(2026)))
    );
    let bit = LogicalType::bit(2).unwrap();
    assert_eq!(
        assign(TypedValue::unsigned(4), bit),
        Err(Error::ValueTooLong)
    );
    for kind in [
        sql_types::LogicalTypeId::Enum,
        sql_types::LogicalTypeId::Set,
    ] {
        let domain = (if kind == sql_types::LogicalTypeId::Enum {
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
        program[2].evaluate(&[TypedValue::bigint(-1), TypedValue::unsigned(4)]),
        Ok(TypedValue::unsigned(0)),
    );
    assert_eq!(
        program[2].evaluate(&[TypedValue::bigint(-11), TypedValue::unsigned(4)]),
        Err(Error::MixedIntegerOverflow {
            operation: IntegerOperation::Div,
            signed: -11,
            unsigned: 4,
            signed_left: true,
        }),
    );
    assert_eq!(
        program[2].evaluate(&[TypedValue::unsigned(1), TypedValue::bigint(0)]),
        Err(Error::DivisionByZero),
    );
    assert_eq!(
        program[3].evaluate(&[TypedValue::bigint(i64::MIN), TypedValue::unsigned(u64::MAX)]),
        Ok(TypedValue::bigint(i64::MIN)),
    );
    assert_eq!(
        program[4].evaluate(&[TypedValue::unsigned(11), TypedValue::bigint(i64::MIN)]),
        Ok(TypedValue::unsigned(11)),
    );
    assert_eq!(
        program[5].evaluate(&[TypedValue::unsigned(u64::MAX - 1), TypedValue::unsigned(u64::MAX)]),
        Ok(TypedValue::bigint(-1)),
    );
}

#[test]
fn unicode_collation_expands_weights_and_applies_sql_space_padding() {
    let collation = TextCollation::Utf8mb4UnicodeCi;
    for (left, right, expected) in [
        ("Straße", "strasse", Ordering::Equal),
        ("e\u{301}", "é", Ordering::Equal),
        ("a ", "a", Ordering::Equal),
        ("a-", "a", Ordering::Greater),
        ("㐀", "一", Ordering::Greater),
        ("一", "二", Ordering::Less),
        ("😀", "🚀", Ordering::Equal),
        ("", "\0", Ordering::Equal),
    ] {
        assert_eq!(collation.compare(left.as_bytes(), right.as_bytes()), expected);
    }
    assert_eq!(collation.compare_no_pad(b"a ", b"a"), Ordering::Greater);
}

#[test]
fn enum_and_set_casts_resolve_labels_and_numeric_fallback() {
    let text_type = TextCollation::Utf8mb4GeneralCi;
    let definition = |kind, labels: &[&[u8]]| {
        (if kind == sql_types::LogicalTypeId::Enum {
            LogicalType::enumeration
        } else {
            LogicalType::set
        })(
            labels.iter().map(|&bytes| Arc::from(bytes)).collect(),
            TextCollation::Utf8mb4GeneralCi,
        )
        .unwrap()
    };
    let enumeration = definition(sql_types::LogicalTypeId::Enum, &[b"z", b"a", b"3", b""]);
    let set = definition(sql_types::LogicalTypeId::Set, &[b"z", b"a", b"b", b""]);
    let enum_type = enumeration.clone();
    let set_type = set.clone();
    let varchar = LogicalType::varchar(32, text_type);
    let text = |bytes| ScalarView::try_bytes(&varchar, bytes).unwrap();
    for (input, expected) in [
        (&b"Z  "[..], TypedValue::enumeration(&enum_type, 1).unwrap()),
        (&b"2"[..], TypedValue::enumeration(&enum_type, 2).unwrap()),
        (&b""[..], TypedValue::enumeration(&enum_type, 4).unwrap()),
    ] {
        assert_eq!(
            crate::enumset::cast(&enum_type, text(input), OverflowPolicy::Error),
            Ok(expected)
        );
    }
    assert_eq!(
        crate::enumset::cast(&enum_type, text(b"-0"), OverflowPolicy::Error),
        Err(Error::DataTruncated)
    );
    assert_eq!(
        crate::enumset::cast(&set_type, text(b"a,z,invalid"), OverflowPolicy::Clamp),
        Ok(TypedValue::set(&set_type, 3).unwrap())
    );
    assert_eq!(
        crate::enumset::cast(&set_type, text(b"a,z,invalid"), OverflowPolicy::Error),
        Err(Error::DataTruncated)
    );
    assert_eq!(
        crate::enumset::cast(&set_type, text(b"a ,z"), OverflowPolicy::Clamp),
        Ok(TypedValue::set(&set_type, 1).unwrap())
    );
    assert_eq!(
        crate::enumset::cast(&set_type, text(b"9"), OverflowPolicy::Error),
        Ok(TypedValue::set(&set_type, 9).unwrap())
    );
    assert_eq!(
        crate::enumset::to_text(
            &set,
            TypedValue::set(&set_type, 9).unwrap().view(),
            text_type
        ),
        Ok(TypedValue::text(Arc::from(&b"z,"[..]), text_type))
    );
}

#[test]
fn logical_nodes_preserve_nulls_and_short_circuit() {
    let program = prepare_expressions(vec![
        Node::Constant(TypedValue::NULL),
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
        (4, Ok(TypedValue::bigint(0))),
        (5, Ok(TypedValue::bigint(1))),
        (6, Ok(TypedValue::NULL)),
        (7, Ok(TypedValue::NULL)),
        (8, Err(Error::DivisionByZero)),
        (9, Ok(TypedValue::NULL)),
        (10, Ok(TypedValue::bigint(1))),
        (11, Ok(TypedValue::bigint(0))),
        (12, Ok(TypedValue::bigint(1))),
    ] {
        assert_eq!(program[root].evaluate(&[]), expected, "root {root}");
    }
}

#[test]
fn text_nodes_keep_bytes_and_apply_their_null_evaluation_rules() {
    let text_type = TextCollation::Utf8mb4GeneralCi;
    let program = prepare_expressions(vec![
        Node::Constant(TypedValue::NULL),
        Node::Constant(TypedValue::text(Arc::from("首".as_bytes()), text_type)),
        signed(-42),
        Node::ToUtf8Text { input: 2, target: text_type },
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
    assert_eq!(program[5].evaluate(&[]), Ok(TypedValue::bigint(6)));
    assert_eq!(
        program[8].evaluate(&[]),
        Ok(TypedValue::text(Arc::from("首".as_bytes()), text_type)),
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
        program[4].evaluate(&[TypedValue::bigint(7)]),
        Ok(TypedValue::bigint(6))
    );
    assert_eq!(program[4].evaluate(&[TypedValue::NULL]), Ok(TypedValue::NULL));
    assert_eq!(
        program[4].evaluate(&[TypedValue::bigint(i64::MIN)]),
        Err(Error::Overflow {
            operation: IntegerOperation::Add,
            left: i64::MIN,
            right: -1
        })
    );
    assert_eq!(program[5].evaluate(&[]), Ok(TypedValue::NULL));
    assert_eq!(
        program[6].evaluate(&[]),
        Err(Error::Overflow {
            operation: IntegerOperation::Div,
            left: i64::MIN,
            right: -1
        })
    );
    assert_eq!(program[7].evaluate(&[]), Ok(TypedValue::bigint(0)));
    assert_eq!(program[8].evaluate(&[]), Err(Error::DivisionByZero));
}

#[test]
fn resolved_comparisons_keep_integer_precision_and_binary_bytes() {
    assert_eq!(
        TypedValue::bit_value(9, 0x101)
            .unwrap()
            .view()
            .compare(TypedValue::bit_value(9, 1).unwrap().view()),
        Ok(Ordering::Greater)
    );
    let program = prepare_expressions(vec![
        signed(-1),
        signed(i64::MAX),
        Node::Constant(TypedValue::unsigned(u64::MAX)),
        Node::Constant(TypedValue::unsigned(i64::MAX as u64)),
        Node::Input(crate::InputSlot(0)),
        Node::Input(crate::InputSlot(1)),
        Node::Binary(BinaryOp::Compare(Comparison::Lt), 0, 2),
        Node::Binary(BinaryOp::Compare(Comparison::Eq), 1, 3),
        Node::Binary(BinaryOp::Compare(Comparison::Lt), 4, 5),
    ])
    .unwrap();
    let bytes = [
        TypedValue::binary(Arc::from([0, 255])),
        TypedValue::binary(Arc::from([1, 0])),
    ];

    assert_eq!(program[6].evaluate(&[]), Ok(TypedValue::bigint(1)));
    assert_eq!(program[7].evaluate(&[]), Ok(TypedValue::bigint(1)));
    assert_eq!(program[8].evaluate(&bytes), Ok(TypedValue::bigint(1)));
}

#[test]
fn physical_expressions_limit_depth_and_evaluation_work() {
    let mut root = PhysicalExpr::constant(TypedValue::bigint(0));
    for _ in 1..MAX_DEPTH {
        root = PhysicalExpr::try_new(PhysicalExprKind::Not(root)).unwrap();
    }
    assert!(matches!(
        PhysicalExpr::try_new(PhysicalExprKind::Not(root)),
        Err(Error::ProgramLimit)
    ));

    let mut shared = PhysicalExpr::constant(TypedValue::bigint(1));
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
            TypedValue::decimal(left).unwrap(),
            TypedValue::unsigned(u64::MAX)
        ]),
        Ok(TypedValue::decimal_with_type(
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
    let value = |text: &[u8]| TypedValue::decimal(Decimal::from_sql_text(text).unwrap()).unwrap();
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
        program[2].evaluate(&[value(b"1.00"), TypedValue::bigint(0)]),
        Ok(TypedValue::NULL)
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
        Node::Constant(TypedValue::decimal(sum.clone()).unwrap()),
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
        TypedValue::decimal(left).unwrap(),
        TypedValue::decimal(addend).unwrap(),
    ];

    assert_eq!(
        program[3].evaluate(&inputs),
        Ok(TypedValue::decimal_with_type(&wide, sum).unwrap())
    );
    assert_eq!(program[4].evaluate(&inputs), Ok(TypedValue::bigint(1)));

    let one = Decimal::parse_literal(b"1.00", &wide).unwrap();
    let negative_two =
        Decimal::parse_literal(b"-2.0", &LogicalType::decimal(65, 1).unwrap()).unwrap();
    assert_eq!(
        program[5].evaluate(&[
            TypedValue::decimal(one).unwrap(),
            TypedValue::decimal(negative_two).unwrap()
        ]),
        Ok(
            TypedValue::decimal_with_type(&unit, Decimal::parse_literal(b"-1", &unit).unwrap())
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
        Err(sql_types::DecimalDeclarationError::ScaleTooLarge)
    );
}

#[test]
fn signed_casts_use_the_resolved_width_and_overflow_policy() {
    let width = sql_types::LogicalTypeId::I8;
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
        program[1].evaluate(&[TypedValue::bigint(127)]),
        Ok(TypedValue::bigint(127))
    );
    assert_eq!(
        program[1].evaluate(&[TypedValue::bigint(128)]),
        Err(Error::SignedOutOfRange { width, value: 128 })
    );
    assert_eq!(
        program[2].evaluate(&[TypedValue::bigint(128)]),
        Ok(TypedValue::bigint(127))
    );
    assert_eq!(
        program[2].evaluate(&[TypedValue::bigint(-129)]),
        Ok(TypedValue::bigint(-128))
    );
    assert_eq!(program[2].evaluate(&[TypedValue::NULL]), Ok(TypedValue::NULL));
}

#[test]
fn unsigned_casts_use_the_resolved_width_and_preserve_u64_values() {
    let width = sql_types::LogicalTypeId::U24;
    let narrow = width;
    let full_range = TypedValue::unsigned(u64::MAX);
    assert_eq!(
        cast_integer(narrow, &full_range, OverflowPolicy::Error),
        Err(Error::UnsignedOutOfRange { width, value: u64::MAX })
    );
    assert_eq!(
        cast_integer(narrow, &full_range, OverflowPolicy::Clamp),
        Ok(TypedValue::unsigned(16_777_215))
    );
    assert_eq!(
        cast_integer(
            sql_types::LogicalTypeId::U64,
            &full_range,
            OverflowPolicy::Error
        ),
        Ok(full_range)
    );
}

#[test]
fn exact_numeric_casts_round_before_checking_width_and_preserve_unsigned_magnitude() {
    let signed = sql_types::LogicalTypeId::I8;
    let unsigned = sql_types::LogicalTypeId::U64;
    let decimal =
        |text: &str| TypedValue::decimal(Decimal::from_sql_text(text.as_bytes()).unwrap()).unwrap();
    let strict = OverflowPolicy::Error;
    let loose = OverflowPolicy::Clamp;

    assert_eq!(
        cast_integer(signed, &decimal("-2.5"), strict),
        Ok(TypedValue::bigint(-3))
    );
    assert_eq!(
        cast_integer(signed, &decimal("127.49"), strict),
        Ok(TypedValue::bigint(127))
    );
    assert_eq!(
        cast_integer(signed, &decimal("127.5"), strict),
        Err(Error::SignedOutOfRange {
            width: sql_types::LogicalTypeId::I8,
            value: 128
        }),
    );
    assert_eq!(
        cast_integer(unsigned, &decimal("-0.4"), strict),
        Err(Error::IntegerDomainOutOfRange)
    );
    assert_eq!(
        cast_integer(unsigned, &decimal("-0.4"), loose),
        Ok(TypedValue::unsigned(0))
    );
    assert_eq!(
        cast_integer(unsigned, &TypedValue::bigint(-1), strict),
        Err(Error::IntegerDomainOutOfRange)
    );
    assert_eq!(
        cast_integer(signed, &TypedValue::unsigned(200), loose),
        Ok(TypedValue::bigint(127))
    );
    assert_eq!(
        cast_integer(unsigned, &decimal("18446744073709551615.49"), strict),
        Ok(TypedValue::unsigned(u64::MAX)),
    );
    assert_eq!(
        cast_integer(unsigned, &decimal("18446744073709551615.5"), strict),
        Err(Error::IntegerDomainOutOfRange),
    );
    assert_eq!(
        cast_integer(unsigned, &decimal("9999999999999999999999999999999999999999"), loose),
        Ok(TypedValue::unsigned(u64::MAX)),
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
        cast_bit(full, &TypedValue::bigint(-1), strict),
        Ok(TypedValue::bit_value(full, u64::MAX).unwrap())
    );
    assert_eq!(
        cast_bit(narrow, &TypedValue::bigint(-1), strict),
        Err(Error::ValueTooLong)
    );
    assert_eq!(
        cast_bit(narrow, &TypedValue::bigint(-1), loose),
        Ok(TypedValue::bit_value(narrow, 511).unwrap())
    );
    assert_eq!(
        cast_bit(default_width, &TypedValue::unsigned(2), strict),
        Err(Error::ValueTooLong)
    );
    assert_eq!(
        cast_bit(narrow, &TypedValue::binary(Arc::from([1, 1])), strict),
        Ok(TypedValue::bit_value(narrow, 257).unwrap())
    );
    assert_eq!(
        cast_integer(
            sql_types::LogicalTypeId::I64,
            &TypedValue::bit_value(full, u64::MAX).unwrap(),
            strict
        ),
        Ok(TypedValue::bigint(-1)),
    );
}

#[test]
fn bit_division_retains_the_out_of_range_condition_for_negative_quotients() {
    let operation = BinaryOp::BitDivision(DivisionByZero::Null);
    assert_eq!(
        operation.apply(&TypedValue::unsigned(257), &TypedValue::bigint(-2)),
        Err(Error::BitDivisionOutOfRange),
    );
    assert_eq!(
        operation.apply(&TypedValue::bigint(-1), &TypedValue::unsigned(2)),
        Ok(TypedValue::unsigned(0)),
    );
    assert_eq!(operation.apply(&TypedValue::unsigned(1), &TypedValue::bigint(0)), Ok(TypedValue::NULL));
}

#[test]
fn utf8_binary_collation_orders_utf8_bytes_and_compares_missing_bytes_as_spaces() {
    use crate::TextCollation::Utf8mb4Bin;
    use std::cmp::Ordering::{Equal, Greater, Less};

    assert_eq!(Utf8mb4Bin.compare(b"abc ", b"abc"), Equal);
    assert_eq!(Utf8mb4Bin.compare_no_pad(b"abc ", b"abc"), Greater);
    assert_eq!(Utf8mb4Bin.compare(b"abc\0", b"abc"), Less);
    assert_eq!(Utf8mb4Bin.compare(b"abc", b"abc \0"), Greater);
    assert_eq!(Utf8mb4Bin.compare(b"A", b"a"), Less);
    assert_eq!(Utf8mb4Bin.compare("é".as_bytes(), "海".as_bytes()), Less);
    assert_eq!(Utf8mb4Bin.compare("海x".as_bytes(), "海".as_bytes()), Greater);
}

#[test]
fn utf8_general_collation_uses_seekdb_weights_for_case_and_accents() {
    use crate::TextCollation::Utf8mb4GeneralCi;
    use std::cmp::Ordering::{Equal, Greater, Less};

    assert_eq!(Utf8mb4GeneralCi.compare("café ".as_bytes(), b"CAFE"), Equal);
    assert_eq!(Utf8mb4GeneralCi.compare_no_pad("café ".as_bytes(), b"CAFE"), Greater);
    assert_eq!(Utf8mb4GeneralCi.compare("Å".as_bytes(), b"a"), Equal);
    assert_eq!(Utf8mb4GeneralCi.compare("海".as_bytes(), "你".as_bytes()), Greater);
    assert_eq!(Utf8mb4GeneralCi.compare("😀".as_bytes(), "𠮷".as_bytes()), Equal);
    assert_eq!(Utf8mb4GeneralCi.compare(b"A\0", b"a"), Less);
    assert_eq!(Utf8mb4GeneralCi.compare(b"A\xff", b"a\xfe"), Greater);
}

#[test]
fn decimal_sql_text_keeps_exact_digits_separate_from_display_scale() {
    let value = Decimal::from_sql_text(b"-0.00031")
        .unwrap()
        .with_display(DecimalDisplay::FixedScale(0));
    assert_eq!(value.to_sql_text(), "-0.00031");
    assert_eq!(value.display(), DecimalDisplay::FixedScale(0));
    assert_eq!(value.compare(&Decimal::from_sql_text(b"-0.000310").unwrap()), Ordering::Equal);
    assert_eq!(Decimal::from_sql_text(b"0.00").unwrap().to_sql_text(), "0.00");
}

#[test]
fn fixed_real_assignment_uses_the_target_width_and_rounds_midpoints_to_even() {
    let target = LogicalType::declare_floating(sql_types::LogicalTypeId::F32, 5, Some(2)).unwrap();
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &target, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &target, OverflowPolicy::Clamp).unwrap(),
    ])
    .unwrap();
    assert_eq!(
        program[1].evaluate(&[TypedValue::double(1.125)]),
        Ok(TypedValue::float(1.12).with_type(&target).unwrap())
    );
    assert_eq!(
        program[1].evaluate(&[TypedValue::double(999.990001)]),
        Ok(TypedValue::float(999.99).with_type(&target).unwrap())
    );
    assert_eq!(
        program[1].evaluate(&[TypedValue::double(1000.0)]),
        Err(Error::FloatOutOfRange)
    );
    assert_eq!(
        program[2].evaluate(&[TypedValue::double(-1000.0)]),
        Ok(TypedValue::float(-999.99).with_type(&target).unwrap())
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
    assert_eq!(program[1].evaluate(&[TypedValue::double(-1.5)]), Ok(TypedValue::bigint(-2)));
    assert_eq!(program[1].evaluate(&[TypedValue::float(2.5)]), Ok(TypedValue::bigint(2)));
    assert_eq!(program[2].evaluate(&[TypedValue::double(-0.5)]), Ok(TypedValue::unsigned(0)));
    assert_eq!(program[2].evaluate(&[TypedValue::double(-0.500_000_000_000_000_1)]), Err(Error::FloatOutOfRange));
    assert_eq!(program[1].evaluate(&[TypedValue::double(9_223_372_036_854_775_808.0)]), Ok(TypedValue::bigint(i64::MAX)));
    assert_eq!(program[2].evaluate(&[TypedValue::double(18_446_744_073_709_551_616.0)]), Err(Error::FloatOutOfRange));
    assert_eq!(program[3].evaluate(&[TypedValue::double(127.5)]), Ok(TypedValue::bigint(127)));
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
        (TypedValue::NULL, TypedValue::NULL),
        (
            TypedValue::set(&set_type, high - 1024).unwrap(),
            TypedValue::bigint(i64::MAX - 1023),
        ),
        (
            TypedValue::set(&set_type, high - 1).unwrap(),
            TypedValue::bigint(i64::MAX),
        ),
        (
            TypedValue::set(&set_type, high).unwrap(),
            TypedValue::bigint(i64::MAX),
        ),
        (
            TypedValue::set(&set_type, high + 1).unwrap(),
            TypedValue::bigint(i64::MAX),
        ),
    ] {
        assert_eq!(program[2].evaluate(&[input]), Ok(expected));
    }
    for mask in [high + 4096, u64::MAX] {
        assert_eq!(
            program[2].evaluate(&[TypedValue::set(&set_type, mask).unwrap()]),
            Err(Error::FloatOutOfRange)
        );
        assert_eq!(
            program[3].evaluate(&[TypedValue::set(&set_type, mask).unwrap()]),
            Ok(TypedValue::bigint(i64::MAX))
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
            negated: false,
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
        TypedValue::bigint(9_007_199_254_740_993),
        TypedValue::double(0.0),
        TypedValue::bigint(9_007_199_254_740_992),
    ];
    assert_eq!(program[6].evaluate(&values), Ok(TypedValue::bigint(0)));
    assert_eq!(program[7].evaluate(&values), Ok(TypedValue::bigint(0)));

    values[1] = TypedValue::double(9_007_199_254_740_992.0);
    assert_eq!(program[6].evaluate(&values), Ok(TypedValue::bigint(1)));
    assert_eq!(program[7].evaluate(&values), Ok(TypedValue::bigint(1)));
}

#[test]
fn varchar_assignment_measures_characters_and_retains_target_collation() {
    let target = LogicalType::varchar(2, TextCollation::Utf8mb4Bin);
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &target, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &target, OverflowPolicy::Clamp).unwrap(),
    ])
    .unwrap();
    let input =
        |text: &str| TypedValue::text(Arc::from(text.as_bytes()), TextCollation::Utf8mb4UnicodeCi);
    let narrowed = TypedValue::from_bytes(&target, "中😀".as_bytes()).unwrap();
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
        program[1].evaluate(&[TypedValue::NULL]),
        Ok(TypedValue::NULL)
    );
}

#[test]
fn text_assignment_measures_bytes_and_truncates_at_a_character_boundary() {
    let text = TextCollation::Utf8mb4Bin;
    let target = LogicalType::text(sql_types::LogicalTypeId::TinyText, text).unwrap();
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &target, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &target, OverflowPolicy::Clamp).unwrap(),
    ])
    .unwrap();
    let prefix = "x".repeat(254);
    let input = TypedValue::text(Arc::from(format!("{prefix}é").into_bytes()), text);
    assert_eq!(
        program[1].evaluate(std::slice::from_ref(&input)),
        Err(Error::ValueTooLong)
    );
    assert_eq!(
        program[2].evaluate(&[input]),
        Ok(TypedValue::from_bytes(&target, prefix.as_bytes()).unwrap())
    );
    let at_limit = "x".repeat(255);
    let extra_space = TypedValue::text(Arc::from(format!("{at_limit} ").into_bytes()), text);
    assert_eq!(
        program[1].evaluate(&[extra_space]),
        Ok(TypedValue::from_bytes(&target, at_limit.as_bytes()).unwrap()),
    );
    assert_eq!(program[1].evaluate(&[TypedValue::NULL]), Ok(TypedValue::NULL));
}

#[test]
fn blob_assignment_preserves_raw_bytes_through_the_limit() {
    let target = LogicalType::blob(sql_types::LogicalTypeId::TinyBlob).unwrap();
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &target, OverflowPolicy::Error).unwrap(),
        Node::assignment(0, &target, OverflowPolicy::Clamp).unwrap(),
    ]).unwrap();
    let mut bytes = vec![0; 254];
    bytes.extend([0xc3, 0xff]);
    let input = TypedValue::binary(Arc::from(bytes.as_slice()));
    assert_eq!(program[1].evaluate(std::slice::from_ref(&input)), Err(Error::ValueTooLong));
    assert_eq!(program[2].evaluate(&[input]), Ok(TypedValue::binary(Arc::from(&bytes[..255]))));
    assert_eq!(program[1].evaluate(&[TypedValue::NULL]), Ok(TypedValue::NULL));
}

#[test]
fn json_assignment_keeps_the_document_and_sql_null_distinct() {
    let program = prepare_expressions(vec![
        Node::Input(crate::InputSlot(0)),
        Node::assignment(0, &LogicalType::JSON, OverflowPolicy::Error).unwrap(),
        Node::IsNull(1),
    ]).unwrap();
    let json_null = TypedValue::json(Arc::from([0, 0]));
    let input = std::slice::from_ref(&json_null);
    assert_eq!(program[1].evaluate(input), Ok(json_null.clone()));
    assert_eq!(program[2].evaluate(input), Ok(TypedValue::bigint(0)));
    assert_eq!(program[2].evaluate(&[TypedValue::NULL]), Ok(TypedValue::bigint(1)));
    assert_eq!(program[1].evaluate(&[TypedValue::bigint(0)]), Err(Error::TypeMismatch));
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
    let shape = TypedValue::geometry(bytes.clone());
    assert_eq!(program[1].evaluate(std::slice::from_ref(&shape)), Ok(shape.clone()));
    assert_eq!(program[1].evaluate(&[TypedValue::NULL]), Ok(TypedValue::NULL));
    assert_eq!(program[1].evaluate(&[TypedValue::binary(bytes)]), Err(Error::TypeMismatch));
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
    let source = TypedValue::binary(Arc::from("😀".as_bytes()));
    assert_eq!(program[1].evaluate(&[source.clone()]), Err(Error::ValueTooLong));
    assert_eq!(program[2].evaluate(&[source]), Ok(TypedValue::binary(Arc::from(&[0xf0, 0x9f][..]))));
    assert_eq!(
        program[1].evaluate(&[TypedValue::binary(Arc::from(&b"a  "[..]))]),
        Err(Error::ValueTooLong),
    );
    assert_eq!(program[1].evaluate(&[TypedValue::NULL]), Ok(TypedValue::NULL));
}

#[test]
fn fixed_character_assignment_measures_characters_and_pads_only_in_pad_mode() {
    let target = LogicalType::char(2, TextCollation::Utf8mb4UnicodeCi);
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
        |source: &str| TypedValue::text(Arc::from(source.as_bytes()), target.collation().unwrap());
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
        program[2].evaluate(&[TypedValue::NULL]),
        Ok(TypedValue::NULL)
    );
}

mod rows {
    use super::{prepare_expressions, Node};
    use std::cell::Cell;

    use crate::{BinaryOp};

    use crate::{ColumnDesc, Row, RowAccess, RowLayout, LogicalType, TypedValue, ScalarView};
    use row_data::Error;

    struct BorrowedRow<'row> {
        row: &'row Row,
        reads: &'row Cell<[usize; 2]>,
    }

    impl RowAccess for BorrowedRow<'_> {
        fn column_count(&self) -> usize {
            self.row.column_count()
        }

        fn value(&self, slot: usize) -> Result<ScalarView<'_>, Error> {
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
            vec![TypedValue::bigint(7), TypedValue::binary(payload.into())],
        )
        .unwrap();
        let expr = prepare_expressions(vec![
            Node::Input(crate::InputSlot(0)),
            Node::Constant(TypedValue::bigint(1)),
            Node::Binary(BinaryOp::AddSigned, 0, 1),
            Node::Input(crate::InputSlot(1)),
        ])
        .unwrap();
        let reads = Cell::new([0, 0]);
        let borrowed = BorrowedRow {
            row: &row,
            reads: &reads,
        };
        assert_eq!(expr[2].evaluate_row(&borrowed), Ok(TypedValue::bigint(8)));
        assert_eq!(reads.get(), [1, 0]);
        assert_eq!(expr[2].evaluate_row(&row), Ok(TypedValue::bigint(8)));
        assert_eq!(expr[3].evaluate_row(&borrowed), Ok(row.values()[1].clone()));
        assert_eq!(reads.get(), [1, 1]);

        row.set(0, TypedValue::NULL).unwrap();
        assert_eq!(expr[2].evaluate_row(&row), Ok(TypedValue::NULL));
        assert_eq!(row.value(2), Err(Error::MissingInput));
        assert!(matches!(
            Row::new(&layout, vec![TypedValue::NULL]),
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
        let value = TypedValue::text(s.into(), TextCollation::DEFAULT);
        crate::enumset::cast(t, value.view(), OverflowPolicy::Error).unwrap()
    };
    assert!(domain(0).is_none());
    for (count, label, bit) in [(1, b"l1".as_slice(), 1), (64, b"l64", 1_u64 << 63)] {
        let target = domain(count).unwrap();
        assert_eq!(
            parse(&target, label),
            TypedValue::set(&target, bit).unwrap()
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
        let value = TypedValue::enumeration(&source, input).unwrap();
        let converted = crate::enumset::cast(&target, value.view(), OverflowPolicy::Error).unwrap();
        assert_eq!(
            converted,
            TypedValue::enumeration(&target, expected).unwrap()
        );
    }
}
