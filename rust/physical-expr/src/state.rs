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

//! Execution-local temporary values. A program has at most one live range
//! of result slots. Reentrant SQL borrows another empty buffer, with no
//! outstanding RefCell borrow across a callback.

use crate::{Error, EvalContext, ScalarValue};
use sql_function::ExecutionControl;
use std::cell::{Cell, OnceCell, RefCell};

#[derive(Default)]
pub struct ExpressionState {
    pub(super) array_membership: crate::postgres::ArrayMembership,
    pub(super) scratch: Scratch,
    // Prepared expressions and row projections borrow the same empty buffer.
    // Only the current evaluation owns its initialized results.
    memo: RefCell<Vec<OnceCell<ScalarValue>>>,
    live_bytes: Cell<usize>,
}

#[derive(Default)]
pub(super) struct Scratch {
    values: RefCell<Vec<ScalarValue>>,
    capacity_hint: usize,
}

impl Scratch {
    pub(super) fn new(capacity_hint: usize) -> Self {
        Self {
            capacity_hint,
            ..Self::default()
        }
    }

    pub(super) fn run(
        &self,
        width: usize,
        context: &EvalContext<'_>,
        run: impl FnOnce(&mut [ScalarValue]) -> Result<ScalarValue, Error>,
    ) -> Result<ScalarValue, Error> {
        let mut slots = Slots::acquire(width, self.capacity_hint, &self.values, context, || {
            ScalarValue::NULL
        })?;
        run(slots.as_mut_slice())
    }
}

// Recall skips a subtree once it has published a result. SQL NULL is a
// result too, so only a branch we have not visited leaves its cell empty.
pub(super) type ProjectionMemo<'a> = Slots<'a, OnceCell<ScalarValue>>;

impl<'a> ProjectionMemo<'a> {
    #[inline]
    pub(super) fn open(count: usize, context: &EvalContext<'a>) -> Result<Option<Self>, Error> {
        if count == 0 {
            return Ok(None);
        }
        Self::acquire(count, count, &context.state.memo, context, OnceCell::new).map(Some)
    }

    #[inline]
    pub(super) fn cells(&self) -> &[OnceCell<ScalarValue>] {
        match &self.storage {
            Storage::One(value) => std::slice::from_ref(value),
            Storage::Buffer { values, .. } => values,
        }
    }
}

/// A row can hold a single shared result directly. Larger programs take
/// an empty buffer from the execution, never another row's live values.
/// Both layouts charge the same budget for the lifetime of the slots.
pub(super) struct Slots<'a, T> {
    storage: Storage<'a, T>,
    live: &'a Cell<usize>,
}

enum Storage<'a, T> {
    One(T),
    Buffer {
        values: Vec<T>,
        pool: &'a RefCell<Vec<T>>,
    },
}

impl<'a, T> Slots<'a, T> {
    #[inline]
    fn acquire(
        width: usize,
        hint: usize,
        pool: &'a RefCell<Vec<T>>,
        context: &EvalContext<'a>,
        initial: impl Fn() -> T,
    ) -> Result<Self, Error> {
        let live = &context.state.live_bytes;
        let available = context
            .control
            .memory_budget_bytes()
            .saturating_sub(live.get())
            / size_of::<T>();
        if width > available {
            return Err(Error::SpillMemory);
        }
        let storage = if width == 1 {
            Storage::One(initial())
        } else {
            // A narrower program must work even if another program cannot fit.
            let mut values = pool.take();
            let reserve = if hint <= available {
                width.max(hint)
            } else {
                width
            };
            values
                .try_reserve_exact(reserve)
                .map_err(|_| Error::SpillMemory)?;
            values.resize_with(width, initial);
            Storage::Buffer { values, pool }
        };
        live.set(live.get() + width * size_of::<T>());
        Ok(Self { storage, live })
    }

    fn as_mut_slice(&mut self) -> &mut [T] {
        match &mut self.storage {
            Storage::One(value) => std::slice::from_mut(value),
            Storage::Buffer { values, .. } => values,
        }
    }
}

