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

use crate::{program::{Program, ValueCheck}, workspace::Evaluation};
use crate::{Error, EvalContext, PhysicalExpr, PhysicalExprKind as Kind, ScalarValue};
use sql_types::SqlType;
use std::sync::Arc;

#[cfg(test)]
mod tests;

pub struct PreparedExpression {
    root: Arc<PhysicalExpr>,
    // Eager callers must validate all supplied slots, including unused ones.
    parameters: Box<[ValueCheck]>,
    program: Arc<Program>,
    memo_slots: usize,
}

impl PreparedExpression {
    /// Bind a row-independent scalar to a parameter contract. Callers decide
    /// whether it is safe to bypass a complete query or to cache this binding.
    pub fn prepare(root: &Arc<PhysicalExpr>, types: &[Option<SqlType>]) -> Option<Self> {
        Self::prepare_projection(root, types, 0)
    }

    /// A one-column projection may contain shared subexpressions.
    /// Its layout belongs to the plan. Cached values belong to a single row.
    pub fn prepare_projection(
        root: &Arc<PhysicalExpr>, types: &[Option<SqlType>], memo_slots: usize,
    ) -> Option<Self> {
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
            root: root.clone(),
            parameters: types.iter().map(|ty| ty.as_ref().map(ValueCheck::bind)).collect::<Option<_>>()?,
            program: root.program().clone(),
            memo_slots,
        })
    }


    pub fn retained_bytes(&self) -> usize {
        self.root.retained_bytes() + std::mem::size_of_val(self.parameters.as_ref())
    }

    fn with_memo(
        &self,
        run: impl FnOnce(Option<&crate::evaluate::ProjectionMemo>) -> Result<ScalarValue, Error>,
    ) -> Result<ScalarValue, Error> {
        if self.memo_slots == 0 {
            return run(None);
        }
        run(Some(&std::cell::RefCell::new(vec![None; self.memo_slots])))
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

        if matches!(self.program.as_ref(), Program::Tree) {
            return self.evaluate_tree(self.memo_slots, &[], Some(fetch), context);
        }
        self.with_memo(|memo| self.program.run(|leaf| leaf.parameter(input), &[], context, memo))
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

        if matches!(self.program.as_ref(), Program::Tree) {
            return self.evaluate_tree(self.memo_slots, values, None, context);
        }
        self.with_memo(|memo| {
            self.program.run(|leaf| leaf.parameter(|i, _| Ok(&values[i])), values, context, memo)
        })
    }
}
