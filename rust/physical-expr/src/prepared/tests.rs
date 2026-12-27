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

use crate::{
    test_call, tests::bound_call as call, with_test_context, CaseSelector, Error, ExecControl,
    InputSlot, PhysicalExpr, PhysicalExprKind as Kind, PreparedComparison, PreparedExpression, ScalarValue,
};
use sql_types::{postgres::builtins::procedure, Oid};
use std::sync::Arc;

#[test]
fn prepared_comparisons_account_for_their_literal_payloads() {
    use sql_types::postgres::Comparison;

    let ty = Oid::BYTEA.sql_type();
    let value = |length| ScalarValue::binary(vec![42; length].into());
    let prepare = |length| {
        let input = PhysicalExpr::try_new(Kind::Parameter { slot: 0 }, ty.clone()).unwrap();
        let literal = PhysicalExpr::constant(value(length), ty.clone());
        let test = Kind::NativeCompare(Comparison::Eq, None, input, literal);
        let expr = PhysicalExpr::try_new(test, Oid::BOOL.sql_type()).unwrap();
        PreparedExpression::prepare(&expr, &[Some(ty.clone())]).unwrap()
    };

    let short = prepare(64);
    let long = prepare(4096);
    assert!(long.retained_bytes() >= short.retained_bytes() + (4096 - 64));
    with_test_context(|context| {
        let input = [value(4096)];
        assert_eq!(short.evaluate(&input, &context), Ok(ScalarValue::boolean(false)));
        assert_eq!(long.evaluate(&input, &context), Ok(ScalarValue::boolean(true)));
        assert_eq!(long.evaluate(&[ScalarValue::NULL], &context), Ok(ScalarValue::NULL));
    });
}

#[test]
fn prepared_comparisons_preserve_null_short_circuiting_and_error_order() {
    use sql_types::postgres::Comparison;
    let ty = Oid::INT4.sql_type();
    let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let divide = call(procedure::INT4DIV, [param(1), param(2)]);
    let comparison = |op| {
        let expr = PhysicalExpr::try_new(
            Kind::NativeCompare(op, None, param(0), divide.clone()),
            Oid::BOOL.sql_type(),
        ).unwrap();
        PreparedExpression::prepare(&expr, &vec![Some(ty.clone()); 3]).unwrap()
    };
    let strict = comparison(Comparison::Lt);
    let null_safe = comparison(Comparison::NullSafeEq);
    let int = ScalarValue::integer;
    let null = ScalarValue::NULL;
    with_test_context(|context| {
        let zero = [null.clone(), int(10), int(0)];
        let missing = |i| zero[..1].get(i);
        assert_eq!(strict.evaluate_lazy(&missing, &context), Ok(null.clone()));
        assert_eq!(null_safe.evaluate_lazy(&missing, &context), Err(Error::MissingInput));
        assert_eq!(strict.evaluate(&zero, &context), Ok(null.clone()));
        assert_eq!(null_safe.evaluate(&zero, &context), Err(Error::DivisionByZero));
        let values = [int(3), int(10), int(2)];
        assert_eq!(strict.evaluate_lazy(&|i| values.get(i), &context), Ok(ScalarValue::boolean(true)));
        assert_eq!(null_safe.evaluate(&[null.clone(), null, int(2)], &context), Ok(ScalarValue::boolean(true)));
    });
}

#[test]
fn prepared_projection_shares_a_value_only_within_one_evaluation() {
    let ty = Oid::INT4.sql_type();
    let types = [Some(ty.clone()), Some(ty.clone())];
    let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let int = ScalarValue::integer;
    for slot in [0, 62, 63, 64, 128] {
        let twice = call(procedure::INT4PL, [param(0), param(0)]).with_memo_slot(slot);
        let divide = call(procedure::INT4DIV, [twice.clone(), param(1)]);
        let total = call(procedure::INT4PL, [divide, twice]);
        assert!(PreparedExpression::prepare_projection(&total, &types, slot, &[]).is_none());
        let plan = PreparedExpression::prepare_projection(&total, &types, slot + 1, &[]).unwrap();
        with_test_context(|context| {
            let run = |x: ScalarValue, divisor: i32| {
                let values = [x, int(divisor)];
                let reads = std::cell::Cell::new(0);
                let lazy = plan.evaluate_lazy(&|slot| {
                    if slot == 0 {
                        reads.set(reads.get() + 1);
                    }
                    values.get(slot)
                }, &context);
                assert_eq!(reads.get(), 2);
                assert_eq!(plan.evaluate(&values, &context), lazy);
                lazy
            };
            assert_eq!(run(int(5), 2), Ok(int(15)));
            assert_eq!(run(int(7), 0), Err(Error::DivisionByZero));
            assert_eq!(run(ScalarValue::NULL, 1), Ok(ScalarValue::NULL));
            assert_eq!(run(int(4), 1), Ok(int(16)));
        });
    }
}

#[test]
fn skipping_a_shared_expression_does_not_publish_a_null_result() {
    let int = Oid::INT4.sql_type();
    let flag = Oid::BOOL.sql_type();
    let param = |slot, ty| PhysicalExpr::try_new(Kind::Parameter { slot }, ty).unwrap();
    let x = param(1, int.clone());
    let shared = call(procedure::INT4PL, [x.clone(), x]).with_memo_slot(0);
    let case = PhysicalExpr::try_new(
        Kind::Case {
            selector: None,
            arms: vec![(param(0, flag.clone()), shared.clone())],
            otherwise: Some(PhysicalExpr::constant(ScalarValue::integer(1), int.clone())),
            text_type: None,
        },
        int.clone(),
    ).unwrap();
    let root = call(procedure::INT4PL, [case, shared]);
    let plan = PreparedExpression::prepare_projection(&root, &[Some(flag), Some(int)], 1, &[]).unwrap();
    with_test_context(|context| {
        for (selected, expected) in [(false, 7), (true, 12)] {
            let args = [ScalarValue::boolean(selected), ScalarValue::integer(3)];
            assert_eq!(plan.evaluate_lazy(&|i| args.get(i), &context), Ok(ScalarValue::integer(expected)));
        }
    });
}

