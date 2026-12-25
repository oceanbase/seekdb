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

//! Repeated evaluation of a bound SQL scalar without an input row.
//! Keep only the expression and its parameter contract. Services, interrupt
//! probes and scratch space belong to the execution that supplies the values.

use crate::workspace::Evaluation;
use crate::{Error, EvalContext, PhysicalExpr, PhysicalExprKind as Kind, ScalarValue};
use sql_types::postgres::routines::{routine, Volatility};
use sql_types::SqlType;
use std::{ops::Range, sync::Arc};

pub struct PreparedExpression {
    root: Arc<PhysicalExpr>,
    // Eager callers must validate all supplied slots, including unused ones.
    parameters: Box<[ValueCheck]>,
    evaluation: EvaluationPlan,
}

// Resolve signed bounds for parameter loads and same-type assignments
// once. Integer width alone does not distinguish booleans and object IDs.
enum ValueCheck {
    Signed(i64, i64),
    Declared(SqlType),
}

impl ValueCheck {
    fn bind(ty: &SqlType) -> Self {
        match ty.signed_bounds() {
            Some((low, high)) => Self::Signed(low, high),
            None => Self::Declared(ty.clone()),
        }
    }

    // Only prepared assignments with identical source and target types reach here.
    #[inline]
    fn assign(&self, value: ScalarValue, context: &EvalContext<'_>) -> Result<ScalarValue, Error> {
        match self {
            Self::Signed(..) => {
                self.validate(&value)?;
                Ok(value)
            }
            Self::Declared(ty) => crate::assignment::apply(value, ty, ty, context),
        }
    }

    #[inline(always)]
    fn validate(&self, value: &ScalarValue) -> Result<(), values::Error> {
        match self {
            Self::Signed(low, high) => match value.as_i64()? {
                Some(n) if n < *low || n > *high => Err(values::Error::TypeMismatch),
                _ => Ok(()),
            },
            Self::Declared(ty) => value.validate_type(ty),
        }
    }
}

// Bind each intermediate result to a reusable slot for the duration of a scalar.
// Leave all other operations and their short-circuit rules to the tree.
enum EvaluationPlan {
    Call(Call, Option<Range<usize>>),
    AssignCall(Call, ValueCheck),
    Steps { code: Box<[Step]>, slots: usize },
    Tree { memo_slots: usize },
}

enum Operand {
    // Lazy loads check the current payload at the point of use.
    Parameter(usize, ValueCheck),
    Literal(ScalarValue),
}

impl Operand {
    fn bind(expr: &PhysicalExpr) -> Option<Self> {
        match expr.kind() {
            Kind::Parameter { slot } => {
                Some(Self::Parameter(*slot, ValueCheck::bind(expr.result_type())))
            }
            Kind::Constant(value) => Some(Self::Literal(value.clone())),
            _ => None,
        }
    }

    #[inline]
    fn get<'a>(
        &'a self,
        input: &impl Fn(usize, &ValueCheck) -> Result<&'a ScalarValue, Error>,
    ) -> Result<&'a ScalarValue, Error> {
        match self {
            Self::Parameter(slot, check) => input(*slot, check),
            Self::Literal(value) => Ok(value),
        }
    }
}

struct Call {
    function: Arc<sql_function::FunctionInfo>,
    arguments: Box<[Operand]>,
}

enum Step {
    Load(usize, Operand),
    Assign(usize, ValueCheck),
    NullTest { slot: usize, ty: SqlType, negated: bool },
    Not(usize),
    Bool { slot: usize, input: usize, decisive: bool, target: usize },
    Check(usize),
    Direct(usize, Call),
    Apply(usize, Arc<sql_function::FunctionInfo>, Operand),
    Invoke(usize, Arc<sql_function::FunctionInfo>, usize),
    JumpUnlessTrue { slot: usize, target: usize },
    Jump(usize),
}

