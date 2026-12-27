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

mod compile;

use super::{
    array::{Constructor, PartialArray},
    coercion::Coercion,
    comparison::{Choice, RowPair},
    operation::Operation,
    Call, Error, EvalContext, Frame, InputValue, Operand, ScalarValue, SqlType, ValueCheck,
};
use crate::SubjectCast;
use std::sync::Arc;
use values::Truth;

enum ComparisonInput {
    Slot(usize),
    Leaf(Operand),
}

impl ComparisonInput {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::Slot(_) => 0,
            Self::Leaf(arg) => arg.retained_bytes(),
        }
    }
}

struct ComparisonTest {
    input: ComparisonInput,
    comparison: crate::PreparedComparison,
    left: SqlType,
    right: SqlType,
}

impl ComparisonTest {
    #[inline]
    fn check<'a, V: InputValue<'a>, E>(
        &'a self,
        left: usize,
        slots: &mut [ScalarValue],
        input: &impl Fn(&'a Operand) -> Result<V, E>,
        context: &EvalContext<'_>,
        skip_nulls: bool,
    ) -> Result<Truth, Error>
    where
        Error: From<E>,
    {
        let (computed, leaf);
        let right = match &self.input {
            ComparisonInput::Slot(index) => {
                computed = std::mem::replace(&mut slots[*index], ScalarValue::NULL);
                &computed
            }
            ComparisonInput::Leaf(operand) => {
                leaf = input(operand)?;
                &*leaf
            }
        };
        let left = &slots[left];
        if skip_nulls && (left.is_null() || right.is_null()) {
            return Ok(Truth::Unknown);
        }
        self.comparison.test(left, right, &self.left, &self.right, context)
    }
}

struct Extremum {
    input: ComparisonInput,
    ty: SqlType,
    collation: Option<charset::TextCollation>,
    prefer: std::cmp::Ordering,
}

impl Extremum {
    #[inline]
    fn prefers(&self, next: &ScalarValue, best: &ScalarValue) -> Result<bool, Error> {
        Ok(!next.is_null()
            && (best.is_null()
                || crate::evaluate::compare_choice(
                    next.view(&self.ty)?,
                    best.view(&self.ty)?,
                    self.collation,
                )? == self.prefer))
    }
}

enum Step {
    Compare {
        left: usize,
        output: usize,
        test: Box<ComparisonTest>,
    },
    CastSubject {
        source: usize,
        output: usize,
        ty: SqlType,
        cast: Arc<SubjectCast>,
    },
    NullIf {
        slot: usize,
        test: Box<ComparisonTest>,
    },
    Truth(usize, SqlType),
    Membership {
        slot: usize,
        table: Arc<crate::IntegerMembership>,
        all: bool,
    },
    Validate(usize, SqlType),
    RowPair {
        slot: usize,
        pair: Box<RowPair>,
        target: usize,
    },
    Choose {
        slot: usize,
        op: Arc<Choice>,
        index: usize,
    },
    Text(usize, SqlType, charset::TextCollation),
    Xor {
        slot: usize,
        target: usize,
    },
    Fail(Box<Error>),
    BeginArray(Box<Constructor>),
    Append(usize),
    FinishArray(usize),
    Bound {
        array: usize,
        key: usize,
        target: usize,
    },
    Subscript {
        array: usize,
        keys: usize,
        storage: sql_types::Oid,
        spec: sql_types::postgres::ArraySubscripts,
    },
    JsonSubscript(usize),
    Operation {
        base: usize,
        count: usize,
        operation: Box<Operation>,
    },
    Recall {
        slot: usize,
        memo: usize,
        target: usize,
    },
    Remember {
        slot: usize,
        memo: usize,
    },
    Load(usize, Operand),
    Assign(usize, ValueCheck),
    Convert(usize, Box<Coercion>),
    NullTest {
        slot: usize,
        ty: SqlType,
        negated: bool,
    },
    Not(usize),
    TestTruth {
        slot: usize,
        expected: values::Truth,
        negated: bool,
    },
    JumpNull {
        slot: usize,
        negated: bool,
        target: usize,
    },
    TakeNext(usize),
    MinMax {
        slot: usize,
        choice: Box<Extremum>,
    },
    Bool {
        slot: usize,
        input: usize,
        decisive: bool,
        target: usize,
    },
    Check(usize),
    Direct(usize, Call),
    Compose(usize, Box<super::Composition>),
    Apply(usize, Arc<sql_function::FunctionInfo>, Operand),
    Invoke(usize, Arc<sql_function::FunctionInfo>, usize),
    JumpUnlessTrue {
        slot: usize,
        target: usize,
    },
    Jump(usize),
}

pub(crate) struct Steps {
    code: Box<[Step]>,
    pub(super) width: usize,
}

impl Steps {
    pub(super) fn retained_bytes(&self) -> usize {
        std::mem::size_of_val(self.code.as_ref())
            + self
                .code
                .iter()
                .map(|step| match step {
                    Step::Direct(_, call) => call.retained_bytes(),
                    Step::Compose(_, pair) => pair.retained_bytes(),
                    Step::Load(_, arg) | Step::Apply(_, _, arg) => arg.retained_bytes(),
                    Step::Convert(..) => size_of::<Coercion>(),
                    Step::Compare { test, .. } | Step::NullIf { test, .. } => {
                        size_of::<ComparisonTest>() + test.input.retained_bytes()
                    }
                    Step::MinMax { choice, .. } => {
                        size_of::<Extremum>() + choice.input.retained_bytes()
                    }
                    Step::Fail(..) => size_of::<Error>(),
                    Step::BeginArray(plan) => {
                        size_of::<Constructor>() + size_of_val(plan.inputs.as_ref())
                    }
                    Step::RowPair { .. } => size_of::<RowPair>(),
                    Step::Choose { op, index: 0, .. } => {
                        size_of::<Choice>() + size_of_val(op.types.as_ref())
                    }
                    Step::Operation { operation, .. } => operation.retained_bytes(),
                    _ => 0,
                })
                .sum::<usize>()
    }