#[test]
fn prepared_boolean_lists_stop_at_a_decisive_input_even_after_null() {

    let boolean = Oid::BOOL.sql_type();
    let inputs = (0..3).map(|slot| {
        PhysicalExpr::try_new(Kind::Parameter { slot }, boolean.clone()).unwrap()
    }).collect::<Vec<_>>();
    let types = [(); 3].map(|_| Some(boolean.clone()));
    let values = [Some(true), None, Some(false)];
    let scalar = |v: Option<bool>| v.map_or(ScalarValue::NULL, ScalarValue::boolean);
    with_test_context(|context| {
        for decisive in [false, true] {
            let kind = if decisive { Kind::Or(inputs.clone()) } else { Kind::And(inputs.clone()) };
            let root = PhysicalExpr::try_new(kind, boolean.clone()).unwrap();
            let plan = PreparedExpression::prepare(&root, &types).unwrap();
            for a in values {
                for b in values {
                    for c in values {
                        let args = [a, b, c];
                        let stop = args.iter().position(|v| *v == Some(decisive));
                        let expected = if stop.is_some() {
                            Some(decisive)
                        } else if args.contains(&None) {
                            None
                        } else {
                            Some(!decisive)
                        };
                        let row = args.map(scalar);
                        let next = std::cell::Cell::new(0);
                        let result = plan.evaluate_lazy(&|slot| {
                            assert_eq!(slot, next.get());
                            next.set(slot + 1);
                            row.get(slot)
                        }, &context);
                        assert_eq!(result, Ok(scalar(expected)));
                        assert_eq!(next.get(), stop.map_or(3, |i| i + 1));
                        assert_eq!(plan.evaluate(&row, &context), result);
                    }
                }
            }
        }
    });
}

#[test]
fn prepared_negation_and_null_tests_follow_three_valued_logic() {

    let boolean = Oid::BOOL.sql_type();
    let input = PhysicalExpr::try_new(Kind::Parameter { slot: 0 }, boolean.clone()).unwrap();
    let prepare = |kind| {
        let expr = PhysicalExpr::try_new(kind, boolean.clone()).unwrap();
        PreparedExpression::prepare(&expr, &[Some(boolean.clone())]).unwrap()
    };
    let not = prepare(Kind::Not(input.clone()));
    let defined = prepare(Kind::IsNotNull(input));
    let yes = ScalarValue::boolean(true);
    let no = ScalarValue::boolean(false);
    with_test_context(|context| {
        for (value, expected) in [
            (no.clone(), yes.clone()),
            (ScalarValue::NULL, ScalarValue::NULL),
            (yes, no),
        ] {
            let row = std::slice::from_ref(&value);
            assert_eq!(not.evaluate(row, &context), Ok(expected));
            assert_eq!(defined.evaluate(row, &context), Ok(ScalarValue::boolean(!value.is_null())));
        }
    });
}

#[test]
fn prepared_sql_comparisons_rebind_subjects_without_evaluating_dead_arms() {

    let ty = Oid::INT4.sql_type();
    let types = [Some(ty.clone()), Some(ty.clone())];
    let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let int = ScalarValue::integer;
    let literal = |n| PhysicalExpr::constant(int(n), ty.clone());
    let Kind::Call { function, .. } = test_call(procedure::INT4EQ, [(), ()]) else {
        unreachable!();
    };
    let eq = PreparedComparison::Catalog(function);
    let prepare = |kind, output| {
        let expr = PhysicalExpr::try_new(kind, output).unwrap();
        PreparedExpression::prepare(&expr, &types)
    };
    let choice = |operator: PreparedComparison| Kind::Case {
        selector: Some(CaseSelector {
            input: param(0), comparisons: vec![operator.into()].into(),
        }),
        arms: vec![(literal(2), literal(7))],
        otherwise: Some(call(procedure::INT4DIV, [literal(30), param(1)])),
        text_type: None,
    };
    let case = prepare(choice(eq.clone()), ty.clone()).unwrap();
    let null_if = prepare(Kind::NullIf(eq.clone(), param(0), param(1)), ty.clone()).unwrap();
    let member = prepare(Kind::In {
        index: None, operator: eq, input: param(0), members: vec![literal(3), param(1)], all: false,
    }, Oid::BOOL.sql_type()).unwrap();
    with_test_context(|context| {
        let run = |plan: &PreparedExpression, args: &[ScalarValue]| {
            plan.evaluate_lazy(&|i| args.get(i), &context)
        };
        assert_eq!(run(&case, &[int(2)]), Ok(int(7)));
        assert_eq!(run(&case, &[int(3), int(0)]), Err(Error::DivisionByZero));
        assert_eq!(run(&case, &[ScalarValue::NULL, int(6)]), Ok(int(5)));
        assert_eq!(run(&member, &[int(3)]), Ok(ScalarValue::boolean(true)));
        assert_eq!(run(&member, &[int(1), ScalarValue::NULL]), Ok(ScalarValue::NULL));
        assert_eq!(run(&null_if, &[ScalarValue::NULL]), Err(Error::MissingInput));
        assert_eq!(run(&null_if, &[int(2), ScalarValue::NULL]), Ok(int(2)));
        assert_eq!(run(&null_if, &[int(2), int(2)]), Ok(ScalarValue::NULL));
        assert_eq!(run(&null_if, &[int(2), int(1)]), Ok(int(2)));
    });
}

#[test]
fn prepared_coalesce_and_boolean_tests_skip_unreached_inputs() {
    use values::Truth;

    let flag = Oid::BOOL.sql_type();
    let args = [Some(flag.clone()), Some(flag.clone())];
    let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, flag.clone()).unwrap();
    let coalesce = PhysicalExpr::try_new(
        Kind::FirstNonNull { inputs: vec![param(0), param(1)], text_type: None },
        flag.clone(),
    ).unwrap();
    with_test_context(|context| {
        for expected in [Truth::False, Truth::Unknown, Truth::True] {
            for negated in [false, true] {
                let root = PhysicalExpr::try_new(
                    Kind::IsTruth { input: coalesce.clone(), expected, negated },
                    flag.clone(),
                ).unwrap();
                let plan = PreparedExpression::prepare(&root, &args).unwrap();
                let run = |row: &[ScalarValue]| plan.evaluate_lazy(&|i| row.get(i), &context);
                let matches = |v| Ok(ScalarValue::boolean((v == expected) ^ negated));
                assert_eq!(run(&[ScalarValue::boolean(false)]), matches(Truth::False));
                assert_eq!(run(&[ScalarValue::NULL]), Err(Error::MissingInput));
                assert_eq!(run(&[ScalarValue::NULL, ScalarValue::boolean(true)]), matches(Truth::True));
                assert_eq!(run(&[ScalarValue::NULL, ScalarValue::NULL]), matches(Truth::Unknown));
            }
        }
    });
}

