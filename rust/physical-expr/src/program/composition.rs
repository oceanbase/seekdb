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

//! Evaluate a short composition without allocating intermediate result slots.

use super::{Call, Error, EvalContext, InputValue, Kind, Operand, PhysicalExpr, ScalarValue};
use std::sync::Arc;

/// The compiler selects this fixed layout only when every child call reads
/// leaf operands directly and no node needs a shared result slot.
pub(crate) struct Composition {
    function: Arc<sql_function::FunctionInfo>,
    arguments: Pair,
}

enum Pair {
    Left(Call, Operand),
    Right(Operand, Call),
    Both(Call, Call),
}

impl Composition {
    pub(super) fn bind(
        function: &Arc<sql_function::FunctionInfo>,
        arguments: &[Arc<PhysicalExpr>],
        sources: &[usize],
    ) -> Option<Self> {
        fn child(expr: &PhysicalExpr, sources: &[usize]) -> Option<Call> {
            let Kind::Call {
                arguments,
                function,
                ..
            } = expr.kind()
            else {
                return None;
            };
            if expr.projection_slot().is_some() || arguments.len() > 2 {
                return None;
            }
            Call::bind(function, arguments, sources)
        }
        let [a, b] = arguments else { return None };
        let arguments = match (child(a, sources), child(b, sources)) {
            (None, None) => return None,
            (Some(left), None) => Pair::Left(left, Operand::bind(b, sources)?),
            (None, Some(right)) => Pair::Right(Operand::bind(a, sources)?, right),
            (Some(left), Some(right)) => Pair::Both(left, right),
        };
        Some(Self {
            function: function.clone(),
            arguments,
        })
    }
    pub(super) fn retained_bytes(&self) -> usize {
        size_of::<Self>()
            + match &self.arguments {
                Pair::Left(child, arg) | Pair::Right(arg, child) => {
                    child.retained_bytes() + arg.retained_bytes()
                }
                Pair::Both(a, b) => a.retained_bytes() + b.retained_bytes(),
            }
    }

    #[inline]
    pub(super) fn invoke<'a, V: InputValue<'a>, E>(
        &'a self,
        read: impl Fn(&'a Operand) -> Result<V, E>,
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error>
    where
        Error: From<E>,
    {
        let invoke = |a: &ScalarValue, b: &ScalarValue| {
            self.function.invoke_binary(a, b, &context.functions).map_err(Into::into)
        };
        // Inline the consumers so the parent can use a borrowed child
        // result without sending it through another call boundary.
        match &self.arguments {
            Pair::Left(left, right) => left.with_value(&read, context, {
                #[inline(always)]
                |a| invoke(a, &*read(right)?)
            }),
            Pair::Right(left, right) => {
                let a = read(left)?;
                right.with_right(&read, context, {
                    #[inline(always)]
                    |b| invoke(&*a, b)
                })
            }
            Pair::Both(left, right) => left.with_value(&read, context, |a| {
                right.with_right(&read, context, {
                    #[inline(always)]
                    |b| invoke(a, b)
                })
            }),
        }
    }
}

impl Call {
    // Match the checkpoint in the instruction stream. Evaluating the left
    // operand may have run user code before a nonempty right call starts.
    #[inline(always)]
    fn with_right<'a, V: InputValue<'a>, E>(
        &'a self,
        read: &impl Fn(&'a Operand) -> Result<V, E>,
        context: &EvalContext<'_>,
        consume: impl FnOnce(&ScalarValue) -> Result<ScalarValue, Error>,
    ) -> Result<ScalarValue, Error>
    where
        Error: From<E>,
    {
        if !self.arguments.is_empty() {
            context.check_iteration(0)?;
        }
        self.with_value(read, context, consume)
    }

    // Allow the parent to borrow the child's successful return in place.
    #[inline(always)]
    fn with_value<'a, V: InputValue<'a>, E>(
        &'a self,
        read: &impl Fn(&'a Operand) -> Result<V, E>,
        context: &EvalContext<'_>,
        consume: impl FnOnce(&ScalarValue) -> Result<ScalarValue, Error>,
    ) -> Result<ScalarValue, Error>
    where
        Error: From<E>,
    {
        if let [a, b] = self.arguments.as_ref() {
            return match self.function.invoke_binary(&*read(a)?, &*read(b)?, &context.functions) {
                Ok(ref result) => consume(result),
                Err(error) => Err(error.into()),
            };
        }
        consume(&self.invoke_slice(read, context)?)
    }
}
