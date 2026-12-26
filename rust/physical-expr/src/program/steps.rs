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

//! Ordered evaluation of reusable SQL scalars. Jump destinations and
//! scratch slots are fixed at prepare time. Values never live in the plan.

use super::{coercion::Coercion, InputValue, ProjectionMemo, Call, Error, EvalContext, Kind, Operand, PhysicalExpr, ScalarValue, SqlType, ValueCheck};
use std::sync::Arc;

struct NativeTest {
    comparison: crate::PreparedComparison,
    left: SqlType,
    right: SqlType,
}

enum Step {
    NativeCompare { slot: usize, test: Box<NativeTest> },
    Recall { slot: usize, memo: usize, target: usize },
    Remember { slot: usize, memo: usize },
    Load(usize, Operand),
    Assign(usize, ValueCheck),
    Convert(usize, Box<Coercion>),
    NullTest { slot: usize, ty: SqlType, negated: bool },
    Not(usize),
    TestTruth { slot: usize, expected: values::Truth, negated: bool },
    JumpNull { slot: usize, negated: bool, target: usize },
    TakeNext(usize),
    MinMax {
        slot: usize,
        ty: SqlType,
        collation: Option<charset::TextCollation>,
        prefer: std::cmp::Ordering,
    },
    Bool { slot: usize, input: usize, decisive: bool, target: usize },
    Check(usize),
    Direct(usize, Call),
    Apply(usize, Arc<sql_function::FunctionInfo>, Operand),
    Invoke(usize, Arc<sql_function::FunctionInfo>, usize),
    Compare { subject: usize, argument: usize, function: Arc<sql_function::FunctionInfo> },
    NullIf { slot: usize, function: Arc<sql_function::FunctionInfo> },
    JumpUnlessTrue { slot: usize, target: usize },
    Jump(usize),
}

#[derive(Default)]
struct Builder {
    code: Vec<Step>,
    width: usize,
}

impl Builder {
    // Entry checks precede the first operation. An uninterrupted chain
    // of child calls also needs just one check. Keep periodic checks
    // inside wide expressions even when the caller throttles probes.
    fn check(&mut self, index: usize) {
        if index == 0 && matches!(self.code.last(), None | Some(Step::Check(_))) {
            return;
        }
        self.code.push(Step::Check(index));
    }

    // Each subtree leaves one value above its live siblings. Alternative
    // branches reuse that slot, regardless of the number of CASE arms.
    fn lower(&mut self, expr: &PhysicalExpr, base: usize) -> Option<()> {
        if let Some(memo) = expr.projection_slot() {
            // An occurrence in a skipped branch cannot initialize the slot.
            // Only jump over this subtree when an earlier occurrence ran.
            let entry = self.code.len();
            self.code.push(Step::Recall { slot: base, memo, target: 0 });
            self.emit(expr, base)?;
            self.code.push(Step::Remember { slot: base, memo });
            self.code[entry] = Step::Recall { slot: base, memo, target: self.code.len() };
            Some(())
        } else {
            self.emit(expr, base)
        }
    }

    fn compare(
        &mut self, predicate: &crate::PreparedSubjectComparison, subject: usize, argument: usize,
    ) -> Option<()> {
        // A coercion of the subject may fail before the argument is read.
        // Keep that ordering in the tree for comparisons with a cast.
        if predicate.cast.is_some() {
            return None;
        }
        let crate::PreparedComparison::Catalog(function) = &predicate.comparison else {
            return None;
        };
        self.code.push(Step::Compare { subject, argument, function: function.clone() });
        Some(())
    }

