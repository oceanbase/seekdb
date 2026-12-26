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
use std::{ops::Deref, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResultTarget {
    /// The caller consumes a standalone result.
    Value,
    OutputColumn(usize),
    Predicate,
}

#[derive(Debug, Clone, Default)]
pub struct WorkspaceLayout {
    pub(crate) width: usize,
}

impl WorkspaceLayout {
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
