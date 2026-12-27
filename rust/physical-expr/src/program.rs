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

//! Compile a physical scalar once. Programs are independent of the
//! operator, row, parameter values and expression scratch space.

use crate::state::ProjectionMemo;
use crate::{Error, EvalContext, InputSlot, PhysicalExpr, PhysicalExprKind as Kind, ScalarValue};
use sql_types::SqlType;
use std::{borrow::Cow, ops::{Deref, Range}, sync::{Arc, OnceLock}};

mod array;
mod coercion;
mod comparison;
mod composition;
mod operation;
mod steps;

use composition::Composition;
use operation::SessionCall;

/// Only roots that are actually executed need a program. Keep the cache
/// off the debug representation so running a query does not change EXPLAIN.
#[derive(Default, Clone)]
pub(super) struct Compiled(OnceLock<Arc<Program>>);

impl std::fmt::Debug for Compiled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Compiled")
    }
}

impl Compiled {
    pub(super) fn get<'a>(&'a self, root: &PhysicalExpr) -> &'a Arc<Program> {
        self.0.get_or_init(|| Arc::new(Program::compile(root, &[])))
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.0.get().map_or(0, |program| {
            size_of::<Program>() + 2 * size_of::<usize>() + program.retained_bytes()
        })
    }
}

// Resolve signed bounds for parameter loads and same-type assignments
// once. Integer width alone does not distinguish booleans and object IDs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ValueCheck {
    Signed(i64, i64),
    Declared(SqlType),
}

impl ValueCheck {
    pub(super) fn bind(ty: &SqlType) -> Self {
        match ty.signed_bounds() {
            Some((low, high)) => Self::Signed(low, high),
            None => Self::Declared(ty.clone()),
        }
    }

    // Source and target are identical. A signed value only needs its
    // domain checked. Other payloads may still require conversion.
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
    pub(super) fn validate(&self, value: &ScalarValue) -> Result<(), values::Error> {
        match self {
            Self::Signed(low, high) => match value.as_i64()? {
                Some(n) if n < *low || n > *high => Err(values::Error::TypeMismatch),
                _ => Ok(()),
            },
            Self::Declared(ty) => value.validate_type(ty),
        }
    }
}

/// Row scopes share their explicit projection memo. Standalone and
/// parameterized calls allocate a memo only when the program needs one.
#[derive(Clone, Copy)]
pub(super) enum Frame<'a> {
    Local(usize),
    Projection(&'a ProjectionMemo<'a>),
    Row(&'a crate::ExpressionRow<'a>),
}

pub(super) enum Program {
    Load(Operand),
    Session(Box<SessionCall>, Option<Operand>),
    Call(Call, Option<Range<usize>>),
    AssignCall(Call, ValueCheck),
    Compose(Box<Composition>, Option<ValueCheck>),
    Steps(steps::Steps),
}

// Eager parameter slices use SQL order. A lazy provider can number the
// same inputs differently. Bind both positions, never the provider or value.
pub(super) struct Parameter {
    pub(super) slot: usize,
    pub(super) source: usize,
    pub(super) check: ValueCheck,
}

pub(super) enum Operand {
    Parameter(Parameter),
    Input(InputSlot, SqlType),
    Outer(InputSlot),
    Literal(ScalarValue),
}

impl Operand {
    fn retained_bytes(&self) -> usize {
        match self {
            Self::Literal(value) => value.retained_payload_bytes(),
            _ => 0,
        }
    }

    fn bind_parameter(slot: usize, ty: &SqlType, sources: &[usize]) -> Self {
        let source = sources.get(slot).copied().unwrap_or(slot);
        Self::Parameter(Parameter { slot, source, check: ValueCheck::bind(ty) })
    }