    // The first term initializes the running result. Keep it, including NULL,
    // until a decisive term ends the list (false for AND, true for OR).
    fn boolean_list(
        &mut self, base: usize, count: usize, decisive: bool,
        mut emit: impl FnMut(&mut Self, usize, usize) -> Option<()>,
    ) -> Option<()> {
        if count == 0 {
            return None;
        }
        let mut exits = Vec::with_capacity(count);
        for index in 0..count {
            if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                self.check(index);
            }
            let input = base + usize::from(index != 0);
            emit(self, index, input)?;
            exits.push((self.code.len(), input));
            self.code.push(Step::Jump(0));
        }
        let target = self.code.len();
        for (exit, input) in exits {
            self.code[exit] = Step::Bool { slot: base, input, decisive, target };
        }
        Some(())
    }

    fn emit(&mut self, expr: &PhysicalExpr, base: usize) -> Option<()> {
        self.width = self.width.max(base + 1);
        match expr.kind() {
            Kind::Input(_) | Kind::OuterInput(_) | Kind::Constant(_) | Kind::Parameter { .. } => self.code.push(Step::Load(base, Operand::leaf(expr)?)),
            Kind::Call { arguments, function, .. } => {
                if !arguments.is_empty() {
                    self.check(0);
                }
                // Short leaf calls can borrow all their inputs. Only
                // the result needs a slot in the enclosing expression.
                if arguments.len() <= 2 {
                    if let Some(call) = Call::bind(function, arguments) {
                        self.code.push(Step::Direct(base, call));
                        return Some(());
                    }
                }
                // Finish the left expression before fetching a simple
                // right operand. No copy or extra stack slot is needed.
                if let [left, right] = arguments.as_ref() {
                    if let Some(operand) = Operand::bind(right) {
                        self.lower(left, base)?;
                        self.code.push(Step::Apply(base, function.clone(), operand));
                        return Some(());
                    }
                }
                for (index, child) in arguments.iter().enumerate() {
                    if index > 0 && index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                        self.check(index);
                    }
                    self.lower(child, base + index)?;
                }
                self.code.push(Step::Invoke(base, function.clone(), arguments.len()));
            }
            Kind::IsNull(input) | Kind::IsNotNull(input) => {
                self.lower(input, base)?;
                self.code.push(Step::NullTest {
                    slot: base,
                    ty: input.result_type().clone(),
                    negated: matches!(expr.kind(), Kind::IsNotNull(_)),
                });
            }
            Kind::Not(input) if input.result_type().oid() == sql_types::Oid::BOOL => {
                self.lower(input, base)?;
                self.code.push(Step::Not(base));
            }
            Kind::IsTruth { input, expected, negated } if input.result_type().oid() == sql_types::Oid::BOOL => {
                self.lower(input, base)?;
                self.code.push(Step::TestTruth { slot: base, expected: *expected, negated: *negated });
            }
            Kind::MinMax { inputs, greatest, collation }
                if !inputs.is_empty() && expr.result_type().oid() != sql_types::Oid::RECORD_ARRAY =>
            {
                use std::cmp::Ordering;
                let ty = expr.result_type();
                let prefer = if *greatest { Ordering::Greater } else { Ordering::Less };
                for (index, input) in inputs.iter().enumerate() {
                    if input.result_type() != ty {
                        return None;
                    }
                    if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                        self.check(index);
                    }
                    self.lower(input, base + usize::from(index != 0))?;
                    if index != 0 {
                        self.code.push(Step::MinMax {
                            slot: base, ty: ty.clone(), collation: *collation, prefer,
                        });
                    }
                }
            }
            Kind::FirstNonNull { inputs, text_type: None } if !inputs.is_empty() => {
                let mut exits = Vec::new();
                for (index, term) in inputs.iter().enumerate() {
                    if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                        self.check(index);
                    }
                    self.lower(term, base)?;
                    if index + 1 < inputs.len() {
                        exits.push(self.code.len());
                        self.code.push(Step::Jump(0));
                    }
                }
                for exit in exits {
                    self.code[exit] = Step::JumpNull { slot: base, negated: true, target: self.code.len() };
                }
            }
            Kind::And(inputs) | Kind::Or(inputs) => {
                let decisive = matches!(expr.kind(), Kind::Or(_));
                self.boolean_list(base, inputs.len(), decisive, |builder, index, slot| {
                    let term = &inputs[index];
                    if term.result_type().oid() != sql_types::Oid::BOOL {
                        return None;
                    }
                    builder.lower(term, slot)
                })?;
            }
            Kind::In { index: None, operator: crate::PreparedComparison::Catalog(function), input, members, all } => {
                self.lower(input, base)?;
                let skip = self.code.len();
                self.code.push(Step::Jump(0));
                self.boolean_list(base + 1, members.len(), !*all, |builder, index, slot| {
                    builder.lower(&members[index], slot)?;
                    builder.code.push(Step::Compare { subject: base, argument: slot, function: function.clone() });
                    Some(())
                })?;
                self.code.push(Step::TakeNext(base));
                self.code[skip] = Step::JumpNull { slot: base, negated: false, target: self.code.len() };
            }
            Kind::Between { operators, input, lower, upper, negated } => {
                self.lower(input, base)?;
                self.boolean_list(base + 1, 2, *negated, |builder, index, slot| {
                    let bound = if index == 0 { lower } else { upper };
                    builder.lower(bound, slot)?;
                    builder.compare(&operators[index], base, slot)
                })?;
                self.code.push(Step::TakeNext(base));
            }
            Kind::AssignSqlValue { input, target } if input.result_type() == target => {
                self.lower(input, base)?;
                self.code.push(Step::Assign(base, ValueCheck::bind(target)));
            }
            Kind::NativeCompare(op, collation, left, right) => {
                if matches!(left.kind(), Kind::Record { .. }) && matches!(right.kind(), Kind::Record { .. }) {
                    return None;
                }
                self.lower(left, base)?;
                // Only null-safe equality needs its right operand for a NULL left input.
                let guard = (*op != sql_types::postgres::Comparison::NullSafeEq).then(|| {
                    let guard = self.code.len();
                    self.code.push(Step::Jump(0));
                    guard
                });
                self.lower(right, base + 1)?;
                let test = NativeTest {
                    comparison: crate::PreparedComparison::Native(*op, *collation),
                    left: left.result_type().clone(),
                    right: right.result_type().clone(),
                };
                self.code.push(Step::NativeCompare { slot: base, test: Box::new(test) });
                if let Some(guard) = guard {
                    self.code[guard] = Step::JumpNull { slot: base, negated: false, target: self.code.len() };
                }
            }
            Kind::NullIf(crate::PreparedComparison::Catalog(function), left, right) => {
                self.lower(left, base)?;
                self.lower(right, base + 1)?;
                self.code.push(Step::NullIf { slot: base, function: function.clone() });
            }
            Kind::Case { selector, arms, otherwise, text_type: None } => {
                // Preserve the selector until a matching branch has been chosen.
                let test = base + usize::from(selector.is_some());
                if let Some(selector) = selector {
                    self.lower(&selector.input, base)?;
                }
                let mut exits = Vec::with_capacity(arms.len());
                for (index, (condition, result)) in arms.iter().enumerate() {
                    if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                        self.check(index);
                    }
                    self.lower(condition, test)?;
                    if let Some(selector) = selector {
                        self.compare(selector.comparisons.get(index)?, base, test)?;
                    } else {
                        // Other truth conversions stay in the tree.
                        condition.result_type().signed_bounds()?;
                    }
                    let guard = self.code.len();
                    self.code.push(Step::Jump(0));
                    self.lower(result, base)?;
                    exits.push(self.code.len());
                    self.code.push(Step::Jump(0));
                    self.code[guard] = Step::JumpUnlessTrue {
                        slot: test,
                        target: self.code.len(),
                    };
                }
                if let Some(otherwise) = otherwise {
                    self.lower(otherwise, base)?;
                } else {
                    self.code.push(Step::Load(base, Operand::Literal(ScalarValue::NULL)));
                }
                for exit in exits {
                    self.code[exit] = Step::Jump(self.code.len());
                }
            }
            _ => {
                let (input, coercion) = Coercion::bind(expr)?;
                self.lower(input, base)?;
                self.code.push(Step::Convert(base, Box::new(coercion)));
            }
        }
        Some(())
    }
}