#[test]
fn range_and_membership_comparisons_handle_unknown_and_reached_bounds() {

    let ty = Oid::INT4.sql_type();
    let args = [(); 3].map(|_| Some(ty.clone()));
    let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let op = |oid| {
        let Kind::Call { function, .. } = test_call(oid, [(), ()]) else { unreachable!() };
        PreparedComparison::Catalog(function)
    };
    let prepare = |kind| {
        let expr = PhysicalExpr::try_new(kind, Oid::BOOL.sql_type()).unwrap();
        PreparedExpression::prepare(&expr, &args).unwrap()
    };
    let int = ScalarValue::integer;
    with_test_context(|context| {
        for negated in [false, true] {
            let ops = if negated {
                [procedure::INT4LT, procedure::INT4GT]
            } else {
                [procedure::INT4GE, procedure::INT4LE]
            };
            let range = prepare(Kind::Between {
                operators: ops.map(|oid| op(oid).into()),
                input: param(0), lower: param(1), upper: param(2), negated,
            });
            let member = prepare(Kind::In {
                index: None,
                operator: op(if negated { procedure::INT4NE } else { procedure::INT4EQ }),
                input: param(0), members: vec![param(1), param(2)], all: negated,
            });
            let run = |plan: &PreparedExpression, row: &[ScalarValue]| {
                plan.evaluate_lazy(&|i| row.get(i), &context)
            };
            let yes = || Ok(ScalarValue::boolean(!negated));
            let no = || Ok(ScalarValue::boolean(negated));
            assert_eq!(run(&range, &[int(1), int(2)]), no());
            assert_eq!(run(&range, &[int(1), int(1), int(1)]), yes());
            assert_eq!(run(&range, &[int(2), ScalarValue::NULL]), Err(Error::MissingInput));
            assert_eq!(run(&range, &[int(2), ScalarValue::NULL, int(1)]), no());
            assert_eq!(run(&range, &[int(2), ScalarValue::NULL, int(3)]), Ok(ScalarValue::NULL));
            assert_eq!(run(&member, &[ScalarValue::NULL]), Ok(ScalarValue::NULL));
            assert_eq!(run(&member, &[int(2), int(2)]), yes());
            assert_eq!(run(&member, &[int(2), ScalarValue::NULL, int(2)]), yes());
            assert_eq!(run(&member, &[int(2), ScalarValue::NULL, int(0)]), Ok(ScalarValue::NULL));
            assert_eq!(run(&member, &[int(2), int(3), int(1)]), no());
        }
    });
}

#[test]
fn greatest_retains_its_literal_and_reads_text_parameters_in_order() {
    let ty = Oid::TEXT.sql_type();
    let text = |bytes: &[u8]| ScalarValue::from_bytes(&ty, bytes).unwrap();
    let parameter = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let prepare = |length| {
        let literal = PhysicalExpr::constant(text(&vec![b'm'; length]), ty.clone());
        let expr = PhysicalExpr::try_new(Kind::MinMax {
            inputs: vec![parameter(1), literal, parameter(0)],
            greatest: true,
            collation: Some(charset::TextCollation::C),
        }, ty.clone()).unwrap();
        PreparedExpression::prepare(&expr, &[Some(ty.clone()), Some(ty.clone())]).unwrap()
    };
    let plan = prepare(4096);
    assert!(plan.retained_bytes() >= prepare(64).retained_bytes() + 4096 - 64);
    with_test_context(|context| {
        let run = |values: [ScalarValue; 2]| {
            let reads = std::cell::RefCell::new(Vec::new());
            let result = plan.evaluate_lazy(&|slot| {
                reads.borrow_mut().push(slot);
                values.get(slot)
            }, &context);
            assert_eq!(reads.into_inner(), [1, 0]);
            result
        };
        assert_eq!(run([text(b"a"), ScalarValue::NULL]), Ok(text(&vec![b'm'; 4096])));
        assert_eq!(run([text(b"z"), text(b"a")]), Ok(text(b"z")));
        assert_eq!(run([ScalarValue::NULL, text(b"y")]), Ok(text(b"y")));
    });
}

#[test]
fn least_and_greatest_ignore_nulls_but_evaluate_all_operands() {
    let ty = Oid::INT4.sql_type();
    let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let int = ScalarValue::integer;
    let missing = ScalarValue::NULL;
    let args = [Some(ty.clone()), Some(ty.clone()), Some(ty.clone())];
    with_test_context(|context| {
        for greatest in [false, true] {
            let quotient = call(procedure::INT4DIV, [param(1), param(2)]);
            let expr = PhysicalExpr::try_new(Kind::MinMax {
                inputs: vec![param(0), param(1), quotient], greatest, collation: None,
            }, ty.clone()).unwrap();
            let plan = PreparedExpression::prepare(&expr, &args).unwrap();
            let run = |row: &[ScalarValue]| plan.evaluate_lazy(&|i| row.get(i), &context);
            assert_eq!(run(&[int(3), int(8), int(0)]), Err(Error::DivisionByZero));
            assert_eq!(run(&[int(3), int(8), int(4)]), Ok(int(if greatest { 8 } else { 2 })));
            assert_eq!(run(&[missing.clone(), int(6), int(2)]), Ok(int(if greatest { 6 } else { 3 })));
            assert_eq!(run(&[int(1), missing.clone(), int(0)]), Ok(int(1)));
            assert_eq!(run(&[missing.clone(), missing.clone(), int(0)]), Ok(ScalarValue::NULL));
        }
    });
}

#[test]
fn a_nested_case_consumes_only_the_selected_branch() {
    let ty = Oid::INT4.sql_type();
    let types = [Oid::BOOL.sql_type(), Oid::BOOL.sql_type(), ty.clone(), ty.clone()];
    let param = |slot: usize| {
        PhysicalExpr::try_new(Kind::Parameter { slot }, types[slot].clone()).unwrap()
    };
    let int = ScalarValue::integer;
    let literal = |v| PhysicalExpr::constant(int(v), ty.clone());
    let divide = call(procedure::INT4DIV, [literal(60), param(2)]);
    let assign = |input| {
        PhysicalExpr::try_new(
            Kind::AssignSqlValue { input, target: ty.clone() },
            ty.clone(),
        ).unwrap()
    };
    let case = PhysicalExpr::try_new(
        Kind::Case {
            selector: None,
            arms: vec![(param(0), assign(divide)), (param(1), assign(param(3)))],
            otherwise: None,
            text_type: None,
        },
        ty.clone(),
    ).unwrap();
    let expr = call(procedure::INT4PL, [literal(3), case]);
    let plan = PreparedExpression::prepare(&expr, &types.map(Some)).unwrap();
    let yes = ScalarValue::boolean(true);
    let no = ScalarValue::boolean(false);
    let null = ScalarValue::NULL;
    with_test_context(|context| {
        let run = |values: &[ScalarValue]| plan.evaluate_lazy(&|i| values.get(i), &context);
        assert_eq!(run(&[null.clone(), yes.clone(), int(0), int(7)]), Ok(int(10)));
        assert_eq!(run(&[no.clone(), null.clone()]), Ok(null));
        assert_eq!(run(&[yes.clone(), no.clone(), int(0)]), Err(Error::DivisionByZero));
        assert_eq!(run(&[yes.clone(), yes.clone(), int(3)]), Ok(int(23)));
        assert_eq!(run(&[no, yes]), Err(Error::MissingInput));
    });
}

