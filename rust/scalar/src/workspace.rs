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

//! Bind consumers after lowering has selected input slots and explicitly shared expressions.
//! A cached tree contains no row data. Each active operator owns its own workspace.

use crate::{
    Error, EvalContext, EvalValue, InputSlot, PhysicalExpr, PhysicalExprKind, ScalarValue,
    ScalarValueView, SqlType, Truth,
};
use std::{cell::RefCell, convert::Infallible, ops::Deref, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResultTarget {
    /// A special form consumes the return value on the evaluation stack.
    Value,
    OutputColumn(usize),
    FunctionArgument {
        site: usize,
        position: usize,
    },
    Predicate,
}

#[derive(Debug, Default)]
pub struct WorkspaceLayout {
    arities: Vec<usize>,
}

impl WorkspaceLayout {
    pub fn bind_output(
        &mut self,
        expression: Arc<PhysicalExpr>,
        column: usize,
    ) -> Arc<PhysicalExpr> {
        self.bind(expression, ResultTarget::OutputColumn(column))
    }

    fn bind(&mut self, expression: Arc<PhysicalExpr>, target: ResultTarget) -> Arc<PhysicalExpr> {
        use PhysicalExprKind::*;
        // A shared expression may have several consumers. Bind each incoming edge
        // independently while preserving the original lazy projection memo index.
        let mut expression = Arc::unwrap_or_clone(expression);
        expression.target = target;
        let site = self.arities.len();
        let mut position = 0;
        // Keep the original site for standalone evaluation and EXPLAIN.
        // Bound calls use the destination on each of their arguments.
        let call = match &expression.kind {
            Call { arguments, .. } => Some(arguments.len()),
            SqlCall { arguments, .. } | SessionCall { arguments, .. } => Some(arguments.len()),
            _ => None,
        };
        if let Some(arity) = call {
            self.arities.push(arity);
        }
        expression.kind = match expression.kind {
            Case {
                selector,
                arms,
                otherwise,
                text_type,
            } => Case {
                selector: selector.map(|mut selector| {
                    selector.input = self.bind(selector.input, ResultTarget::Value);
                    selector
                }),
                arms: arms
                    .into_iter()
                    .map(|(condition, result)| {
                        (
                            self.bind(condition, ResultTarget::Value),
                            self.bind(result, target),
                        )
                    })
                    .collect(),
                otherwise: otherwise.map(|result| self.bind(result, target)),
                text_type,
            },
            kind => {
                let result = kind.try_map_children(|child| {
                    let destination = if call.is_some() {
                        ResultTarget::FunctionArgument { site, position }
                    } else {
                        ResultTarget::Value
                    };
                    position += 1;
                    Ok::<_, Infallible>(self.bind(child, destination))
                });
                let Ok(kind) = result;
                kind
            }
        };
        Arc::new(expression)
    }

    /// Groups that run sequentially can reuse each other's argument storage.
    pub fn include(&mut self, other: &Self) {
        if other.arities.len() > self.arities.len() {
            self.arities.resize(other.arities.len(), 0);
        }
        for (width, arity) in self.arities.iter_mut().zip(&other.arities) {
            *width = (*width).max(*arity);
        }
    }

    pub fn workspace(&self, memo_slots: usize) -> ExpressionWorkspace {
        ExpressionWorkspace {
            arguments: self
                .arities
                .iter()
                .map(|&arity| RefCell::new(vec![ScalarValue::NULL; arity].into_boxed_slice()))
                .collect(),
            memo: RefCell::new(vec![None; memo_slots]),
        }
    }
}

#[derive(Debug)]
pub struct ExpressionGroup {
    expressions: Vec<Arc<PhysicalExpr>>,
    layout: WorkspaceLayout,
}

impl Deref for ExpressionGroup {
    type Target = [Arc<PhysicalExpr>];

    fn deref(&self) -> &Self::Target {
        &self.expressions
    }
}

impl<'a> IntoIterator for &'a ExpressionGroup {
    type Item = &'a Arc<PhysicalExpr>;
    type IntoIter = std::slice::Iter<'a, Arc<PhysicalExpr>>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl ExpressionGroup {
    pub fn predicates(expressions: Vec<Arc<PhysicalExpr>>) -> Self {
        Self::bind(expressions, |_| ResultTarget::Predicate)
    }

    pub fn values(expressions: Vec<Arc<PhysicalExpr>>) -> Self {
        Self::bind(expressions, ResultTarget::OutputColumn)
    }

    fn bind(expressions: Vec<Arc<PhysicalExpr>>, target: impl Fn(usize) -> ResultTarget) -> Self {
        let mut layout = WorkspaceLayout::default();
        let expressions = expressions
            .into_iter()
            .enumerate()
            .map(|(index, expression)| layout.bind(expression, target(index)))
            .collect();
        Self {
            expressions,
            layout,
        }
    }

    pub fn workspace(&self) -> ExpressionWorkspace {
        self.layout.workspace(0)
    }

    pub fn matches(
        &self,
        row: &[ScalarValue],
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
        workspace: &ExpressionWorkspace,
    ) -> Result<bool, Error> {
        self.test(
            |slot, declaration| {
                Ok(EvalValue::Shared(
                    row.get(slot.0).ok_or(Error::MissingInput)?,
                    declaration,
                ))
            },
            parameters,
            context,
            workspace,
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
            |slot, declaration| input(slot, declaration).map(EvalValue::Borrowed),
            parameters,
            context,
            workspace,
        )
    }

    fn test<'a>(
        &'a self,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<EvalValue<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        workspace: &ExpressionWorkspace,
    ) -> Result<bool, Error> {
        for expression in self {
            if expression.target != ResultTarget::Predicate {
                return Err(Error::InvalidProgram);
            }
            if expression
                .eval(&input, parameters, context, Some(workspace))?
                .truth()?
                != Truth::True
            {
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
    pub(super) memo: RefCell<Vec<Option<ScalarValue>>>,
}

impl ExpressionWorkspace {
    /// VALUES evaluates one row at a time. Reserve each site once for its widest row.
    pub fn for_groups<'a>(groups: impl Iterator<Item = &'a ExpressionGroup>) -> Self {
        let mut layout = WorkspaceLayout::default();
        for group in groups {
            layout.include(&group.layout);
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
        mut write: impl FnMut(usize, ScalarValue) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let row = self.row();
        for expression in expressions {
            let (column, value) = row.evaluate_output(expression, &input, parameters, context)?;
            write(column, value)?;
        }
        Ok(())
    }

    pub(super) fn invoke<'a>(
        &self,
        arguments: &'a [Arc<PhysicalExpr>],
        evaluate: impl Fn(&'a Arc<PhysicalExpr>) -> Result<ScalarValue, Error>,
        context: EvalContext<'_>,
        invoke: impl FnOnce(&[ScalarValue]) -> Result<ScalarValue, Error>,
    ) -> Result<ScalarValue, Error> {
        let Some(first) = arguments.first() else {
            return invoke(&[]);
        };
        let ResultTarget::FunctionArgument { site, .. } = first.target else {
            return Err(Error::InvalidProgram);
        };
        let frame = self.arguments.get(site).ok_or(Error::InvalidProgram)?;
        let mut written = 0;
        let result = (|| {
            for argument in arguments {
                context.check_iteration(written)?;
                let ResultTarget::FunctionArgument {
                    site: owner,
                    position,
                } = argument.target
                else {
                    return Err(Error::InvalidProgram);
                };
                if owner != site || position != written {
                    return Err(Error::InvalidProgram);
                }
                // Descend with no borrowed frame. A nested call has its own slots.
                let value = evaluate(argument)?;
                *frame
                    .borrow_mut()
                    .get_mut(position)
                    .ok_or(Error::InvalidProgram)? = value;
                written += 1;
            }
            invoke(&frame.borrow()[..written])
        })();
        frame.borrow_mut()[..written].fill(ScalarValue::NULL);
        result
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
        let ResultTarget::OutputColumn(column) = expression.target else {
            return Err(Error::InvalidProgram);
        };
        context.check_iteration(column)?;
        let input = |slot, declaration| input(slot, declaration).map(EvalValue::Borrowed);
        let value = expression.eval(&input, parameters, context, Some(self.0))?;
        Ok((column, value))
    }
}

impl Drop for ExpressionRow<'_> {
    fn drop(&mut self) {
        self.0.memo.borrow_mut().fill(None);
    }
}