    fn bind(expr: &PhysicalExpr, sources: &[usize]) -> Option<Self> {
        if expr.projection_slot().is_some() {
            return None;
        }
        match expr.kind() {
            Kind::Parameter { slot } => {
                Some(Self::bind_parameter(*slot, expr.result_type(), sources))
            }
            Kind::Input(slot) => Some(Self::Input(*slot, expr.result_type().clone())),
            Kind::OuterInput(slot) => Some(Self::Outer(*slot)),
            Kind::Constant(value) => Some(Self::Literal(value.clone())),
            _ => None,
        }
    }

    /// Parameters and literals need only value errors. Convert those at the
    /// consuming instruction, leaving full SQL errors to row accessors.
    #[inline]
    pub(super) fn parameter<'a>(
        &'a self,
        input: impl FnOnce(&Parameter) -> Result<&'a ScalarValue, values::Error>,
    ) -> Result<&'a ScalarValue, values::Error> {
        match self {
            Self::Parameter(param) => input(param),
            Self::Literal(value) => Ok(value),
            Self::Input(..) | Self::Outer(_) => Err(values::Error::MissingInput),
        }
    }
}

// Parameters and materialized rows lend values. Only an input adapter
// that can produce owned values (e.g. a storage view) needs Cow. Constants
// and outer slots are borrowed in both cases.
pub(super) trait InputValue<'a>: Deref<Target = ScalarValue> {
    fn borrowed(value: &'a ScalarValue) -> Self;
    fn materialize(self) -> ScalarValue;
}

impl<'a> InputValue<'a> for &'a ScalarValue {
    fn borrowed(value: &'a ScalarValue) -> Self { value }
    fn materialize(self) -> ScalarValue { self.clone() }
}

impl<'a> InputValue<'a> for Cow<'a, ScalarValue> {
    fn borrowed(value: &'a ScalarValue) -> Self { Cow::Borrowed(value) }
    fn materialize(self) -> ScalarValue { self.into_owned() }
}

pub(super) struct Call {
    function: Arc<sql_function::FunctionInfo>,
    arguments: Box<[Operand]>,
}

impl Program {
    pub(super) fn compile(root: &PhysicalExpr, sources: &[usize]) -> Self {
        if let Some(leaf) = Operand::bind(root, sources) {
            return Self::Load(leaf);
        }
        Self::short_call(root, sources).unwrap_or_else(|| Self::Steps(steps::Steps::compile(root, sources)))
    }

    fn short_call(root: &PhysicalExpr, sources: &[usize]) -> Option<Self> {
        if root.projection_slot().is_some() {
            return None;
        }
        // A service receiving one borrowed argument needs no scratch
        // array. Wider calls use the normal argument slots and budget.
        if let Kind::SessionCall { function, arguments, .. } = root.kind() {
            let argument = match arguments.as_slice() {
                [] => None,
                [one] => Some(Operand::bind(one, sources)?),
                _ => return None,
            };
            let call = SessionCall { function: *function, result: root.result_type().clone() };
            return Some(Self::Session(Box::new(call), argument));
        }
        let (input, assignment) = match root.kind() {
            Kind::AssignSqlValue { input, target } if input.result_type() == target => {
                (input.as_ref(), Some(ValueCheck::bind(target)))
            }
            _ => (root, None),
        };
        let Kind::Call { arguments, function, .. } = input.kind() else {
            return None;
        };
        if input.projection_slot().is_some() || arguments.len() > EvalContext::CHECK_INTERVAL {
            return None;
        }
        if let Some(call) = Call::bind(function, arguments, sources) {
            return Some(match assignment {
                Some(target) => Self::AssignCall(call, target),
                None => Self::Call(call, PhysicalExpr::parameter_range(arguments)),
            });
        }
        let pair = Composition::bind(function, arguments, sources)?;
        Some(Self::Compose(Box::new(pair), assignment))
    }

    pub(super) fn retained_bytes(&self) -> usize {
        match self {
            Self::Call(call, _) | Self::AssignCall(call, _) => call.retained_bytes(),
            Self::Steps(program) => program.retained_bytes(),
            Self::Load(operand) => operand.retained_bytes(),
            Self::Session(_, arg) => {
                size_of::<SessionCall>() + arg.as_ref().map_or(0, Operand::retained_bytes)
            }
            Self::Compose(pair, _) => pair.retained_bytes(),
        }
    }

