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

pub struct PreparedExpression {
    root: Arc<PhysicalExpr>,
    parameters: Box<[SqlType]>,
    evaluation: EvaluationPlan,
}

// The tree remains authoritative for control flow, casts and comparisons.
// A straight-line call tree has a fixed evaluation order and operand count.
enum EvaluationPlan {
    Call(Option<Range<usize>>),
    Steps(Box<[Step]>),
    Tree,
}

enum Step {
    Parameter(usize),
    Literal(ScalarValue),
    Check,
    Invoke(Arc<sql_function::FunctionInfo>, usize),
}

impl EvaluationPlan {
    fn prepare(root: &PhysicalExpr) -> Self {
        fn lower(expr: &PhysicalExpr, steps: &mut Vec<Step>) -> Option<()> {
            // Keep the linear operand stack bounded. Larger calls retain
            // ordinary tree evaluation and its periodic interrupt checks.
            if steps.len() >= EvalContext::CHECK_INTERVAL {
                return None;
            }
            match expr.kind() {
                Kind::Constant(value) => steps.push(Step::Literal(value.clone())),
                Kind::Parameter { slot } => steps.push(Step::Parameter(*slot)),
                Kind::Call { arguments, function, .. } => {
                    if !arguments.is_empty() {
                        steps.push(Step::Check);
                    }
                    for child in arguments {
                        lower(child, steps)?;
                    }
                    steps.push(Step::Invoke(function.clone(), arguments.len()));
                }
                _ => return None,
            }
            Some(())
        }
        let Kind::Call { arguments, .. } = root.kind() else { return Self::Tree };
        if arguments.len() <= EvalContext::CHECK_INTERVAL
            && arguments.iter().all(|arg| matches!(arg.kind(), Kind::Parameter { .. } | Kind::Constant(_)))
        {
            return Self::Call(PhysicalExpr::parameter_range(arguments));
        }
        let mut steps = Vec::new();
        if lower(root, &mut steps).is_some() {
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
            for step in steps {
                match step {
                    Step::Check => context.check_iteration(0)?,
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