    pub(super) fn run<'a, V: InputValue<'a>, E>(
        &'a self,
        input: impl Fn(&'a Operand) -> Result<V, E>,
        context: &EvalContext<'_>,
        frame: Frame<'_>,
    ) -> Result<ScalarValue, Error>
    where
        Error: From<E>,
    {
        let local;
        let projection = match frame {
            Frame::Local(0) => None,
            Frame::Local(count) => {
                local = super::ProjectionMemo::open(count, context)?;
                local.as_ref()
            }
            Frame::Projection(memo) => Some(memo),
            Frame::Row(row) => row.memo.as_ref(),
        }
        .map(super::ProjectionMemo::cells);
        let mut arrays = Vec::new();
        let mut run = |slots: &mut [ScalarValue]| {
            let mut pc = 0;
            while let Some(step) = self.code.get(pc) {
                pc += 1;
                match step {
                    Step::Recall { slot, memo, target } => {
                        if let Some(values) = projection {
                            let cell = values.get(*memo).ok_or(Error::InvalidRow)?;
                            if let Some(value) = cell.get() {
                                slots[*slot] = value.clone();
                                pc = *target;
                            }
                        }
                    }
                    Step::Remember { slot, memo } => {
                        if let Some(values) = projection {
                            let cell = values.get(*memo).ok_or(Error::InvalidRow)?;
                            cell.set(slots[*slot].clone())
                                .map_err(|_| Error::InvalidProgram)?;
                        }
                    }
                    Step::Compare { left, output, test } => {
                        slots[*output] = test.check(*left, slots, &input, context, false)?.into();
                    }
                    Step::CastSubject {
                        source,
                        output,
                        ty,
                        cast,
                    } => {
                        let left = &slots[*source];
                        slots[*output] = match &cast.function {
                            Some(function) => {
                                function.invoke(std::slice::from_ref(left), &context.functions)?
                            }
                            None => sql_function::conversion::convert_value(
                                &context.functions,
                                left.clone(),
                                ty,
                                &cast.target,
                            )?,
                        };
                    }
                    Step::NullIf { slot, test } => {
                        // NULL prevents the equality call, never either input.
                        if test.check(*slot, slots, &input, context, true)? == Truth::True {
                            slots[*slot] = ScalarValue::NULL;
                        }
                    }
                    Step::Membership { slot, table, all } => {
                        slots[*slot] = table.probe(&slots[*slot], *all, context)?;
                    }
                    Step::Choose { slot, op, index } => op.consider(&mut slots[*slot..], *index)?,
                    Step::Validate(slot, ty) => {
                        slots[*slot].view(ty)?;
                    }
                    Step::RowPair { slot, pair, target } => {
                        if pair.decisive(&mut slots[*slot..])? {
                            pc = *target;
                        }
                    }
                    Step::Truth(slot, ty) => slots[*slot] = slots[*slot].view(ty)?.truth()?.into(),
                    Step::Text(slot, ty, collation) => {
                        let value = std::mem::replace(&mut slots[*slot], ScalarValue::NULL);
                        slots[*slot] = crate::evaluate::text_result(value, ty, Some(*collation))?;
                    }
                    Step::Xor { slot, target } => match slots[*slot + 1].truth()? {
                        Truth::Unknown => {
                            slots[*slot] = ScalarValue::NULL;
                            pc = *target;
                        }
                        Truth::True => slots[*slot] = slots[*slot].truth()?.negated().into(),
                        Truth::False => {}
                    },
                    Step::Fail(error) => return Err(*error.clone()),
                    Step::BeginArray(plan) => arrays.push(PartialArray::new(plan)),
                    Step::Append(slot) => arrays
                        .last_mut()
                        .ok_or(Error::InvalidProgram)?
                        .push(&slots[*slot])?,
                    Step::FinishArray(slot) => {
                        slots[*slot] = arrays.pop().ok_or(Error::InvalidProgram)?.finish()?;
                    }
                    Step::JsonSubscript(slot) => {
                        slots[*slot] =
                            crate::json_subscript::read(&slots[*slot], &slots[*slot + 1])?;
                    }
                    Step::Bound { array, key, target } => {
                        if slots[*key].as_i64()?.is_none() {
                            slots[*array] = ScalarValue::NULL;
                            pc = *target;
                        }
                    }
                    Step::Subscript {
                        array,
                        keys,
                        storage,
                        spec,
                    } => {
                        let mut values = [0; 2 * sql_types::postgres::Array::MAX_DIMENSIONS];
                        let values = values.get_mut(..*keys).ok_or(Error::InvalidProgram)?;
                        for (i, value) in values.iter_mut().enumerate() {
                            *value = slots[*array + 1 + i]
                                .as_i64()?
                                .ok_or(Error::InvalidProgram)?;
                        }
                        slots[*array] =
                            crate::subscript::read(&slots[*array], *storage, spec, values)?;
                    }
                    Step::Operation {
                        base,
                        count,
                        operation,
                    } => {
                        slots[*base] =
                            operation.apply(&mut slots[*base..*base + *count], context)?;
                    }
                    Step::Jump(target) => pc = *target,
                    Step::JumpUnlessTrue { slot, target } => {
                        if slots[*slot].as_i64()?.unwrap_or(0) == 0 {
                            pc = *target;
                        }
                    }
                    Step::NullTest { slot, ty, negated } => {
                        slots[*slot] =
                            ScalarValue::boolean(slots[*slot].view(ty)?.is_null() ^ negated);
                    }
                    Step::MinMax { slot, choice } => match &choice.input {
                        ComparisonInput::Slot(index) => {
                            if choice.prefers(&slots[*index], &slots[*slot])? {
                                slots[*slot] =
                                    std::mem::replace(&mut slots[*index], ScalarValue::NULL);
                            }
                        }
                        ComparisonInput::Leaf(operand) => {
                            let next = input(operand)?;
                            if choice.prefers(&next, &slots[*slot])? {
                                slots[*slot] = next.materialize();
                            }
                        }
                    },
                    Step::TakeNext(slot) => {
                        slots[*slot] = std::mem::replace(&mut slots[*slot + 1], ScalarValue::NULL);
                    }
                    Step::JumpNull {
                        slot,
                        negated,
                        target,
                    } => {
                        if slots[*slot].is_null() ^ negated {
                            pc = *target;
                        }
                    }
                    Step::TestTruth {
                        slot,
                        expected,
                        negated,
                    } => {
                        let actual = slots[*slot].truth()?;
                        slots[*slot] = ScalarValue::boolean((actual == *expected) ^ negated);
                    }
                    Step::Not(slot) => {
                        if let Some(value) = slots[*slot].as_i64()? {
                            slots[*slot] = ScalarValue::boolean(value == 0);
                        }
                    }
                    Step::Bool {
                        slot,
                        input,
                        decisive,
                        target,
                    } => match slots[*input].as_i64()? {
                        Some(value) if (value != 0) == *decisive => {
                            slots[*slot] = ScalarValue::boolean(*decisive);
                            pc = *target;
                        }
                        None => slots[*slot] = ScalarValue::NULL,
                        _ => {}
                    },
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
                    Step::Direct(slot, call) => slots[*slot] = call.invoke(&input, context, Ok)?,
                    Step::Compose(slot, pair) => slots[*slot] = pair.invoke(&input, context)?,
                    Step::Apply(slot, function, right) => {
                        let left = &mut slots[*slot];
                        *left =
                            function.invoke_binary(left, &*input(right)?, &context.functions)?;
                    }
                    Step::Invoke(slot, function, arity) => {
                        slots[*slot] =
                            function.invoke(&slots[*slot..slot + arity], &context.functions)?;
                    }
                }
            }
            Ok(std::mem::replace(&mut slots[0], ScalarValue::NULL))
        };
        // One binary call's worth of scratch fits on the stack. Wider
        // plans borrow execution-local storage, including on error paths.
        let width = self.width;
        let result = if width <= 2 {
            run(&mut [const { ScalarValue::NULL }; 2])
        } else {
            let scratch = match frame {
                Frame::Row(row) => row.scratch,
                _ => &context.state.scratch,
            };
            scratch.run(width, context, run)
        };
        result.map_err(|error| {
            arrays
                .iter()
                .rev()
                .fold(error, |e, array| array.element_error(e))
        })
    }
}