impl EvaluationPlan {
    fn prepare(root: &PhysicalExpr) -> Self {
        // Entry checks precede the first operation. An uninterrupted chain
        // of child calls also needs just one check. Keep periodic checks
        // inside wide expressions even when the caller throttles probes.
        fn check(steps: &mut Vec<Step>, index: usize) {
            if index == 0 && matches!(steps.last(), None | Some(Step::Check(_))) {
                return;
            }
            steps.push(Step::Check(index));
        }

        // Each subtree leaves one value above its live siblings. Alternative
        // branches reuse that slot, regardless of the number of CASE arms.
        fn lower(
            expr: &PhysicalExpr,
            steps: &mut Vec<Step>,
            base: usize,
            width: &mut usize,
        ) -> Option<()> {
            if base >= EvalContext::CHECK_INTERVAL {
                return None;
            }
            *width = (*width).max(base + 1);
            match expr.kind() {
                Kind::Constant(_) | Kind::Parameter { .. } => steps.push(Step::Load(base, Operand::bind(expr)?)),
                Kind::Call { arguments, function, .. } => {
                    if !arguments.is_empty() {
                        check(steps, 0);
                    }
                    // Short leaf calls can borrow all their inputs. Only
                    // the result needs a slot in the enclosing expression.
                    if arguments.len() <= 2 {
                        if let Some(call) = Call::bind(function, arguments) {
                            steps.push(Step::Direct(base, call));
                            return Some(());
                        }
                    }
                    // Finish the left expression before fetching a simple
                    // right operand. No copy or extra stack slot is needed.
                    if let [left, right] = arguments.as_ref() {
                        if let Some(operand) = Operand::bind(right) {
                            lower(left, steps, base, width)?;
                            steps.push(Step::Apply(base, function.clone(), operand));
                            return Some(());
                        }
                    }
                    for (index, child) in arguments.iter().enumerate() {
                        lower(child, steps, base + index, width)?;
                    }
                    steps.push(Step::Invoke(base, function.clone(), arguments.len()));
                }
                Kind::IsNull(input) | Kind::IsNotNull(input) => {
                    lower(input, steps, base, width)?;
                    steps.push(Step::NullTest {
                        slot: base,
                        ty: input.result_type().clone(),
                        negated: matches!(expr.kind(), Kind::IsNotNull(_)),
                    });
                }
                Kind::Not(input) if input.result_type().oid() == sql_types::Oid::BOOL => {
                    lower(input, steps, base, width)?;
                    steps.push(Step::Not(base));
                }
                Kind::And(inputs) | Kind::Or(inputs) if !inputs.is_empty() => {
                    // The first operand initializes the running result. Keep
                    // it (including NULL) while evaluating the remaining terms.
                    let decisive = matches!(expr.kind(), Kind::Or(_));
                    let mut exits = Vec::with_capacity(inputs.len());
                    for (index, term) in inputs.iter().enumerate() {
                        if term.result_type().oid() != sql_types::Oid::BOOL {
                            return None;
                        }
                        if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                            check(steps, index);
                        }
                        let input = base + usize::from(index != 0);
                        lower(term, steps, input, width)?;
                        exits.push(steps.len());
                        steps.push(Step::Bool { slot: base, input, decisive, target: 0 });
                    }
                    let end = steps.len();
                    for exit in exits {
                        if let Step::Bool { target, .. } = &mut steps[exit] {
                            *target = end;
                        }
                    }
                }
                Kind::AssignSqlValue { input, target } if input.result_type() == target => {
                    lower(input, steps, base, width)?;
                    steps.push(Step::Assign(base, ValueCheck::bind(target)));
                }
                Kind::Case { selector: None, arms, otherwise, text_type: None } => {
                    let mut exits = Vec::with_capacity(arms.len());
                    for (index, (condition, result)) in arms.iter().enumerate() {
                        if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                            check(steps, index);
                        }
                        // Boolean and signed guards use the same three-way
                        // test. Other truth conversions stay in the tree.
                        condition.result_type().signed_bounds()?;
                        lower(condition, steps, base, width)?;
                        let guard = steps.len();
                        steps.push(Step::Jump(0));
                        lower(result, steps, base, width)?;
                        exits.push(steps.len());
                        steps.push(Step::Jump(0));
                        steps[guard] = Step::JumpUnlessTrue {
                            slot: base,
                            target: steps.len(),
                        };
                    }
                    if let Some(otherwise) = otherwise {
                        lower(otherwise, steps, base, width)?;
                    } else {
                        steps.push(Step::Load(base, Operand::Literal(ScalarValue::NULL)));
                    }
                    for exit in exits {
                        steps[exit] = Step::Jump(steps.len());
                    }
                }
                _ => return None,
            }
            Some(())
        }
        // A direct call can write an assignment destination without an
        // intermediate stack. Apply the destination policy after evaluation.
        let input = match root.kind() {
            Kind::AssignSqlValue { input, .. } => input.as_ref(),
            _ => root,
        };
        if let Kind::Call { arguments, function, .. } = input.kind() {
            if arguments.len() <= EvalContext::CHECK_INTERVAL {
                if let Some(call) = Call::bind(function, arguments) {
                    return match root.kind() {
                        Kind::AssignSqlValue { target, .. } => Self::AssignCall(call, ValueCheck::bind(target)),
                        _ => Self::Call(call, PhysicalExpr::parameter_range(arguments)),
                    };
                }
            }
        } else if matches!(root.kind(), Kind::Constant(_) | Kind::Parameter { .. }) {
            return Self::Tree { memo_slots: 0 };
        }
        let mut steps = Vec::new();
        let mut width = 0;
        if lower(root, &mut steps, 0, &mut width).is_some() {
            Self::Steps { code: steps.into_boxed_slice(), slots: width }
        } else {
            Self::Tree { memo_slots: 0 }
        }
    }
}