#[test]
fn same_type_integer_assignment_preserves_values_and_rejects_invalid_domains() {
    with_test_context(|context| {
        for (oid, low, high) in [
            (Oid::INT2, i64::from(i16::MIN), i64::from(i16::MAX)),
            (Oid::INT4, i64::from(i32::MIN), i64::from(i32::MAX)),
            (Oid::INT8, i64::MIN, i64::MAX),
            (Oid::BOOL, 0, 1),
            (Oid::OID, 0, i64::from(u32::MAX)),
        ] {
            let ty = oid.sql_type();
            let assign = |value| {
                let input = PhysicalExpr::constant(value, ty.clone());
                let expr = PhysicalExpr::try_new(
                    Kind::AssignSqlValue { input, target: ty.clone() },
                    ty.clone(),
                ).unwrap();
                let result = expr.evaluate_without_row(&[], context);
                let plan = PreparedExpression::prepare(&expr, &[]).unwrap();
                assert_eq!(plan.evaluate(&[], &context), result);
                assert_eq!(plan.evaluate_lazy(&|_| None, &context), result);
                result
            };
            let int = ScalarValue::bigint;
            assert_eq!(assign(ScalarValue::NULL), Ok(ScalarValue::NULL));
            assert_eq!(assign(int(low)), Ok(int(low)));
            assert_eq!(assign(int(high)), Ok(int(high)));
            for value in [low.checked_sub(1), high.checked_add(1)].into_iter().flatten() {
                assert_eq!(assign(int(value)), Err(Error::TypeMismatch));
            }
        }
    });
}

#[test]
fn prepared_signed_parameters_check_the_sql_domain_on_each_use() {
    with_test_context(|context| {
        for (oid, low, high) in [
            (Oid::BOOL, 0, 1),
            (Oid::INT2, i64::from(i16::MIN), i64::from(i16::MAX)),
            (Oid::INT4, i64::from(i32::MIN), i64::from(i32::MAX)),
            (Oid::INT8, i64::MIN, i64::MAX),
            (Oid::REGCLASS, 0, i64::from(u32::MAX)),
        ] {
            let ty = oid.sql_type();
            let arg = PhysicalExpr::try_new(Kind::Parameter { slot: 0 }, ty.clone()).unwrap();
            let yes = PhysicalExpr::constant(ScalarValue::boolean(true), Oid::BOOL.sql_type());
            let expr = PhysicalExpr::try_new(Kind::Case {
                selector: None,
                arms: vec![(yes, arg)],
                otherwise: None,
                text_type: None,
            }, ty.clone()).unwrap();
            let plan = PreparedExpression::prepare(&expr, &[Some(ty)]).unwrap();
            let check = |value, expected| {
                let values = [value];
                assert_eq!(plan.evaluate(&values, &context), expected);
                assert_eq!(plan.evaluate_lazy(&|i| values.get(i), &context), expected);
            };
            let int = ScalarValue::bigint;
            check(int(low), Ok(int(low)));
            for n in [low.checked_sub(1), high.checked_add(1)].into_iter().flatten() {
                check(int(n), Err(Error::TypeMismatch));
            }
            check(ScalarValue::double(1.0), Err(Error::TypeMismatch));
            check(ScalarValue::NULL, Ok(ScalarValue::NULL));
            check(int(high), Ok(int(high)));
        }
    });
}

#[test]
fn prepared_comparisons_enforce_both_input_declarations_before_calling_the_operator() {
    let types = [Oid::INT2.sql_type(), Oid::INT4.sql_type()];
    let arg = |slot: usize| PhysicalExpr::try_new(
        Kind::Parameter { slot }, types[slot].clone(),
    ).unwrap();
    let expr = call(procedure::INT24LT, [arg(0), arg(1)]);
    let plan = PreparedExpression::prepare(&expr, &types.map(Some)).unwrap();
    with_test_context(|context| {
        let check = |a, b, expected| {
            let values = [ScalarValue::bigint(a), ScalarValue::bigint(b)];
            assert_eq!(plan.evaluate(&values, &context), expected);
            assert_eq!(plan.evaluate_lazy(&|i| values.get(i), &context), expected);
        };
        check(-32768, 32768, Ok(ScalarValue::boolean(true)));
        check(-32769, 0, Err(Error::TypeMismatch));
        check(32768, 0, Err(Error::TypeMismatch));
        check(0, i64::from(i32::MAX) + 1, Err(Error::TypeMismatch));
        check(0, i64::from(i32::MIN) - 1, Err(Error::TypeMismatch));
        check(32767, -32768, Ok(ScalarValue::boolean(false)));
    });
}

#[test]
fn prepared_integer_cast_keeps_the_overflow_policy_and_recovers() {
    use sql_types::IntegerWidth;
    use values::OverflowPolicy;
    let ty = Oid::INT8.sql_type();
    let input = PhysicalExpr::try_new(Kind::Parameter { slot: 0 }, ty.clone()).unwrap();
    let make = |overflow| {
        let cast = PhysicalExpr::try_new(
            Kind::CastInteger { input: input.clone(), target: IntegerWidth::I16, overflow },
            Oid::INT2.sql_type(),
        ).unwrap();
        PreparedExpression::prepare(&cast, &[Some(ty.clone())]).unwrap()
    };
    let strict = make(OverflowPolicy::Error);
    let clamp = make(OverflowPolicy::Clamp);
    let int = ScalarValue::bigint;
    with_test_context(|context| {
        let too_large = int(32768);
        assert_eq!(strict.evaluate_lazy(&|_| Some(&too_large), &context),
            Err(Error::SignedOutOfRange { width: IntegerWidth::I16, value: 32768 }));
        assert_eq!(clamp.evaluate(&[too_large], &context), Ok(int(32767)));
        assert_eq!(strict.evaluate(&[ScalarValue::NULL], &context), Ok(ScalarValue::NULL));
        assert_eq!(strict.evaluate(&[int(-222)], &context), Ok(int(-222)));
    });
}

#[test]
fn direct_calls_apply_the_target_length_to_each_result() {
    use charset::TextCollation;
    let target = sql_types::SqlType::varchar(2, TextCollation::C);
    let ty = Oid::TEXT.sql_type();
    let argument = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let input = PhysicalExpr::try_new(
        test_call(procedure::TEXTCAT, [argument(0), argument(1)]),
        target.clone(),
    ).unwrap();
    let expr = PhysicalExpr::try_new(
        Kind::AssignSqlValue { input, target: target.clone() },
        target,
    ).unwrap();
    let plan = PreparedExpression::prepare(&expr, &[Some(ty.clone()), Some(ty)]).unwrap();
    let text = |s: &str| ScalarValue::text(Arc::from(s.as_bytes()), TextCollation::C).unwrap();
    with_test_context(|context| {
        for (suffix, expected) in [
            (text("字 "), Ok(text("两字"))),
            (text("个字"), Err(Error::ValueTooLong)),
            (ScalarValue::NULL, Ok(ScalarValue::NULL)),
            (text("个"), Ok(text("两个"))),
        ] {
            let row = [text("两"), suffix];
            assert_eq!(plan.evaluate(&row, &context), expected);
            assert_eq!(plan.evaluate_lazy(&|i| row.get(i), &context), expected);
        }
    });
}

