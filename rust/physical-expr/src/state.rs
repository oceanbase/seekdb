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

//! A site's arguments live only during one invocation. Take the empty buffer
//! out before descending so a nested call can borrow its own slots freely.

use crate::{Error, EvalContext, PhysicalExpr, ScalarValue};
use sql_function::FunctionInfo;
use std::{cell::RefCell, sync::Arc};

#[derive(Default)]
pub struct ExpressionState {
    pub(super) array_membership: crate::postgres::ArrayMembership,
    arguments: RefCell<Vec<Vec<ScalarValue>>>,
}

impl ExpressionState {
    pub(super) fn invoke<'a>(
        &self,
        site: usize,
        function: &FunctionInfo,
        arguments: &'a [Arc<PhysicalExpr>],
        evaluate: impl Fn(&'a Arc<PhysicalExpr>) -> Result<ScalarValue, Error>,
        context: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        self.with_arguments(site, |values| {
            values.reserve(arguments.len());
            for (index, argument) in arguments.iter().enumerate() {
                context.check_iteration(index)?;
                values.push(evaluate(argument)?);
            }
            Ok(function.invoke(values, &context.functions)?)
        })
    }

    pub(super) fn with_arguments(
        &self,
        site: usize,
        run: impl FnOnce(&mut Vec<ScalarValue>) -> Result<ScalarValue, Error>,
    ) -> Result<ScalarValue, Error> {
        let mut values = {
            let mut slots = self.arguments.borrow_mut();
            if slots.len() <= site {
                slots.resize_with(site + 1, Vec::new);
            }
            std::mem::take(&mut slots[site])
        };
        let result = run(&mut values);
        // Drop owned strings and decimals on both success and failure.
        values.clear();
        self.arguments.borrow_mut()[site] = values;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_call, with_test_context, InputSlot, PhysicalExprKind};
    use sql_function::test_support::{counts, reset_counts, Counts};
    use sql_types::{postgres::builtins::procedure, Oid};

    fn call<const N: usize>(
        site: usize,
        oid: Oid,
        arguments: [Arc<PhysicalExpr>; N],
    ) -> Arc<PhysicalExpr> {
        let mut node = test_call(oid, arguments);
        let PhysicalExprKind::Call {
            site: index,
            function,
            ..
        } = &mut node
        else {
            unreachable!()
        };
        *index = site;
        let result = function.description().return_type.clone();
        PhysicalExpr::try_new(node, result).unwrap()
    }

    #[test]
    fn parameter_calls_observe_binding_order_nulls_and_errors() {
        let parameter = |slot| {
            PhysicalExpr::try_new(PhysicalExprKind::Parameter { slot }, Oid::INT4.sql_type())
                .unwrap()
        };
        let divide = |a, b| call(0, procedure::INT4DIV, [parameter(a), parameter(b)]);
        let quotient = divide(1, 2);
        let int = ScalarValue::integer;
        with_test_context(|context| {
            let eval = |expr: &PhysicalExpr, args: &[ScalarValue]| {
                expr.evaluate_without_row(args, context)
            };
            let args = [int(36), int(12), int(3), int(2)];
            assert_eq!(eval(&quotient, &args), Ok(int(4)));
            assert_eq!(eval(&divide(2, 1), &args), Ok(int(0)));
            assert_eq!(eval(&divide(1, 1), &args), Ok(int(1)));
            assert_eq!(eval(&divide(1, 3), &args), Ok(int(6)));
            assert_eq!(eval(&quotient, &args[..2]), Err(Error::MissingInput));
            assert_eq!(
                eval(&quotient, &[int(0), ScalarValue::NULL, int(0)]),
                Ok(ScalarValue::NULL)
            );
            assert_eq!(
                eval(&quotient, &[int(0), int(5), int(0)]),
                Err(Error::DivisionByZero)
            );
            assert_eq!(eval(&quotient, &[int(0), int(6), int(2)]), Ok(int(3)));
        });
    }

