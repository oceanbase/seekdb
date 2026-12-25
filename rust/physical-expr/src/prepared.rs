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

mod steps;

#[cfg(test)]
mod tests;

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
    Steps(steps::Program),
    Tree { memo_slots: usize },
}

enum Operand {
    // Lazy loads check the current payload at the point of use.
    Parameter(usize, ValueCheck),
    Literal(ScalarValue),
}

impl Operand {
    fn bind(expr: &PhysicalExpr) -> Option<Self> {
        if expr.projection_slot().is_some() {
            return None;
        }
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

impl EvaluationPlan {
    fn prepare(root: &PhysicalExpr, memo_slots: usize) -> Self {
        if memo_slots == 0 {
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
        }
        match steps::Program::compile(root, memo_slots) {
            Some(program) => Self::Steps(program),
            None => Self::Tree { memo_slots },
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
                Kind::NullIf(operator, ..) | Kind::In { index: None, operator, .. }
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
            evaluation: EvaluationPlan::prepare(root, memo_slots),
        })
    }

    pub fn retained_bytes(&self) -> usize {
        let steps = match &self.evaluation {
            EvaluationPlan::Call(call, _) | EvaluationPlan::AssignCall(call, _) => call.retained_bytes(),
            EvaluationPlan::Steps(program) => program.retained_bytes(),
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
            EvaluationPlan::Steps(program) => program.run(input, context),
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
            EvaluationPlan::Steps(program) => program.run(|i, _| Ok(&values[i]), context),
            EvaluationPlan::Tree { memo_slots } => self.evaluate_tree(*memo_slots, values, None, context),
        }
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