#[test]
fn prepared_case_checks_the_selected_character_assignment() {
    use charset::TextCollation;
    let ty = sql_types::SqlType::varchar(2, TextCollation::C);
    let flag = Oid::BOOL.sql_type();
    let guard = PhysicalExpr::try_new(Kind::Parameter { slot: 0 }, flag.clone()).unwrap();
    let text = |s: &str| ScalarValue::text(Arc::from(s.as_bytes()), TextCollation::C).unwrap();
    let assign = |s| {
        let input = PhysicalExpr::constant(text(s), ty.clone());
        PhysicalExpr::try_new(
            Kind::AssignSqlValue { input, target: ty.clone() },
            ty.clone(),
        ).unwrap()
    };
    let expr = PhysicalExpr::try_new(
        Kind::Case {
            selector: None,
            arms: vec![(guard, assign("三字符"))],
            otherwise: Some(assign("两字 ")),
            text_type: None,
        },
        ty.clone(),
    ).unwrap();
    let plan = PreparedExpression::prepare(&expr, &[Some(flag)]).unwrap();
    with_test_context(|context| {
        let run = |yes| plan.evaluate(&[ScalarValue::boolean(yes)], &context);
        assert_eq!(run(false), Ok(text("两字")));
        assert_eq!(run(true), Err(Error::ValueTooLong));
        assert_eq!(run(false), Ok(text("两字")));
    });
}

#[test]
fn prepared_case_preserves_numeric_truth_and_unknown() {
    let int = ScalarValue::integer;
    let literal = |v| PhysicalExpr::constant(int(v), Oid::INT4.sql_type());
    with_test_context(|context| {
        for (ty, truthy, zero) in [
            (Oid::INT4.sql_type(), int(-3), int(0)),
            (Oid::FLOAT8.sql_type(), ScalarValue::double(0.25), ScalarValue::double(-0.0)),
        ] {
            let guard = PhysicalExpr::try_new(Kind::Parameter { slot: 0 }, ty.clone()).unwrap();
            let expr = PhysicalExpr::try_new(
                Kind::Case {
                    selector: None,
                    arms: vec![(guard, literal(7))],
                    otherwise: Some(literal(9)),
                    text_type: None,
                },
                Oid::INT4.sql_type(),
            ).unwrap();
            let plan = PreparedExpression::prepare(&expr, &[Some(ty)]).unwrap();
            for (value, result) in [(truthy, 7), (zero, 9), (ScalarValue::NULL, 9)] {
                let row = [value];
                assert_eq!(expr.evaluate_without_row(&row, context), Ok(int(result)));
                assert_eq!(plan.evaluate(&row, &context), Ok(int(result)));
                assert_eq!(plan.evaluate_lazy(&|i| row.get(i), &context), Ok(int(result)));
            }
        }
    });
}

#[test]
fn prepared_case_rebinds_the_guard_before_evaluating_the_selected_arm() {
    let ty = Oid::INT4.sql_type();
    let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let guard = PhysicalExpr::try_new(Kind::IsNull(param(0)), Oid::BOOL.sql_type()).unwrap();
    let divide = call(procedure::INT4DIV, [param(1), param(2)]);
    let expr = PhysicalExpr::try_new(
        Kind::Case {
            selector: None,
            arms: vec![(guard, param(1))],
            otherwise: Some(divide),
            text_type: None,
        },
        ty.clone(),
    ).unwrap();
    let plan = PreparedExpression::prepare(&expr, &vec![Some(ty); 3]).unwrap();
    let int = ScalarValue::integer;
    with_test_context(|context| {
        let run = |guard, divisor| plan.evaluate(&[guard, int(12), int(divisor)], &context);
        assert_eq!(run(ScalarValue::NULL, 0), Ok(int(12)));
        assert_eq!(run(int(1), 0), Err(Error::DivisionByZero));
        assert_eq!(run(int(2), 4), Ok(int(3)));
        assert_eq!(run(ScalarValue::NULL, 0), Ok(int(12)));
    });
}

#[test]
fn wide_case_fetches_only_reached_slots_and_observes_each_new_binding() {
    use sql_function::ExecutionInterruption;
    let ty = Oid::INT4.sql_type();
    let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let arms = (0..80)
        .map(|slot| {
            let guard = PhysicalExpr::try_new(Kind::IsNull(param(slot)), Oid::BOOL.sql_type())
                .unwrap();
            (guard, param(80 + slot))
        })
        .collect();
    let expr = PhysicalExpr::try_new(
        Kind::Case {
            selector: None,
            arms,
            otherwise: Some(param(160)),
            text_type: None,
        },
        ty.clone(),
    ).unwrap();
    let plan = PreparedExpression::prepare(&expr, &vec![Some(ty); 161]).unwrap();
    let int = ScalarValue::integer;
    with_test_context(|context| {
        let mut values = vec![int(1); 161];
        values[0] = ScalarValue::NULL;
        values[80] = int(56);
        let first = |slot| match slot {
            0 | 80 => values.get(slot),
            _ => panic!("unselected CASE parameter {slot}"),
        };
        assert_eq!(plan.evaluate_lazy(&first, &context), Ok(int(56)));
        values[0] = int(1);
        values[79] = ScalarValue::NULL;
        values[159] = int(99);
        assert_eq!(plan.evaluate_lazy(&|i| values.get(i), &context), Ok(int(99)));
        values[79] = int(1);
        assert_eq!(plan.evaluate_lazy(&|i| values[..160].get(i), &context), Err(Error::MissingInput));
        values[160] = ScalarValue::binary(vec![1].into());
        assert!(plan.evaluate_lazy(&|i| values.get(i), &context).is_err());
        values[160] = int(7);
        let control = ExecControl::default().with_cancellation_probe(&|_| true);
        assert_eq!(
            plan.evaluate_lazy(&|i| values.get(i), &context.with_control(&control)),
            Err(Error::Interrupted(ExecutionInterruption::Cancelled))
        );
        // A wide CASE must also poll after it starts scanning. The
        // frontend can become ready after the initial execution check.
        use std::sync::atomic::{AtomicBool, Ordering};
        let ready = AtomicBool::new(false);
        let probe = |_| ready.load(Ordering::Acquire);
        let control = ExecControl::default().with_cancellation_probe(&probe);
        let poll = crate::InterruptPoll::default();
        let mut running = context.with_control(&control);
        running.interrupt_poll = Some(&poll);
        let fetch = |i| {
            ready.store(true, Ordering::Release);
            values.get(i)
        };
        assert_eq!(
            plan.evaluate_lazy(&fetch, &running),
            Err(Error::Interrupted(ExecutionInterruption::Cancelled))
        );
        assert_eq!(plan.evaluate_lazy(&|i| values.get(i), &context), Ok(int(7)));
        assert_eq!(plan.evaluate(&values, &context), Ok(int(7)));
    });
}

