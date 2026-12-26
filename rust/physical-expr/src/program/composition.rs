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
    ) -> Option<Self> {
        fn child(expr: &PhysicalExpr) -> Option<Call> {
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
            Call::bind(function, arguments)
        }
        let [a, b] = arguments else { return None };
        let arguments = match (child(a), child(b)) {
            (None, None) => return None,
            (Some(left), None) => Pair::Left(left, Operand::bind(b)?),
            (None, Some(right)) => Pair::Right(Operand::bind(a)?, right),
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
    pub(super) fn invoke<'a, V: InputValue<'a>>(
        &'a self,
        read: impl Fn(&'a Operand) -> Result<V, Error>,
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        // Like the instruction stream, check before entering a nonempty
        // right call after the left input or function could have run code.
        let invoke_right = |child: &'a Call| {
            if !child.arguments.is_empty() {
                context.check_iteration(0)?;
            }
            child.invoke_inputs(&read, context)
        };
        let functions = &context.functions;
        match &self.arguments {
            Pair::Left(left, right) => self.function.invoke_binary(
                &left.invoke_inputs(&read, context)?,
                &*read(right)?,
                functions,
            ),
            Pair::Right(left, right) => {
                self.function
                    .invoke_binary(&*read(left)?, &invoke_right(right)?, functions)
            }
            Pair::Both(left, right) => self.function.invoke_binary(
                &left.invoke_inputs(&read, context)?,
                &invoke_right(right)?,
                functions,
            ),
        }.map_err(Into::into)
    }
}