    #[test]
    fn prepared_comparisons_preserve_null_short_circuiting_and_error_order() {
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
        use sql_types::postgres::Comparison;
        let ty = Oid::INT4.sql_type();
        let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
        let divide = call(0, procedure::INT4DIV, [param(1), param(2)]);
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
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
        let ty = Oid::INT4.sql_type();
        let types = [Some(ty.clone()), Some(ty.clone())];
        let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
        let int = ScalarValue::integer;
        for slot in [0, 63, 64] {
            let twice = call(0, procedure::INT4PL, [param(0), param(0)]).with_memo_slot(slot);
            let divide = call(1, procedure::INT4DIV, [twice.clone(), param(1)]);
            let total = call(2, procedure::INT4PL, [divide, twice]);
            assert!(PreparedExpression::prepare_projection(&total, &types, slot).is_none());
            let plan = PreparedExpression::prepare_projection(&total, &types, slot + 1).unwrap();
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
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
        let int = Oid::INT4.sql_type();
        let flag = Oid::BOOL.sql_type();
        let param = |slot, ty| PhysicalExpr::try_new(Kind::Parameter { slot }, ty).unwrap();
        let x = param(1, int.clone());
        let shared = call(0, procedure::INT4PL, [x.clone(), x]).with_memo_slot(0);
        let case = PhysicalExpr::try_new(
            Kind::Case {
                selector: None,
                arms: vec![(param(0, flag.clone()), shared.clone())],
                otherwise: Some(PhysicalExpr::constant(ScalarValue::integer(1), int.clone())),
                text_type: None,
            },
            int.clone(),
        ).unwrap();
        let root = call(1, procedure::INT4PL, [case, shared]);
        let plan = PreparedExpression::prepare_projection(&root, &[Some(flag), Some(int)], 1).unwrap();
        with_test_context(|context| {
            for (selected, expected) in [(false, 7), (true, 12)] {
                let args = [ScalarValue::boolean(selected), ScalarValue::integer(3)];
                assert_eq!(plan.evaluate_lazy(&|i| args.get(i), &context), Ok(ScalarValue::integer(expected)));
            }
        });
    }

    #[test]
    fn prepared_boolean_lists_stop_at_a_decisive_input_even_after_null() {
        use crate::{PhysicalExprKind as Kind, PreparedExpression};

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
        use crate::{PhysicalExprKind as Kind, PreparedExpression};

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
        use crate::{CaseSelector, PhysicalExprKind as Kind, PreparedComparison, PreparedExpression};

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
            otherwise: Some(call(0, procedure::INT4DIV, [literal(30), param(1)])),
            text_type: None,
        };
        let case = prepare(choice(eq.clone()), ty.clone()).unwrap();
        assert!(prepare(choice(PreparedComparison::UserComparison(Oid(99_999))), ty.clone()).is_none());
        let null_if = prepare(Kind::NullIf(eq.clone(), param(0), param(1)), ty.clone()).unwrap();
        let member = prepare(Kind::In {
            index: None, operator: eq.clone(), input: param(0), members: vec![literal(3), param(1)], all: false,
        }, Oid::BOOL.sql_type()).unwrap();
        let members = vec![literal(3)];
        let index = crate::IntegerMembership::prepare(Oid(99_999), &members).unwrap();
        assert!(prepare(Kind::In {
            index: Some(index), operator: eq, input: param(0), members, all: false,
        }, Oid::BOOL.sql_type()).is_none());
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
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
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
        use crate::{PhysicalExprKind as Kind, PreparedComparison, PreparedExpression};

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
    fn least_and_greatest_ignore_nulls_but_evaluate_all_operands() {
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
        let ty = Oid::INT4.sql_type();
        let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
        let int = ScalarValue::integer;
        let missing = ScalarValue::NULL;
        let args = [Some(ty.clone()), Some(ty.clone()), Some(ty.clone())];
        with_test_context(|context| {
            for greatest in [false, true] {
                let quotient = call(0, procedure::INT4DIV, [param(1), param(2)]);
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
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
        let ty = Oid::INT4.sql_type();
        let types = [Oid::BOOL.sql_type(), Oid::BOOL.sql_type(), ty.clone(), ty.clone()];
        let param = |slot: usize| {
            PhysicalExpr::try_new(Kind::Parameter { slot }, types[slot].clone()).unwrap()
        };
        let int = ScalarValue::integer;
        let literal = |v| PhysicalExpr::constant(int(v), ty.clone());
        let divide = call(0, procedure::INT4DIV, [literal(60), param(2)]);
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
        let expr = call(1, procedure::INT4PL, [literal(3), case]);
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
        use crate::PhysicalExprKind as Kind;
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
                    let plan = crate::PreparedExpression::prepare(&expr, &[]).unwrap();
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
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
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
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
        let types = [Oid::INT2.sql_type(), Oid::INT4.sql_type()];
        let arg = |slot: usize| PhysicalExpr::try_new(
            Kind::Parameter { slot }, types[slot].clone(),
        ).unwrap();
        let expr = call(0, procedure::INT24LT, [arg(0), arg(1)]);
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
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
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
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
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
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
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
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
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
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
        let ty = Oid::INT4.sql_type();
        let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
        let guard = PhysicalExpr::try_new(Kind::IsNull(param(0)), Oid::BOOL.sql_type()).unwrap();
        let divide = call(0, procedure::INT4DIV, [param(1), param(2)]);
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
        use crate::{ExecControl, PhysicalExprKind as Kind, PreparedExpression};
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
        use crate::{ExecControl, PreparedExpression};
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
        use crate::{ExecControl, PreparedExpression};
        use sql_function::ExecutionInterruption;
        let ty = Oid::INT4.sql_type();
        let param = |slot| PhysicalExpr::try_new(
            PhysicalExprKind::Parameter { slot }, ty.clone(),
        ).unwrap();
        let sum = call(0, procedure::INT4PL, [param(1), param(1)]);
        let nested = call(1, procedure::INT4DIV, [sum, param(0)]);
        let direct = call(0, procedure::INT4DIV, [param(0), param(1)]);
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
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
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
                let expr = call(0, procedure::INT4DIV, args);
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
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
        let ty = Oid::INT4.sql_type();
        let types = [ty.clone(), ty.clone(), Oid::BOOL.sql_type(), ty.clone(), ty.clone(), ty.clone()];
        let param = |slot: usize| {
            PhysicalExpr::try_new(Kind::Parameter { slot }, types[slot].clone()).unwrap()
        };
        // A / (B / (CASE WHEN flag THEN C / D ELSE E END))
        let inner = call(0, procedure::INT4DIV, [param(3), param(4)]);
        let choice = PhysicalExpr::try_new(
            Kind::Case {
                selector: None,
                arms: vec![(param(2), inner)],
                otherwise: Some(param(5)),
                text_type: None,
            },
            ty,
        ).unwrap();
        let right = call(1, procedure::INT4DIV, [param(1), choice]);
        let expr = call(2, procedure::INT4DIV, [param(0), right]);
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
    fn nested_calls_read_the_right_operand_after_the_left_result() {
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
        let ty = Oid::INT4.sql_type();
        let param = |slot| PhysicalExpr::try_new(Kind::Parameter { slot }, ty.clone()).unwrap();
        let left = call(0, procedure::INT4DIV, [param(0), param(1)]);
        let expr = call(1, procedure::INT4DIV, [left, param(2)]);
        let types = [Some(ty.clone()), Some(ty.clone()), Some(ty)];
        let plan = PreparedExpression::prepare(&expr, &types).unwrap();
        let int = ScalarValue::integer;
        with_test_context(|context| {
            let run = |values: &[ScalarValue]| plan.evaluate_lazy(&|i| values.get(i), &context);
            assert_eq!(run(&[int(24), int(0)]), Err(Error::DivisionByZero));
            assert_eq!(run(&[ScalarValue::NULL, int(2)]), Err(Error::MissingInput));
            assert_eq!(run(&[int(24), int(2), int(3)]), Ok(int(4)));
            assert_eq!(run(&[int(24), int(3), int(0)]), Err(Error::DivisionByZero));
            assert_eq!(run(&[int(12), int(3), int(2)]), Ok(int(2)));
        });
    }

    #[test]
    fn borrowed_text_arguments_use_current_values_after_an_error() {
        use crate::{PhysicalExprKind as Kind, PreparedExpression};
        let text = Oid::TEXT.sql_type();
        let types = [text.clone(), Oid::INT4.sql_type(), Oid::INT4.sql_type()];
        let param = |slot: usize| {
            PhysicalExpr::try_new(Kind::Parameter { slot }, types[slot].clone()).unwrap()
        };
        let lower = call(0, procedure::LOWER, [param(0)]);
        let substring = call(1, procedure::SUBSTR_TEXT_INT4_INT4, [param(0), param(1), param(2)]);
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
    fn parameter_calls_check_for_cancellation_before_invoking_the_function() {
        use crate::ExecControl;
        use sql_function::ExecutionInterruption;
        let parameter = PhysicalExpr::try_new(
            PhysicalExprKind::Parameter { slot: 0 },
            Oid::TEXT.sql_type(),
        )
        .unwrap();
        let lower = call(0, procedure::LOWER, [parameter]);
        with_test_context(|context| {
            let control = ExecControl::default().with_cancellation_probe(&|_| true);
            let result =
                lower.evaluate_without_row(&[ScalarValue::NULL], context.with_control(&control));
            assert_eq!(
                result,
                Err(Error::Interrupted(ExecutionInterruption::Cancelled))
            );
        });
    }

    fn buffers(state: &ExpressionState) -> Vec<(*const ScalarValue, usize)> {
        state
            .arguments
            .borrow()
            .iter()
            .map(|arguments| {
                assert!(arguments.is_empty());
                (arguments.as_ptr(), arguments.capacity())
            })
            .collect()
    }

    #[test]
    fn scans_prepare_once_and_reuse_argument_storage() {
        reset_counts();
        let text = Oid::TEXT.sql_type();
        let integer = Oid::INT4.sql_type();
        let lower = call(
            0,
            procedure::LOWER,
            [PhysicalExpr::input(InputSlot(0), text.clone())],
        );
        let plus = call(
            1,
            procedure::INT4PL,
            [
                PhysicalExpr::input(InputSlot(1), integer.clone()),
                PhysicalExpr::constant(ScalarValue::integer(1), integer),
            ],
        );
        assert_eq!(
            counts(),
            Counts {
                prepare: 2,
                lookup: 2,
                invoke: 0
            }
        );
        with_test_context(|context| {
            let mut row = [
                ScalarValue::from_bytes(&text, b"NAME").unwrap(),
                ScalarValue::integer(1),
            ];
            let evaluate = |row: &[ScalarValue]| {
                assert_eq!(
                    lower
                        .evaluate_with_context(row, context)
                        .unwrap()
                        .as_bytes()
                        .unwrap(),
                    Some(&b"name"[..])
                );
                assert_eq!(
                    plus.evaluate_with_context(row, context)
                        .unwrap()
                        .as_i64()
                        .unwrap(),
                    Some(2)
                );
            };
            evaluate(&row);
            let first = buffers(context.state);
            assert_eq!(first.len(), 2);
            assert_eq!(counts().invoke, 2);
            for _ in 1..1024 {
                evaluate(&row);
            }
            row[0] = ScalarValue::NULL;
            assert_eq!(
                lower.evaluate_with_context(&row, context),
                Ok(ScalarValue::NULL)
            );
            assert_eq!(buffers(context.state), first);
            assert_eq!(
                counts(),
                Counts {
                    prepare: 2,
                    lookup: 2,
                    invoke: 2048
                }
            );
        });
    }

    #[test]
    fn nested_calls_release_arguments_after_errors_and_isolate_executions() {
        let text = Oid::TEXT.sql_type();
        let integer = Oid::INT4.sql_type();
        let start = PhysicalExpr::constant(ScalarValue::integer(2), integer.clone());
        let substring = call(
            0,
            procedure::SUBSTR_TEXT_INT4_INT4,
            [
                PhysicalExpr::input(InputSlot(0), text.clone()),
                start,
                PhysicalExpr::input(InputSlot(1), integer),
            ],
        );
        let lower = call(1, procedure::LOWER, [substring]);
        let short = ScalarValue::from_bytes(&text, b"ABCD").unwrap();
        let long = ScalarValue::from_bytes(&text, &vec![b'X'; 4096]).unwrap();
        with_test_context(|first| {
            with_test_context(|second| {
                let evaluate = |context, input, length| {
                    lower.evaluate_with_context(&[input, ScalarValue::integer(length)], context)
                };
                assert_eq!(
                    evaluate(first, short.clone(), -1),
                    Err(Error::NegativeSubstringLength)
                );
                let first_buffers = buffers(first.state);
                assert_eq!(
                    evaluate(second, long, 4095)
                        .unwrap()
                        .as_bytes()
                        .unwrap()
                        .unwrap(),
                    vec![b'x'; 4095]
                );
                assert_ne!(first_buffers, buffers(second.state));
                assert_eq!(
                    evaluate(first, short, 2).unwrap().as_bytes().unwrap(),
                    Some(&b"bc"[..])
                );
                assert_eq!(buffers(first.state), first_buffers);
            })
        });
    }
}