#[test]
fn prepared_literals_preserve_null_and_observe_cancellation() {
    use sql_function::ExecutionInterruption;
    with_test_context(|context| {
        let cancelled = ExecControl::default().with_cancellation_probe(&|_| true);
        for value in [ScalarValue::integer(17), ScalarValue::NULL] {
            let literal = PhysicalExpr::constant(value.clone(), Oid::INT4.sql_type());
            let plan = PreparedExpression::prepare(&literal, &[]).unwrap();
            assert_eq!(
                plan.evaluate(&[], &context.with_control(&cancelled)),
                Err(Error::Interrupted(ExecutionInterruption::Cancelled))
            );
            assert_eq!(plan.evaluate(&[], &context), Ok(value));
            assert_eq!(plan.evaluate(&[ScalarValue::NULL], &context), Err(Error::MissingInput));
        }
    });
}

#[test]
fn prepared_calls_rebind_values_and_recover_after_errors() {
    use sql_function::ExecutionInterruption;
    let ty = Oid::INT4.sql_type();
    let param = |slot| PhysicalExpr::try_new(
        Kind::Parameter { slot }, ty.clone(),
    ).unwrap();
    let sum = call(procedure::INT4PL, [param(1), param(1)]);
    let nested = call(procedure::INT4DIV, [sum, param(0)]);
    let direct = call(procedure::INT4DIV, [param(0), param(1)]);
    let types = [Some(ty.clone()), Some(ty.clone())];
    assert!(PreparedExpression::prepare(&nested, &types[..1]).is_none());
    assert!(PreparedExpression::prepare(&PhysicalExpr::input(InputSlot(0), ty), &types).is_none());
    let int = ScalarValue::integer;
    with_test_context(|context| {
        for (expr, inputs, expected, zero) in [
            (direct, [int(12), int(3)], int(4), [int(9), int(0)]),
            (nested, [int(2), int(7)], int(7), [int(0), int(9)]),
        ] {
            let plan = PreparedExpression::prepare(&expr, &types).unwrap();
            assert_eq!(plan.evaluate(&zero, &context), Err(Error::DivisionByZero));
            assert_eq!(plan.evaluate(&inputs[..1], &context), Err(Error::MissingInput));
            assert!(plan.evaluate(&[ScalarValue::binary(vec![1].into()), int(2)], &context).is_err());
            assert_eq!(plan.evaluate(&[int(1), ScalarValue::NULL], &context), Ok(ScalarValue::NULL));
            let control = ExecControl::default().with_cancellation_probe(&|_| true);
            assert_eq!(plan.evaluate(&inputs, &context.with_control(&control)),
                Err(Error::Interrupted(ExecutionInterruption::Cancelled)));
            let lazy = |values: &[ScalarValue]| plan.evaluate_lazy(&|i| values.get(i), &context);
            assert_eq!(lazy(&zero), Err(Error::DivisionByZero));
            assert_eq!(lazy(&inputs[..1]), Err(Error::MissingInput));
            assert!(lazy(&[int(2), ScalarValue::bigint(i64::MAX)]).is_err());
            assert_eq!(lazy(&[int(1), ScalarValue::NULL]), Ok(ScalarValue::NULL));
            assert_eq!(
                plan.evaluate_lazy(&|i| inputs.get(i), &context.with_control(&control)),
                Err(Error::Interrupted(ExecutionInterruption::Cancelled))
            );
            assert_eq!(lazy(&inputs), Ok(expected.clone()));
            assert_eq!(plan.evaluate(&inputs, &context), Ok(expected));
        }
    });
}

#[test]
fn prepared_arguments_keep_sql_order_and_literals_between_calls() {
    let ty = Oid::INT4.sql_type();
    let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let int = ScalarValue::integer;
    let value = PhysicalExpr::constant(int(30), ty.clone());
    let types = [Some(ty.clone()), Some(ty.clone())];
    with_test_context(|context| {
        for (args, expected) in [
            ([param(1), param(0)], [2, 3]),
            ([param(1), param(1)], [1, 1]),
            ([value, param(0)], [5, 10]),
        ] {
            let expr = call(procedure::INT4DIV, args);
            let plan = PreparedExpression::prepare(&expr, &types).unwrap();
            for (values, result) in [[int(6), int(12)], [int(3), int(9)]].iter().zip(expected) {
                assert_eq!(plan.evaluate_lazy(&|i| values.get(i), &context), Ok(int(result)));
                assert_eq!(plan.evaluate(values, &context), Ok(int(result)));
            }
        }
    });
}

#[test]
fn nested_right_operands_keep_live_inputs_across_branches_and_errors() {
    let ty = Oid::INT4.sql_type();
    let types = [ty.clone(), ty.clone(), Oid::BOOL.sql_type(), ty.clone(), ty.clone(), ty.clone()];
    let param = |slot: usize| {
        PhysicalExpr::try_new(Kind::Parameter { slot }, types[slot].clone()).unwrap()
    };
    // A / (B / (CASE WHEN flag THEN C / D ELSE E END))
    let inner = call(procedure::INT4DIV, [param(3), param(4)]);
    let choice = PhysicalExpr::try_new(
        Kind::Case {
            selector: None,
            arms: vec![(param(2), inner)],
            otherwise: Some(param(5)),
            text_type: None,
        },
        ty,
    ).unwrap();
    let right = call(procedure::INT4DIV, [param(1), choice]);
    let expr = call(procedure::INT4DIV, [param(0), right]);
    let plan = PreparedExpression::prepare(&expr, &types.map(Some)).unwrap();
    with_test_context(|context| {
        let int = ScalarValue::integer;
        let yes = ScalarValue::boolean(true);
        let no = ScalarValue::boolean(false);
        let null = ScalarValue::NULL;
        let check = |values: &[ScalarValue], expected| {
            assert_eq!(plan.evaluate(values, &context), expected);
            assert_eq!(plan.evaluate_lazy(&|i| values.get(i), &context), expected);
        };
        check(&[int(120), int(30), yes.clone(), int(20), int(4), int(9)], Ok(int(20)));
        check(&[int(120), int(30), yes.clone(), int(20), int(0), int(9)], Err(Error::DivisionByZero));
        check(&[int(120), int(30), no, int(20), int(0), int(10)], Ok(int(40)));
        check(&[int(1), int(2), null.clone(), int(4), int(0), null.clone()], Ok(null));
        let partial = [int(48), int(12), yes, int(9), int(3)];
        let run = |row: &[ScalarValue]| plan.evaluate_lazy(&|i| row.get(i), &context);
        assert_eq!(run(&partial[..4]), Err(Error::MissingInput));
        assert_eq!(run(&partial), Ok(int(12)));
    });
}

