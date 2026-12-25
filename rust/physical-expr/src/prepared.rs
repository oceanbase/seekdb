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
use sql_types::postgres::routines::Volatility;
use sql_types::SqlType;
use std::{ops::Range, sync::Arc};
use values::Truth;

pub struct PreparedExpression {
    root: Arc<PhysicalExpr>,
    parameters: Box<[SqlType]>,
    evaluation: EvaluationPlan,
}

// A bounded operand stack can evaluate calls and searched CASE.
// Leave all other operations and their short-circuit rules to the tree.
enum EvaluationPlan {
    Call(Option<Range<usize>>),
    Steps(Box<[Step]>),
    Tree,
}

enum Step {
    Parameter(usize),
    Literal(ScalarValue),
    Assign(SqlType),
    IsNull(SqlType),
    Check(usize),
    Invoke(Arc<sql_function::FunctionInfo>, usize),
    JumpUnlessTrue { ty: SqlType, target: usize },
    Jump(usize),
}

impl EvaluationPlan {
    fn prepare(root: &PhysicalExpr) -> Self {
        // Each subtree leaves one value above its live siblings. Alternative
        // branches reuse that slot, regardless of the number of CASE arms.
        fn lower(expr: &PhysicalExpr, steps: &mut Vec<Step>, base: usize) -> Option<()> {
            if base >= EvalContext::CHECK_INTERVAL {
                return None;
            }
            match expr.kind() {
                Kind::Constant(value) => steps.push(Step::Literal(value.clone())),
                Kind::Parameter { slot } => steps.push(Step::Parameter(*slot)),
                Kind::Call { arguments, function, .. } => {
                    if !arguments.is_empty() {
                        steps.push(Step::Check(0));
                    }
                    for (index, child) in arguments.iter().enumerate() {
                        lower(child, steps, base + index)?;
                    }
                    steps.push(Step::Invoke(function.clone(), arguments.len()));
                }
                Kind::IsNull(input) => {
                    lower(input, steps, base)?;
                    steps.push(Step::IsNull(input.result_type().clone()));
                }
                Kind::AssignSqlValue { input, target } if input.result_type() == target => {
                    lower(input, steps, base)?;
                    steps.push(Step::Assign(target.clone()));
                }
                Kind::Case { selector: None, arms, otherwise, text_type: None } => {
                    let mut exits = Vec::with_capacity(arms.len());
                    for (index, (condition, result)) in arms.iter().enumerate() {
                        if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                            steps.push(Step::Check(index));
                        }
                        lower(condition, steps, base)?;
                        let guard = steps.len();
                        steps.push(Step::Jump(0));
                        lower(result, steps, base)?;
                        exits.push(steps.len());
                        steps.push(Step::Jump(0));
                        steps[guard] = Step::JumpUnlessTrue {
                            ty: condition.result_type().clone(),
                            target: steps.len(),
                        };
                    }
                    if let Some(otherwise) = otherwise {
                        lower(otherwise, steps, base)?;
                    } else {
                        steps.push(Step::Literal(ScalarValue::NULL));
                    }
                    for exit in exits {
                        steps[exit] = Step::Jump(steps.len());
                    }
                }
                _ => return None,
            }
            Some(())
        }
        match root.kind() {
            Kind::Call { arguments, .. } => {
                if arguments.len() <= EvalContext::CHECK_INTERVAL
                    && arguments.iter().all(|arg| matches!(arg.kind(), Kind::Parameter { .. } | Kind::Constant(_)))
                {
                    return Self::Call(PhysicalExpr::parameter_range(arguments));
                }
            }
            Kind::Case { .. } => {}
            _ => return Self::Tree,
        }
        let mut steps = Vec::new();
        if lower(root, &mut steps, 0).is_some() {
            Self::Steps(steps.into_boxed_slice())
        } else {
            Self::Tree
        }
    }
}

