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

//! Bind root results to consumers. Intermediate slots belong to the compiled program.

use super::PhysicalExpr;
use crate::Error;
use sql_types::SqlType;
use std::{ops::Deref, sync::Arc};
use values::ScalarValue;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResultTarget {
    /// The caller consumes a standalone result.
    Value,
    OutputColumn(usize),
    Projection(Arc<ProjectedColumn>),
    Predicate,
}

/// Aliases and size modifiers may share a payload within one SQL family.
/// Only NULL fits a destination that requires an explicit conversion.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectionCheck(Option<SqlType>);

impl ProjectionCheck {
    fn bind(source: &SqlType, target: &SqlType) -> Self {
        let compatible = source == target
            || (source.is_integer() && target.is_integer())
            || (source.is_decimal() && target.is_decimal())
            || (source.is_binary_string() && target.is_binary_string())
            || source
                .text_collation()
                .is_some_and(|c| target.text_collation() == Some(c));
        Self(compatible.then(|| target.clone()))
    }

    #[inline]
    fn validate(&self, value: &ScalarValue) -> Result<(), Error> {
        match &self.0 {
            Some(ty) => Ok(value.validate_type(ty)?),
            None if value.is_null() => Ok(()),
            None => Err(Error::TypeMismatch),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectedColumn {
    pub(crate) index: usize,
    check: ProjectionCheck,
}

impl ResultTarget {
    pub(super) fn retained_bytes(&self) -> usize {
        match self {
            Self::Projection(_) => size_of::<ProjectedColumn>() + 2 * size_of::<usize>(),
            _ => 0,
        }
    }
}

impl PhysicalExpr {
    /// Constants are validated when the target list is bound.
    pub fn validate_constant(&self, value: &ScalarValue, target: &SqlType) -> Result<(), Error> {
        ProjectionCheck::bind(self.result_type(), target).validate(value)
    }

    /// A computed column needs the check installed by bind_projection.
    #[inline]
    pub fn validate_output(&self, value: &ScalarValue) -> Result<(), Error> {
        match &self.target {
            ResultTarget::Projection(output) => output.check.validate(value),
            _ => Err(Error::InvalidProgram),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct WorkspaceLayout {
    pub(crate) width: usize,
}

impl WorkspaceLayout {
    /// Bind the check to the output slot so aliases may have different
    /// result domains while sharing their expression program.
    pub fn bind_projection(
        &mut self,
        expression: Arc<PhysicalExpr>,
        index: usize,
        target: &SqlType,
    ) -> Arc<PhysicalExpr> {
        let check = ProjectionCheck::bind(expression.result_type(), target);
        let output = Arc::new(ProjectedColumn { index, check });
        self.bind(expression, ResultTarget::Projection(output))
    }

    pub fn bind_output(
        &mut self,
        expression: Arc<PhysicalExpr>,
        column: usize,
    ) -> Arc<PhysicalExpr> {
        self.bind(expression, ResultTarget::OutputColumn(column))
    }

    fn bind(
        &mut self,
        mut expression: Arc<PhysicalExpr>,
        target: ResultTarget,
    ) -> Arc<PhysicalExpr> {
        // Only the root has a destination outside the program. Output
        // aliases can share all steps, including jumps and memo indices.
        self.width = self.width.max(expression.program().scratch_width());
        if expression.target != target {
            Arc::make_mut(&mut expression).target = target;
        }
        expression
    }

    pub fn include(&mut self, other: &Self) {
        self.width = self.width.max(other.width);
    }

    /// The slot count is inline. Only the execution allocates scratch space.
    pub fn heap_usage(&self) -> (usize, usize) {
        (0, 0)
    }
}

#[derive(Debug, Clone, Default)]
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

impl IntoIterator for ExpressionGroup {
    type Item = Arc<PhysicalExpr>;
    type IntoIter = std::vec::IntoIter<Arc<PhysicalExpr>>;

    fn into_iter(self) -> Self::IntoIter {
        self.expressions.into_iter()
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

    pub fn push_predicate(&mut self, expression: Arc<PhysicalExpr>) {
        self.expressions
            .push(self.layout.bind(expression, ResultTarget::Predicate));
    }

    pub fn append_predicates(&mut self, other: &mut Self) {
        for predicate in std::mem::take(other) {
            self.push_predicate(predicate);
        }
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

    /// Live and allocated bytes of the pointer array and its workspace layout.
    /// Shared expression trees are counted by the enclosing plan.
    pub fn heap_usage(&self) -> (usize, usize) {
        let (used, allocated) = self.layout.heap_usage();
        (
            used + size_of_val(self.as_slice()),
            allocated + self.expressions.capacity() * size_of::<Arc<PhysicalExpr>>(),
        )
    }

    pub fn as_slice(&self) -> &[Arc<PhysicalExpr>] {
        &self.expressions
    }

    /// Rewrites may change program width or output destinations.
    pub fn into_expressions(self) -> Vec<Arc<PhysicalExpr>> {
        self.expressions
    }

    pub fn layout(&self) -> &WorkspaceLayout {
        &self.layout
    }
}