    pub(super) fn scratch_width(&self) -> usize {
        match self {
            Self::Steps(steps) => steps.width,
            Self::Call(call, _) | Self::AssignCall(call, _) => call.arguments.len(),
            Self::Load(_) | Self::Session(..) => 0,
            Self::Compose(_, _) => 2,
        }
    }

    #[inline]
    pub(super) fn run<'a, V: InputValue<'a>, E>(
        &'a self,
        read: impl Fn(&'a Operand) -> Result<V, E>,
        parameters: &[ScalarValue],
        context: &EvalContext<'_>,
        frame: Frame<'_>,
    ) -> Result<ScalarValue, Error>
    where
        Error: From<E>,
    {
        match self {
            Self::Load(leaf) => Ok(read(leaf)?.materialize()),
            Self::Session(call, None) => call.invoke(&[], context),
            Self::Session(call, Some(arg)) => {
                call.invoke(std::slice::from_ref(&*read(arg)?), context)
            }
            Self::Call(call, Some(range)) if range.end <= parameters.len() =>
                Ok(call.function.invoke(&parameters[range.clone()], &context.functions)?),
            Self::Call(call, _) => call.invoke(&read, context, Ok),
            Self::AssignCall(call, target) => {
                call.invoke(&read, context, |value| target.assign(value, context))
            }
            // As with a single call, forward an unassigned result directly.
            Self::Compose(op, None) => op.invoke(read, context),
            Self::Compose(op, Some(target)) => target.assign(op.invoke(read, context)?, context),
            Self::Steps(steps) => steps.run(read, context, frame),
        }
    }
}

impl Call {
    // Resolve literals and parameter indices once. The values of parameters
    // remain invocation-local and are fetched strictly in SQL argument order.
    fn bind(
        function: &Arc<sql_function::FunctionInfo>,
        arguments: &[Arc<PhysicalExpr>],
        sources: &[usize],
    ) -> Option<Self> {
        let arguments = arguments.iter()
            .map(|arg| Operand::bind(arg, sources))
            .collect::<Option<Box<[_]>>>()?;
        Some(Self { function: function.clone(), arguments })
    }

    fn retained_bytes(&self) -> usize {
        std::mem::size_of_val(self.arguments.as_ref()) + self.arguments.iter().map(Operand::retained_bytes).sum::<usize>()
    }

    // A top-level call returns its value directly. A parent or assignment
    // can consume it here without storing a separate intermediate result.
    #[inline(always)]
    fn invoke<'a, V: InputValue<'a>, E>(
        &'a self,
        input: &impl Fn(&'a Operand) -> Result<V, E>,
        context: &EvalContext<'_>,
        consume: impl FnOnce(ScalarValue) -> Result<ScalarValue, Error>,
    ) -> Result<ScalarValue, Error>
    where
        Error: From<E>,
    {
        if let [a, b] = self.arguments.as_ref() {
            return match self.function.invoke_binary(&*input(a)?, &*input(b)?, &context.functions) {
                Ok(value) => consume(value),
                Err(error) => Err(error.into()),
            };
        }
        consume(self.invoke_slice(input, context)?)
    }

    #[inline]
    fn invoke_slice<'a, V: InputValue<'a>, E>(
        &'a self,
        input: &impl Fn(&'a Operand) -> Result<V, E>,
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error>
    where
        Error: From<E>,
    {
        let functions = &context.functions;
        match self.arguments.as_ref() {
            [] => Ok(self.function.invoke(&[], functions)?),
            [one] => Ok(self.function.invoke(std::slice::from_ref(&*input(one)?), functions)?),
            args => context.state.scratch.run(args.len(), context, |values| {
                for (slot, arg) in values.iter_mut().zip(args) {
                    *slot = input(arg)?.materialize();
                }
                Ok(self.function.invoke(values, functions)?)
            }),
        }
    }
}