#[test]
fn external_bindings_keep_parameter_order_and_fetch_only_reached_inputs() {
    let ty = Oid::INT4.sql_type();
    let flag = Oid::BOOL.sql_type();
    let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let quotient = call(procedure::INT4DIV, [param(0), param(1)]);
    let sum = call(procedure::INT4PL, [quotient.clone(), param(1)]);
    let condition = PhysicalExpr::try_new(Kind::Parameter { slot: 2 }, flag.clone()).unwrap();
    let choice = PhysicalExpr::try_new(
        Kind::Case {
            selector: None,
            arms: vec![(condition, sum.clone())],
            otherwise: Some(param(0)),
            text_type: None,
        },
        ty.clone(),
    ).unwrap();
    let types = [Some(ty.clone()), Some(ty.clone()), Some(flag)];
    let int = ScalarValue::integer;
    let row = [int(24), int(3), ScalarValue::boolean(true)];
    let sources = [usize::MAX, 16, 7];
    with_test_context(|context| {
        for (root, expected) in [(param(0), 24), (quotient, 8), (sum, 11), (choice.clone(), 11)] {
            let plan = PreparedExpression::prepare_projection(&root, &types, 0, &sources).unwrap();
            let ordinary = PreparedExpression::prepare(&root, &types).unwrap();
            let fetch = |id| sources.iter().position(|&source| source == id).map(|i| &row[i]);
            assert_eq!(plan.evaluate_lazy(&fetch, &context), Ok(int(expected)));
            assert_eq!(plan.evaluate(&row, &context), Ok(int(expected)));
            assert_eq!(ordinary.evaluate_lazy(&|i| row.get(i), &context), Ok(int(expected)));
        }

        assert!(PreparedExpression::prepare_projection(&choice, &types, 0, &[2, 1]).is_none());
        let plan = PreparedExpression::prepare_projection(&choice, &types, 0, &sources).unwrap();
        let run = |flag: &ScalarValue| {
            plan.evaluate_lazy(&|id| match id {
                usize::MAX => Some(&row[0]),
                7 => Some(flag),
                _ => None,
            }, &context)
        };
        assert_eq!(run(&ScalarValue::boolean(true)), Err(Error::MissingInput));
        assert_eq!(run(&int(2)), Err(Error::TypeMismatch));
        assert_eq!(run(&ScalarValue::NULL), Ok(int(24)));

        let shared = param(1).with_memo_slot(0);
        let double = call(procedure::INT4PL, [shared.clone(), shared]);
        let total = call(procedure::INT4PL, [double, param(0)]);
        let plan = PreparedExpression::prepare_projection(&total, &types, 1, &[7, 7, 9]).unwrap();
        let reads = std::cell::Cell::new(0);
        let fetch = |id| {
            reads.set(reads.get() + 1);
            (id == 7).then_some(&row[1])
        };
        assert_eq!(plan.evaluate_lazy(&fetch, &context), Ok(int(9)));
        assert_eq!(reads.get(), 2);
        assert_eq!(plan.evaluate(&row, &context), Ok(int(30)));
    });
}

#[test]
fn nested_calls_read_the_right_operand_after_the_left_result() {
    let ty = Oid::INT4.sql_type();
    let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let left = call(procedure::INT4DIV, [param(0), param(1)]);
    let expr = call(procedure::INT4DIV, [left, param(2)]);
    let assigned = PhysicalExpr::try_new(
        Kind::AssignSqlValue { input: expr.clone(), target: ty.clone() },
        ty.clone(),
    ).unwrap();
    let types = [Some(ty.clone()), Some(ty.clone()), Some(ty)];
    let int = ScalarValue::integer;
    with_test_context(|context| {
        for root in [&expr, &assigned] {
            let plan = PreparedExpression::prepare(root, &types).unwrap();
            let run = |values: &[ScalarValue]| plan.evaluate_lazy(&|i| values.get(i), &context);
            assert_eq!(run(&[int(24), int(0)]), Err(Error::DivisionByZero));
            assert_eq!(run(&[ScalarValue::NULL, int(2)]), Err(Error::MissingInput));
            for (values, expected) in [
                ([int(24), int(2), int(3)], Ok(int(4))),
                ([int(24), int(3), int(0)], Err(Error::DivisionByZero)),
                ([ScalarValue::NULL, int(2), int(3)], Ok(ScalarValue::NULL)),
                ([int(12), int(3), int(2)], Ok(int(2))),
            ] {
                assert_eq!(run(&values), expected);
                assert_eq!(plan.evaluate(&values, &context), expected);
            }
        }
    });
}

#[test]
fn sibling_calls_respect_input_order_interrupts_and_strict_nulls() {
    use sql_function::ExecutionInterruption;
    use std::sync::atomic::{AtomicBool, Ordering};

    let ty = Oid::INT4.sql_type();
    let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let quotient = |start| call(procedure::INT4DIV, [param(start), param(start + 1)]);
    let types = vec![Some(ty.clone()); 4];
    let int = ScalarValue::integer;
    with_test_context(|context| {
        for (left, expected) in [(param(0), 14), (quotient(0), 2)] {
            let expr = call(procedure::INT4MI, [left, quotient(2)]);
            let plan = PreparedExpression::prepare(&expr, &types).unwrap();
            let values = [int(18), int(3), int(8), int(2)];
            let disconnected = AtomicBool::new(false);
            let control = ExecControl::default().with_disconnect(Some(&disconnected));
            let fetch = |i| {
                assert!(i < 2, "right argument read after disconnect");
                disconnected.store(true, Ordering::Release);
                values.get(i)
            };
            assert_eq!(
                plan.evaluate_lazy(&fetch, &context.with_control(&control)),
                Err(Error::Interrupted(ExecutionInterruption::Disconnected))
            );
            let run = |row: &[ScalarValue]| plan.evaluate_lazy(&|i| row.get(i), &context);
            assert_eq!(
                run(&[ScalarValue::NULL, int(1), int(8), int(0)]),
                Err(Error::DivisionByZero)
            );
            assert_eq!(run(&values), Ok(int(expected)));
            assert_eq!(plan.evaluate(&values, &context), Ok(int(expected)));
        }
    });
}

#[test]
fn sibling_text_calls_keep_owned_results_across_errors_and_rebinding() {
    let ty = Oid::TEXT.sql_type();
    let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let lower = call(procedure::LOWER, [param(0)]);
    let upper = call(procedure::UPPER, [param(1)]);
    let expr = call(procedure::TEXTCAT, [lower, upper]);
    let plan = PreparedExpression::prepare(&expr, &[Some(ty.clone()), Some(ty.clone())]).unwrap();
    let text = |bytes| ScalarValue::from_bytes(&ty, bytes).unwrap();
    with_test_context(|context| {
        let run = |row: &[ScalarValue]| plan.evaluate_lazy(&|i| row.get(i), &context);
        let first = run(&[
            text(b"LONG LEFT OPERAND WITH MIXED Case"),
            text(b" and a long right operand"),
        ])
        .unwrap();
        assert_eq!(run(&[ScalarValue::NULL]), Err(Error::MissingInput));
        assert_eq!(
            run(&[ScalarValue::NULL, text(b"ok")]),
            Ok(ScalarValue::NULL)
        );
        let next = [text(b"ABC"), text(b"def")];
        assert_eq!(run(&next), Ok(text(b"abcDEF")));
        assert_eq!(plan.evaluate(&next, &context), Ok(text(b"abcDEF")));
        assert_eq!(
            first,
            text(b"long left operand with mixed case AND A LONG RIGHT OPERAND")
        );
    });
}

