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

//! Each active operator owns its argument buffers and its current row's projection memo.

use crate::expression::ResultTarget;
use super::{
    evaluate::ProjectionMemo, program::Frame,
    Error, EvalContext, ExpressionGroup, InputSlot, PhysicalExpr, WorkspaceLayout,
};
use sql_types::SqlType;
use std::{borrow::Cow, cell::RefCell};
use values::{ScalarValue, ScalarValueView, Truth};

impl WorkspaceLayout {
    pub fn workspace(&self, memo_slots: usize) -> ExpressionWorkspace {
        ExpressionWorkspace {
            arguments: self
                .arities()
                .iter()
                .map(|&arity| RefCell::new(vec![ScalarValue::NULL; arity].into_boxed_slice()))
                .collect(),
            memo: (memo_slots != 0).then(|| RefCell::new(vec![None; memo_slots])),
        }
    }
}

impl ExpressionGroup {
    pub fn workspace(&self) -> ExpressionWorkspace {
        self.layout().workspace(0)
    }

    pub fn matches(
        &self,
        row: &[ScalarValue],
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
        workspace: &ExpressionWorkspace,
    ) -> Result<bool, Error> {
        self.matches_observed(row, parameters, context, workspace, |_| {})
    }

    /// Report only the first failed predicate. A bitmap scan uses its index to
    /// distinguish a failed recheck from an ordinary filter rejection.
    pub fn matches_observed(
        &self,
        row: &[ScalarValue],
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
        workspace: &ExpressionWorkspace,
        rejected: impl FnMut(usize),
    ) -> Result<bool, Error> {
        self.test(
            |slot, _| {
                let value = row.get(slot.0).ok_or(Error::MissingInput)?;
                Ok(Cow::Borrowed(value))
            },
            parameters,
            context,
            workspace,
            rejected,
        )
    }

    pub fn matches_with_values<'a>(
        &'a self,
        input: impl Fn(InputSlot) -> Result<&'a ScalarValue, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        workspace: &ExpressionWorkspace,
    ) -> Result<bool, Error> {
        self.test(
            |slot, _| Ok(Cow::Borrowed(input(slot)?)),
            parameters,
            context,
            workspace,
            |_| {},
        )
    }

    pub fn matches_with_input<'a>(
        &'a self,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<ScalarValueView<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        workspace: &ExpressionWorkspace,
    ) -> Result<bool, Error> {
        self.test(
            |slot, declaration| input(slot, declaration).map(|value| Cow::Owned(value.into_owned())),
            parameters,
            context,
            workspace,
            |_| {},
        )
    }

    fn test<'a>(
        &'a self,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<Cow<'a, ScalarValue>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        workspace: &ExpressionWorkspace,
        mut rejected: impl FnMut(usize),
    ) -> Result<bool, Error> {
        let _row = workspace.row();
        for (position, expression) in self.iter().enumerate() {
            if expression.target() != ResultTarget::Predicate {
                return Err(Error::InvalidProgram);
            }
            if expression
                .execute(&input, parameters, &context, Frame::Row(workspace))?
                .truth()?
                != Truth::True
            {
                rejected(position);
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn evaluate_values(
        &self,
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
        workspace: &ExpressionWorkspace,
    ) -> Result<Vec<ScalarValue>, Error> {
        let mut row = Vec::with_capacity(self.len());
        workspace.evaluate_projection_into(
            self.iter().map(AsRef::as_ref),
            |_, _| Err(Error::MissingInput),
            parameters,
            context,
            |column, value| {
                if column != row.len() {
                    return Err(Error::InvalidProgram);
                }
                row.push(value);
                Ok(())
            },
        )?;
        Ok(row)
    }
}

#[derive(Default)]
pub struct ExpressionWorkspace {
    // The initialized prefix belongs to one invocation, independent of nullability.
    arguments: Vec<RefCell<Box<[ScalarValue]>>>,
    pub(super) memo: Option<ProjectionMemo>,
}

impl ExpressionWorkspace {
    /// VALUES evaluates one row at a time. Reserve each site once for its widest row.
    pub fn for_groups<'a>(groups: impl Iterator<Item = &'a ExpressionGroup>) -> Self {
        let mut layout = WorkspaceLayout::default();
        for group in groups {
            layout.include(group.layout());
        }
        layout.workspace(0)
    }

    pub fn row(&self) -> ExpressionRow<'_> {
        ExpressionRow(self)
    }

    pub fn evaluate_projection_into<'a>(
        &self,
        expressions: impl Iterator<Item = &'a PhysicalExpr>,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<ScalarValueView<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        write: impl FnMut(usize, ScalarValue) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.project(
            expressions,
            |slot, ty| input(slot, ty).map(|value| Cow::Owned(value.into_owned())),
            parameters,
            context,
            write,
        )
    }

    /// Preserve per-value descriptors such as the fields of an anonymous record array.
    pub fn evaluate_projection_with_values_into<'a>(
        &self,
        expressions: impl Iterator<Item = &'a PhysicalExpr>,
        input: impl Fn(InputSlot) -> Result<&'a ScalarValue, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        write: impl FnMut(usize, ScalarValue) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.project(
            expressions,
            |slot, _| Ok(Cow::Borrowed(input(slot)?)),
            parameters,
            context,
            write,
        )
    }

    fn project<'a>(
        &self,
        expressions: impl Iterator<Item = &'a PhysicalExpr>,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<Cow<'a, ScalarValue>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        mut write: impl FnMut(usize, ScalarValue) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let row = self.row();
        for expression in expressions {
            let (column, value) = row.output(expression, &input, parameters, context)?;
            write(column, value)?;
        }
        Ok(())
    }

}

/// Shared expressions are valid only until this input row succeeds or fails.
pub struct ExpressionRow<'a>(&'a ExpressionWorkspace);

impl ExpressionRow<'_> {
    pub fn evaluate_output<'a>(
        &self,
        expression: &'a PhysicalExpr,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<ScalarValueView<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<(usize, ScalarValue), Error> {
        self.output(
            expression,
            &|slot, ty| input(slot, ty).map(|value| Cow::Owned(value.into_owned())),
            parameters,
            context,
        )
    }

    pub fn evaluate_output_with_values<'a>(
        &self,
        expression: &'a PhysicalExpr,
        input: impl Fn(InputSlot) -> Result<&'a ScalarValue, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<(usize, ScalarValue), Error> {
        self.output(
            expression,
            &|slot, _| Ok(Cow::Borrowed(input(slot)?)),
            parameters,
            context,
        )
    }

    fn output<'a>(
        &self,
        expression: &'a PhysicalExpr,
        input: &dyn Fn(InputSlot, &'a SqlType) -> Result<Cow<'a, ScalarValue>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<(usize, ScalarValue), Error> {
        let ResultTarget::OutputColumn(column) = expression.target() else {
            return Err(Error::InvalidProgram);
        };
        context.check_iteration(column)?;
        let value = expression.execute(input, parameters, &context, Frame::Row(self.0))?;
        Ok((column, value))
    }
}

impl Drop for ExpressionRow<'_> {
    fn drop(&mut self) {
        if let Some(memo) = &self.0.memo {
            memo.borrow_mut().fill(None);
        }
    }
}