impl PreparedExpression {
    /// Accept only immutable, row-independent operations over built-in types.
    pub fn prepare(root: &Arc<PhysicalExpr>, types: &[Option<SqlType>]) -> Option<Self> {
        Self::prepare_projection(root, types, 0)
    }

    /// A one-column projection may contain shared immutable subexpressions.
    /// Its layout belongs to the plan. Cached values belong to a single row.
    pub fn prepare_projection(
        root: &Arc<PhysicalExpr>, types: &[Option<SqlType>], memo_slots: usize,
    ) -> Option<Self> {
        // A comparison can hide a procedure and an implicit cast. Admit
        // only built-ins whose volatility is known without a session.
        fn immutable(function: &sql_function::FunctionInfo) -> bool {
            routine(function.oid())
                .is_some_and(|routine| routine.volatility == Volatility::Immutable)
        }
        fn comparison(operator: &crate::PreparedComparison) -> bool {
            match operator {
                crate::PreparedComparison::Native(..) => true,
                crate::PreparedComparison::Catalog(function) => immutable(function),
                crate::PreparedComparison::UserComparison(_) => false,
            }
        }
        fn subject(operator: &crate::PreparedSubjectComparison) -> bool {
            comparison(&operator.comparison) && operator.cast.as_ref().is_none_or(|cast| {
                cast.target.builtin().is_some() && cast.function.as_deref().is_none_or(immutable)
            })
        }
        fn supported(
            node: &PhysicalExpr,
            types: &[Option<SqlType>],
            memo_slots: usize,
        ) -> bool {
            if node.projection_slot().is_some_and(|slot| slot >= memo_slots)
                || node.result_type().builtin().is_none()
            {
                return false;
            }
            match node.kind() {
                Kind::Parameter { slot } => {
                    return types.get(*slot).and_then(Option::as_ref) == Some(node.result_type());
                }
                Kind::Call {
                    volatility: Volatility::Immutable,
                    ..
                } if !node.returns_set() => {}
                Kind::Case { selector: Some(selector), .. }
                    if selector.comparisons.iter().all(subject) => {}
                Kind::Between { operators, .. } if operators.iter().all(subject) => {}
                Kind::NullIf(operator, ..) | Kind::In { operator, .. }
                    if comparison(operator) => {}
                Kind::AssignSqlValue { input, target } if input.result_type() == target => {}
                Kind::Constant(_)
                | Kind::NativeCompare(..)
                | Kind::MinMax { .. }
                | Kind::Case { selector: None, .. }
                | Kind::FirstNonNull { .. }
                | Kind::And(_)
                | Kind::Or(_)
                | Kind::Not(_)
                | Kind::Truth(_)
                | Kind::IsTruth { .. }
                | Kind::IsNull(_)
                | Kind::IsNotNull(_)
                | Kind::BinaryCast { .. }
                | Kind::CastInteger { .. } => {}
                _ => return false,
            }
            let mut valid = true;
            node.kind().visit_children(|child| {
                valid = valid && supported(child, types, memo_slots);
            });
            valid
        }

        // PhysicalExpr already bounds depth and total nodes. A polling
        // interval is not a limit on the number of branches in a scalar.
        if memo_slots > crate::expression::MAX_EVALUATION_NODES || !supported(root, types, memo_slots) {
            return None;
        }
        Some(Self {
            root: root.clone(),
            parameters: types.iter().map(|ty| ty.as_ref().map(ValueCheck::bind)).collect::<Option<_>>()?,
            evaluation: if memo_slots == 0 {
                EvaluationPlan::prepare(root)
            } else {
                // The tree evaluates shared nodes lazily, including under CASE.
                EvaluationPlan::Tree { memo_slots }
            },
        })
    }