impl<T> Drop for Slots<'_, T> {
    fn drop(&mut self) {
        let bytes = size_of_val(self.as_mut_slice());
        self.live.set(self.live.get() - bytes);
        if let Storage::Buffer { values, pool } = &mut self.storage {
            values.clear();
            pool.replace(std::mem::take(values));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        tests::bound_call as call, with_test_context, InputSlot, PhysicalExpr, PhysicalExprKind,
    };
    use sql_function::test_support::{counts, reset_counts, Counts};
    use sql_types::{postgres::builtins::procedure, Oid};

    #[test]
    fn parameter_calls_observe_binding_order_nulls_and_errors() {
        let parameter = |slot| {
            PhysicalExpr::try_new(PhysicalExprKind::Parameter { slot }, Oid::INT4.sql_type())
                .unwrap()
        };
        let divide = |a, b| call(procedure::INT4DIV, [parameter(a), parameter(b)]);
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
    fn parameter_calls_check_for_cancellation_before_invoking_the_function() {
        use crate::ExecControl;
        use sql_function::ExecutionInterruption;
        let parameter = PhysicalExpr::try_new(
            PhysicalExprKind::Parameter { slot: 0 },
            Oid::TEXT.sql_type(),
        )
        .unwrap();
        let lower = call(procedure::LOWER, [parameter]);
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

    fn scratch(state: &ExpressionState) -> (*const ScalarValue, usize) {
        let buffer = state.scratch.values.borrow();
        assert!(buffer.is_empty());
        (buffer.as_ptr(), buffer.capacity())
    }

    #[test]
    fn scans_prepare_once_and_reuse_argument_storage() {
        reset_counts();
        let text = Oid::TEXT.sql_type();
        let integer = Oid::INT4.sql_type();
        let lower = call(
            procedure::LOWER,
            [PhysicalExpr::input(InputSlot(0), text.clone())],
        );
        let plus = call(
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
            let first = scratch(context.state);
            // Both short calls can borrow every argument from the input.
            assert_eq!(first.1, 0);
            assert_eq!(counts().invoke, 2);
            for _ in 1..1024 {
                evaluate(&row);
            }
            row[0] = ScalarValue::NULL;
            assert_eq!(
                lower.evaluate_with_context(&row, context),
                Ok(ScalarValue::NULL)
            );
            assert_eq!(scratch(context.state), first);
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
            procedure::SUBSTR_TEXT_INT4_INT4,
            [
                PhysicalExpr::input(InputSlot(0), text.clone()),
                start,
                PhysicalExpr::input(InputSlot(1), integer),
            ],
        );
        let lower = call(procedure::LOWER, [substring]);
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
                let first_buffers = scratch(first.state);
                assert_eq!(
                    evaluate(second, long, 4095)
                        .unwrap()
                        .as_bytes()
                        .unwrap()
                        .unwrap(),
                    vec![b'x'; 4095]
                );
                assert_ne!(first_buffers, scratch(second.state));
                assert_eq!(
                    evaluate(first, short, 2).unwrap().as_bytes().unwrap(),
                    Some(&b"bc"[..])
                );
                assert_eq!(scratch(first.state), first_buffers);
            })
        });
    }

    #[test]
    fn nested_input_readers_share_a_budget_and_recover_after_exhaustion() {
        let text = Oid::TEXT.sql_type();
        let number = |n| PhysicalExpr::constant(ScalarValue::integer(n), Oid::INT4.sql_type());
        let substring = call(
            procedure::SUBSTR_TEXT_INT4_INT4,
            [
                PhysicalExpr::input(InputSlot(0), text.clone()),
                number(2),
                number(3),
            ],
        );
        let value = |bytes: &[u8]| ScalarValue::from_bytes(&text, bytes).unwrap();
        let source = [value(b"ABCDE")];
        with_test_context(|context| {
            let eval = |slots| {
                let control = crate::ExecControl::default()
                    .with_memory_budget_bytes(slots * size_of::<ScalarValue>());
                let context = context.with_control(&control);
                substring.evaluate_with_input(
                    |_| substring.evaluate_with_context(&source, context),
                    &[],
                    context,
                )
            };
            assert_eq!(eval(5), Err(Error::SpillMemory));
            assert_eq!(eval(6), Ok(value(b"CD")));
            assert_eq!(eval(2), Err(Error::SpillMemory));
            assert_eq!(eval(6), Ok(value(b"CD")));
        });
    }

    #[test]
    fn deepest_legal_expression_executes_and_rebinds() {
        let text = Oid::TEXT.sql_type();
        let mut expr = PhysicalExpr::input(InputSlot(0), text.clone());
        for _ in 1..crate::expression::MAX_DEPTH {
            expr = call(procedure::LOWER, [expr]);
        }
        with_test_context(|context| {
            let value = |bytes: &[u8]| ScalarValue::from_bytes(&text, bytes).unwrap();
            assert_eq!(
                expr.evaluate_with_context(&[value(b"ABC")], context),
                Ok(value(b"abc"))
            );
            assert_eq!(
                expr.evaluate_with_context(&[ScalarValue::NULL], context),
                Ok(ScalarValue::NULL)
            );
        });
    }
}