impl PreparedExpression {
    /// Accept only immutable, row-independent operations over built-in types.
    /// Unknown node kinds keep the ordinary executor's lifecycle and semantics.
    pub fn prepare(root: &Arc<PhysicalExpr>, types: &[Option<SqlType>]) -> Option<Self> {
        fn supported(
            node: &PhysicalExpr,
            types: &[Option<SqlType>],
        ) -> bool {
            if node.projection_slot().is_some()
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
                // Searched CASE uses ordinary boolean predicates. Simple
                // CASE may dispatch user-defined comparison functions.
                Kind::AssignSqlValue { input, target } if input.result_type() == target => {}
                Kind::Constant(_)
                | Kind::NativeCompare(..)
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
                valid = valid && supported(child, types);
            });
            valid
        }

        // PhysicalExpr already bounds depth and total nodes. A polling
        // interval is not a limit on the number of branches in a scalar.
        if !supported(root, types) {
            return None;
        }
        Some(Self {
            root: root.clone(),
            parameters: types.iter().cloned().collect::<Option<_>>()?,
            evaluation: EvaluationPlan::prepare(root),
        })
    }

    pub fn retained_bytes(&self) -> usize {
        let steps = match &self.evaluation {
            EvaluationPlan::Steps(steps) => std::mem::size_of_val(steps.as_ref()),
            _ => 0,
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
        let input = |slot| -> Result<&ScalarValue, Error> {
            let value = fetch(slot).ok_or(Error::MissingInput)?;
            value.validate_type(&self.parameters[slot])?;
            Ok(value)
        };
        if let EvaluationPlan::Call(_) = &self.evaluation {
            return self.invoke_call(input, context);
        }
        if let EvaluationPlan::Steps(steps) = &self.evaluation {
            return Self::run_steps(steps, input, context);
        }
        if let Kind::Constant(value) = self.root.kind() {
            return Ok(value.clone());
        }
        self.root.eval(
            &|_, _| Err(Error::MissingInput),
            &[],
            *context,
            Evaluation::Parameters(fetch),
        )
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
        for (index, (value, ty)) in values.iter().zip(&self.parameters).enumerate() {
            if index >= EvalContext::CHECK_INTERVAL {
                context.check_iteration(index)?;
            }
            value.validate_type(ty)?;
        }
        match &self.evaluation {
            EvaluationPlan::Call(Some(range)) => {
                let Kind::Call { function, .. } = self.root.kind() else { unreachable!() };
                Ok(function.invoke(&values[range.clone()], &context.functions)?)
            }
            EvaluationPlan::Call(None) => self.invoke_call(|i| Ok(&values[i]), context),
            EvaluationPlan::Steps(steps) => Self::run_steps(steps, |i| Ok(&values[i]), context),
            EvaluationPlan::Tree => match self.root.kind() {
                Kind::Constant(value) => Ok(value.clone()),
                _ => self.root.eval(
                    &|_, _| Err(Error::MissingInput),
                    values,
                    *context,
                    Evaluation::Standalone,
                ),
            },
        }
    }

    // A prepared call only needs current parameter values and bound literals.
    // Use the regular function entry even when the arguments are not adjacent.
    #[inline]
    fn invoke_call<'a>(
        &'a self,
        input: impl Fn(usize) -> Result<&'a ScalarValue, Error>,
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        let Kind::Call { arguments, function, .. } = self.root.kind() else { unreachable!() };
        let operand = |argument: &'a Arc<PhysicalExpr>| match argument.kind() {
            Kind::Parameter { slot } => input(*slot),
            Kind::Constant(value) => Ok(value),
            _ => unreachable!(),
        };
        let functions = &context.functions;
        match arguments.as_ref() {
            [] => Ok(function.invoke(&[], functions)?),
            [one] => Ok(function.invoke(std::slice::from_ref(operand(one)?), functions)?),
            [a, b] => Ok(function.invoke(&[operand(a)?.clone(), operand(b)?.clone()], functions)?),
            _ => context.state.with_arguments(0, |args| {
                for argument in arguments.iter() {
                    args.push(operand(argument)?.clone());
                }
                Ok(function.invoke(args, functions)?)
            }),
        }
    }

    fn run_steps<'a>(
        steps: &[Step],
        input: impl Fn(usize) -> Result<&'a ScalarValue, Error>,
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        context.state.with_arguments(0, |stack| {
            let mut pc = 0;
            while let Some(step) = steps.get(pc) {
                pc += 1;
                match step {
                    Step::Jump(target) => pc = *target,
                    Step::JumpUnlessTrue { ty, target } => {
                        let condition = stack.pop().ok_or(Error::InvalidProgram)?;
                        if condition.view(ty)?.truth()? != Truth::True {
                            pc = *target;
                        }
                    }
                    Step::IsNull(ty) => {
                        let value = stack.pop().ok_or(Error::InvalidProgram)?;
                        stack.push(ScalarValue::boolean(value.view(ty)?.is_null()));
                    }
                    Step::Assign(ty) => {
                        let value = stack.pop().ok_or(Error::InvalidProgram)?;
                        stack.push(crate::assignment::apply(value, ty, ty, *context)?);
                    }
                    Step::Check(index) => context.check_iteration(*index)?,
                    Step::Parameter(slot) => stack.push(input(*slot)?.clone()),
                    Step::Literal(value) => stack.push(value.clone()),
                    Step::Invoke(function, arity) => {
                        let start = stack.len() - arity;
                        let value = function.invoke(&stack[start..], &context.functions)?;
                        stack.truncate(start);
                        stack.push(value);
                    }
                }
            }
            debug_assert_eq!(stack.len(), 1);
            stack.pop().ok_or(Error::MissingInput)
        })
    }
}