    pub fn retained_bytes(&self) -> usize {
        let steps = match &self.evaluation {
            EvaluationPlan::Call(call, _) | EvaluationPlan::AssignCall(call, _) => call.retained_bytes(),
            EvaluationPlan::Steps { code, .. } => std::mem::size_of_val(code.as_ref())
                + code.iter().map(|step| match step {
                    Step::Direct(_, call) => call.retained_bytes(),
                    _ => 0,
                }).sum::<usize>(),
            EvaluationPlan::Tree { .. } => 0,
        };
        self.root.retained_bytes() + std::mem::size_of_val(self.parameters.as_ref()) + steps
    }

    /// Fetch and validate parameters as the ordinary executor reaches them.
    pub fn evaluate_lazy<'a>(
        &self,
        fetch: &'a dyn Fn(usize) -> Option<&'a ScalarValue>,
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        context.check_iteration(0)?;
        let input = |slot, check: &ValueCheck| -> Result<&ScalarValue, Error> {
            let value = fetch(slot).ok_or(Error::MissingInput)?;
            check.validate(value)?;
            Ok(value)
        };
        match &self.evaluation {
            EvaluationPlan::Call(call, _) => call.invoke(input, context),
            EvaluationPlan::AssignCall(call, target) => {
                target.assign(call.invoke(input, context)?, context)
            }
            EvaluationPlan::Steps { code, slots } => Self::run_steps(code, *slots, input, context),
            EvaluationPlan::Tree { memo_slots } => {
                self.evaluate_tree(*memo_slots, &[], Some(fetch), context)
            }
        }
    }

    fn evaluate_tree<'a>(
        &self,
        memo_slots: usize,
        values: &[ScalarValue],
        fetch: Option<&'a dyn Fn(usize) -> Option<&'a ScalarValue>>,
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        if let Kind::Constant(value) = self.root.kind() {
            return Ok(value.clone());
        }
        let memo = (memo_slots != 0).then(|| std::cell::RefCell::new(vec![None; memo_slots]));
        let evaluation = match fetch {
            Some(fetch) => Evaluation::Parameters(fetch, memo.as_ref()),
            None => memo.as_ref().map_or(Evaluation::Standalone, Evaluation::Projection),
        };
        self.root.eval(&|_, _| Err(Error::MissingInput), values, context, evaluation)
    }

    pub fn evaluate(
        &self,
        values: &[ScalarValue],
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        context.check_iteration(0)?;
        if values.len() != self.parameters.len() {
            return Err(Error::MissingInput);
        }
        for (index, (value, check)) in values.iter().zip(&self.parameters).enumerate() {
            if index >= EvalContext::CHECK_INTERVAL {
                context.check_iteration(index)?;
            }
            check.validate(value)?;
        }
        match &self.evaluation {
            EvaluationPlan::Call(call, Some(range)) => {
                Ok(call.function.invoke(&values[range.clone()], &context.functions)?)
            }
            EvaluationPlan::Call(call, None) => call.invoke(|i, _| Ok(&values[i]), context),
            EvaluationPlan::AssignCall(call, target) => {
                target.assign(call.invoke(|i, _| Ok(&values[i]), context)?, context)
            }
            EvaluationPlan::Steps { code, slots } => Self::run_steps(code, *slots, |i, _| Ok(&values[i]), context),
            EvaluationPlan::Tree { memo_slots } => self.evaluate_tree(*memo_slots, values, None, context),
        }
    }

    fn run_steps<'a>(
        steps: &'a [Step],
        width: usize,
        input: impl Fn(usize, &ValueCheck) -> Result<&'a ScalarValue, Error>,
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        let run = |slots: &mut [ScalarValue]| {
            let mut pc = 0;
            while let Some(step) = steps.get(pc) {
                pc += 1;
                match step {
                    Step::Jump(target) => pc = *target,
                    Step::JumpUnlessTrue { slot, target } => {
                        if slots[*slot].as_i64()?.unwrap_or(0) == 0 {
                            pc = *target;
                        }
                    }
                    Step::NullTest { slot, ty, negated } => {
                        slots[*slot] = ScalarValue::boolean(slots[*slot].view(ty)?.is_null() ^ negated);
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
                    Step::Assign(slot, target) => {
                        let value = std::mem::replace(&mut slots[*slot], ScalarValue::NULL);
                        slots[*slot] = target.assign(value, context)?;
                    }
                    Step::Check(index) => context.check_iteration(*index)?,
                    Step::Load(slot, operand) => slots[*slot] = operand.get(&input)?.clone(),
                    Step::Direct(slot, call) => slots[*slot] = call.invoke(&input, context)?,
                    Step::Apply(slot, function, right) => {
                        let left = &mut slots[*slot];
                        *left = function.invoke_binary(left, right.get(&input)?, &context.functions)?;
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
        if width <= 2 {
            return run(&mut [const { ScalarValue::NULL }; 2]);
        }
        context.state.with_arguments(0, |slots| {
            slots.resize_with(width, || ScalarValue::NULL);
            run(slots)
        })
    }
}

impl Call {
    // Resolve literals and parameter indices once. The values of parameters
    // remain invocation-local and are fetched strictly in SQL argument order.
    fn bind(
        function: &Arc<sql_function::FunctionInfo>,
        arguments: &[Arc<PhysicalExpr>],
    ) -> Option<Self> {
        let arguments = arguments.iter().map(|arg| Operand::bind(arg)).collect::<Option<Box<[_]>>>()?;
        Some(Self { function: function.clone(), arguments })
    }

    fn retained_bytes(&self) -> usize {
        std::mem::size_of_val(self.arguments.as_ref())
    }

    #[inline]
    fn invoke<'a>(
        &'a self,
        input: impl Fn(usize, &ValueCheck) -> Result<&'a ScalarValue, Error>,
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        let functions = &context.functions;
        match self.arguments.as_ref() {
            [] => Ok(self.function.invoke(&[], functions)?),
            [one] => Ok(self.function.invoke(std::slice::from_ref(one.get(&input)?), functions)?),
            [a, b] => Ok(self.function.invoke_binary(a.get(&input)?, b.get(&input)?, functions)?),
            args => context.state.with_arguments(0, |values| {
                for arg in args {
                    values.push(arg.get(&input)?.clone());
                }
                Ok(self.function.invoke(values, functions)?)
            }),
        }
    }
}
