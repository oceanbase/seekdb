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
//! Keep only the program and its parameter contract. Services, interrupt
//! probes and scratch space belong to the execution that supplies the values.

use crate::program::{Frame, Parameter, Program, ValueCheck};
use crate::{Error, EvalContext, PhysicalExpr, PhysicalExprKind as Kind, ScalarValue};
use sql_types::SqlType;
use std::sync::Arc;

#[cfg(test)]
mod tests;

pub struct PreparedExpression {
    // Eager callers must validate all supplied slots, including unused ones.
    parameters: Box<[ValueCheck]>,
    program: Arc<Program>,
    memo_slots: usize,
}

impl PreparedExpression {
    /// Bind a row-independent scalar to a parameter contract. Callers decide
    /// whether it is safe to bypass a complete query or to cache this binding.
    pub fn prepare(root: &Arc<PhysicalExpr>, types: &[Option<SqlType>]) -> Option<Self> {
        Self::prepare_projection(root, types, 0, &[])
    }

    /// A one-column projection may contain shared subexpressions.
    /// Its layout belongs to the plan. Cached values belong to a single row.
    ///
    /// For lazy reads, `sources` maps each SQL parameter to a caller's input ID.
    /// An empty slice uses positional IDs. Eager values stay in SQL order.
    pub fn prepare_projection(
        root: &Arc<PhysicalExpr>,
        types: &[Option<SqlType>],
        memo_slots: usize,
        sources: &[usize],
    ) -> Option<Self> {
        if !sources.is_empty() && sources.len() != types.len() {
            return None;
        }
        if memo_slots > crate::expression::MAX_EVALUATION_NODES || !root.all_nodes(&|node| {
            if node.projection_slot().is_some_and(|slot| slot >= memo_slots) || node.returns_set() {
                return false;
            }
            match node.kind() {
                Kind::Parameter { slot } => types.get(*slot).and_then(Option::as_ref) == Some(node.result_type()),
                Kind::Input(_) | Kind::OuterInput(_) => false,
                _ => true,
            }
        }) {
            return None;
        }
        Some(Self {
            parameters: types.iter().map(|ty| ty.as_ref().map(ValueCheck::bind)).collect::<Option<_>>()?,
            // Never install a caller's input IDs in the shared expression.
            program: if sources.iter().copied().eq(0..sources.len()) {
                root.program().clone()
            } else {
                Arc::new(Program::compile(root, sources))
            },
            memo_slots,
        })
    }

    pub fn retained_bytes(&self) -> usize {
        size_of::<Program>() + 2 * size_of::<usize>() + self.program.retained_bytes()
            + std::mem::size_of_val(self.parameters.as_ref())
    }

    /// Fetch by the bound source ID and validate only parameters reached at runtime.
    #[inline]
    pub fn evaluate_lazy<'a>(
        &self,
        fetch: &'a (impl Fn(usize) -> Option<&'a ScalarValue> + ?Sized),
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        context.check_iteration(0)?;
        let input = move |parameter: &Parameter| -> Result<&ScalarValue, values::Error> {
            let value = fetch(parameter.source).ok_or(values::Error::MissingInput)?;
            parameter.check.validate(value)?;
            Ok(value)
        };

        self.program.run(move |leaf| leaf.parameter(input), &[], context, Frame::Local(self.memo_slots))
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

        self.program.run(
            |leaf| leaf.parameter(|parameter| Ok(&values[parameter.slot])),
            values,
            context,
            Frame::Local(self.memo_slots),
        )
    }
}