pub(crate) struct Steps {
    code: Box<[Step]>,
    width: usize,
}

impl Steps {
    pub(super) fn compile(root: &PhysicalExpr) -> Option<Self> {
        let mut builder = Builder::default();
        builder.lower(root, 0)?;
        Some(Self { code: builder.code.into_boxed_slice(), width: builder.width })
    }

    pub(super) fn retained_bytes(&self) -> usize {
        std::mem::size_of_val(self.code.as_ref()) + self.code.iter().map(|step| match step {
            Step::Direct(_, call) => call.retained_bytes(),
            Step::Convert(..) => size_of::<Coercion>(),
            Step::NativeCompare { .. } => std::mem::size_of::<NativeTest>(),
            _ => 0,
        }).sum::<usize>()
    }

    pub(super) fn run<'a, V: InputValue>(
        &'a self,
        input: impl Fn(&'a Operand) -> Result<V, Error>,
        context: &EvalContext<'_>,
        projection: Option<&ProjectionMemo>,
    ) -> Result<ScalarValue, Error> {
        let run = |slots: &mut [ScalarValue]| {
            let mut pc = 0;
            while let Some(step) = self.code.get(pc) {
                pc += 1;
                match step {
                    Step::Recall { slot, memo, target } => {
                        if let Some(values) = projection {
                            let values = values.borrow();
                            if let Some(value) = values.get(*memo).ok_or(Error::InvalidRow)? {
                                slots[*slot] = value.clone();
                                pc = *target;
                            }
                        }
                    }
                    Step::Remember { slot, memo } => {
                        if let Some(values) = projection {
                            values.borrow_mut()[*memo] = Some(slots[*slot].clone());
                        }
                    }
                    Step::NativeCompare { slot, test } => {
                        let right = std::mem::replace(&mut slots[*slot + 1], ScalarValue::NULL);
                        slots[*slot] = test.comparison.test(
                            &slots[*slot], right, &test.left, &test.right, *context,
                        )?.into();
                    }
                    Step::Compare { subject, argument, function } => {
                        let value = function.invoke_binary(&slots[*subject], &slots[*argument], &context.functions)?;
                        slots[*argument] = value.truth()?.into();
                    }
                    Step::NullIf { slot, function } => {
                        let (left, right) = (&slots[*slot], &slots[*slot + 1]);
                        if !left.is_null() && !right.is_null()
                            && function.invoke_binary(left, right, &context.functions)?.truth()? == values::Truth::True
                        {
                            slots[*slot] = ScalarValue::NULL;
                        }
                    }
                    Step::Jump(target) => pc = *target,
                    Step::JumpUnlessTrue { slot, target } => {
                        if slots[*slot].as_i64()?.unwrap_or(0) == 0 {
                            pc = *target;
                        }
                    }
                    Step::NullTest { slot, ty, negated } => {
                        slots[*slot] = ScalarValue::boolean(slots[*slot].view(ty)?.is_null() ^ negated);
                    }
                    Step::MinMax { slot, ty, collation, prefer } => {
                        let best = &slots[*slot];
                        let next = &slots[*slot + 1];
                        if !next.is_null() && (best.is_null()
                            || crate::evaluate::compare_choice(next.view(ty)?, best.view(ty)?, *collation)? == *prefer)
                        {
                            slots[*slot] = std::mem::replace(&mut slots[*slot + 1], ScalarValue::NULL);
                        }
                    }
                    Step::TakeNext(slot) => {
                        slots[*slot] = std::mem::replace(&mut slots[*slot + 1], ScalarValue::NULL);
                    }
                    Step::JumpNull { slot, negated, target } => {
                        if slots[*slot].is_null() ^ negated {
                            pc = *target;
                        }
                    }
                    Step::TestTruth { slot, expected, negated } => {
                        let actual = slots[*slot].truth()?;
                        slots[*slot] = ScalarValue::boolean((actual == *expected) ^ negated);
                    }
                    Step::Not(slot) => {
                        if let Some(value) = slots[*slot].as_i64()? {
                            slots[*slot] = ScalarValue::boolean(value == 0);
                        }
                    }
                    Step::Bool { slot, input, decisive, target } => {
                        match slots[*input].as_i64()? {
                            Some(value) if (value != 0) == *decisive => {
                                slots[*slot] = ScalarValue::boolean(*decisive);
                                pc = *target;
                            }
                            None => slots[*slot] = ScalarValue::NULL,
                            _ => {}
                        }
                    }
                    Step::Convert(slot, coercion) => {
                        let value = std::mem::replace(&mut slots[*slot], ScalarValue::NULL);
                        slots[*slot] = coercion.apply(value, context)?;
                    }
                    Step::Assign(slot, target) => {
                        let value = std::mem::replace(&mut slots[*slot], ScalarValue::NULL);
                        slots[*slot] = target.assign(value, context)?;
                    }
                    Step::Check(index) => context.check_iteration(*index)?,
                    Step::Load(slot, operand) => slots[*slot] = input(operand)?.materialize(),
                    Step::Direct(slot, call) => slots[*slot] = call.invoke(&input, context)?,
                    Step::Apply(slot, function, right) => {
                        let left = &mut slots[*slot];
                        *left = function.invoke_binary(left, &*input(right)?, &context.functions)?;
                    }
                    Step::Invoke(slot, function, arity) => {
                        slots[*slot] = function.invoke(&slots[*slot..slot + arity], &context.functions)?;
                    }
                }
            }
            Ok(std::mem::replace(&mut slots[0], ScalarValue::NULL))
        };
        // One binary call's worth of scratch fits on the stack. Wider
        // plans borrow execution-local storage, including on error paths.
        let width = self.width;
        if width <= 2 {
            return run(&mut [const { ScalarValue::NULL }; 2]);
        }
        context.state.with_arguments(0, |slots| {
            slots.resize_with(width, || ScalarValue::NULL);
            run(slots)
        })
    }
}