#[test]
fn conditional_calls_only_read_the_selected_branch_and_check_between_operands() {
    use sql_function::ExecutionInterruption;
    use std::sync::atomic::{AtomicBool, Ordering};

    let ty = Oid::INT4.sql_type();
    let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let divisor = call(procedure::INT4MI, [param(2), param(3)]);
    let quotient = call(procedure::INT4DIV, [param(1), divisor]);
    let expr = PhysicalExpr::try_new(Kind::FirstNonNull {
        inputs: vec![param(0), quotient], text_type: None,
    }, ty.clone()).unwrap();
    let plan = PreparedExpression::prepare(&expr, &vec![Some(ty); 4]).unwrap();
    let int = ScalarValue::integer;
    with_test_context(|context| {
        let run = |values: &[ScalarValue]| plan.evaluate_lazy(&|slot| values.get(slot), &context);
        assert_eq!(run(&[int(7)]), Ok(int(7)));
        let values = [ScalarValue::NULL, int(18), int(8), int(2)];
        let disconnected = AtomicBool::new(false);
        let control = ExecControl::default().with_disconnect(Some(&disconnected));
        let fetch = |slot| {
            assert!(slot <= 1);
            disconnected.store(slot == 1, Ordering::Release);
            values.get(slot)
        };
        assert_eq!(
            plan.evaluate_lazy(&fetch, &context.with_control(&control)),
            Err(Error::Interrupted(ExecutionInterruption::Disconnected))
        );
        assert_eq!(run(&[ScalarValue::NULL, int(1), int(5), int(5)]), Err(Error::DivisionByZero));
        assert_eq!(run(&values), Ok(int(3)));
    });
}

#[test]
fn borrowed_text_arguments_use_current_values_after_an_error() {
    let text = Oid::TEXT.sql_type();
    let types = [text.clone(), Oid::INT4.sql_type(), Oid::INT4.sql_type()];
    let param = |slot: usize| {
        PhysicalExpr::try_new(Kind::Parameter { slot }, types[slot].clone()).unwrap()
    };
    let lower = call(procedure::LOWER, [param(0)]);
    let substring = call(procedure::SUBSTR_TEXT_INT4_INT4, [param(0), param(1), param(2)]);
    let types = types.map(Some);
    let lower = PreparedExpression::prepare(&lower, &types[..1]).unwrap();
    let substring = PreparedExpression::prepare(&substring, &types).unwrap();
    let string = |value| ScalarValue::from_bytes(&text, value).unwrap();
    let int = ScalarValue::integer;
    with_test_context(|context| {
        let mut values = [string(b"ABCDE"), int(2), int(-1)];
        assert_eq!(lower.evaluate_lazy(&|i| values.get(i), &context), Ok(string(b"abcde")));
        assert_eq!(
            substring.evaluate_lazy(&|i| values.get(i), &context),
            Err(Error::NegativeSubstringLength)
        );
        values = [string(b"changed"), int(2), int(3)];
        assert_eq!(substring.evaluate_lazy(&|i| values.get(i), &context), Ok(string(b"han")));
    });
}

#[test]
fn every_shared_parameter_is_fetched_once_even_across_word_boundaries() {
    let ty = Oid::INT4.sql_type();
    for width in [63, 64, 65, 129] {
        let mut terms = (0..width).map(|slot| {
            let value = PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone())
                .unwrap().with_memo_slot(slot);
            call(procedure::INT4PL, [value.clone(), value])
        }).collect::<Vec<_>>();
        while terms.len() > 1 {
            terms = terms.chunks(2).map(|pair| match pair {
                [one] => one.clone(),
                [a, b] => call(procedure::INT4PL, [a.clone(), b.clone()]),
                _ => unreachable!(),
            }).collect();
        }
        let plan = PreparedExpression::prepare_projection(
            &terms[0], &vec![Some(ty.clone()); width], width, &[],
        ).unwrap();
        let values = (1..=width as i32).map(ScalarValue::integer).collect::<Vec<_>>();
        with_test_context(|context| {
            let control = ExecControl::default()
                .with_memory_budget_bytes(width * size_of::<Option<ScalarValue>>() - 1);
            assert_eq!(
                plan.evaluate(&values, &context.with_control(&control)),
                Err(Error::SpillMemory)
            );
            let reads = vec![std::cell::Cell::new(0); width];
            let result = plan.evaluate_lazy(&|slot| {
                reads[slot].set(reads[slot].get() + 1);
                values.get(slot)
            }, &context);
            assert_eq!(result, Ok(ScalarValue::integer((width * (width + 1)) as i32)));
            assert!(reads.iter().all(|n| n.get() == 1));
        });
    }
}

#[test]
fn shared_parameter_values_are_local_to_each_evaluation() {
    let ty = Oid::INT4.sql_type();
    let parameter = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
    let shared = parameter(0).with_memo_slot(0);
    let quotient = call(procedure::INT4DIV, [shared.clone(), parameter(1)]);
    let expression = call(procedure::INT4PL, [quotient, shared]);
    let plan = PreparedExpression::prepare_projection(
        &expression, &[Some(ty.clone()), Some(ty)], 1, &[],
    ).unwrap();
    let int = ScalarValue::integer;
    let values = [int(18), int(3)];
    with_test_context(|context| {
        // Reentry needs a second live memo. An error in the inner
        // evaluation must release only its charge and preserve the outer value.
        let bytes = 2 * size_of::<Option<ScalarValue>>();
        let enough = ExecControl::default().with_memory_budget_bytes(bytes);
        let short = ExecControl::default().with_memory_budget_bytes(bytes - 1);
        let context = context.with_control(&enough);
        let reads = std::cell::Cell::new(0);
        let result = plan.evaluate_lazy(&|slot| {
            if slot == 0 {
                reads.set(reads.get() + 1);
            } else {
                let short_run = || plan.evaluate(&[int(10), int(2)], &context.with_control(&short));
                assert_eq!(short_run(), Err(Error::SpillMemory));
                assert_eq!(plan.evaluate(&[int(5), int(0)], &context), Err(Error::DivisionByZero));
                assert_eq!(short_run(), Err(Error::SpillMemory));
                assert_eq!(plan.evaluate(&[int(10), int(2)], &context), Ok(int(15)));
                assert_eq!(short_run(), Err(Error::SpillMemory));
            }
            values.get(slot)
        }, &context);
        assert_eq!(result, Ok(int(24)));
        assert_eq!(reads.get(), 1);
        assert_eq!(plan.evaluate(&[ScalarValue::NULL, int(1)], &context), Ok(ScalarValue::NULL));
        assert_eq!(plan.evaluate(&[int(7), int(1)], &context), Ok(int(14)));
    });
}
