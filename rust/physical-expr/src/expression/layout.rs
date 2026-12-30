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

//! Bind each expression to the consumer of its result, including lazy CASE branches.

use super::{PhysicalExpr, PhysicalExprKind};
use std::{convert::Infallible, ops::Deref, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResultTarget {
    /// A special form consumes the return value on the evaluation stack.
    Value,
    OutputColumn(usize),
    FunctionArgument {
        site: usize,
        position: usize,
    },
    Predicate,
}

#[derive(Debug, Clone, Default)]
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

    /// Live and allocated bytes of plan metadata. Runtime argument buffers
    /// belong to each execution and are excluded.
    pub fn heap_usage(&self) -> (usize, usize) {
        (
            size_of_val(self.arities.as_slice()),
            self.arities.capacity() * size_of::<usize>(),
        )
    }

    pub(crate) fn arities(&self) -> &[usize] {
        &self.arities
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

    /// The source group's argument sites start at zero. Rebind them after the
    /// existing predicates without changing any already assigned sites.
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

    /// Rewrites may change call arities or destinations. Bind the rewritten trees again.
    pub fn into_expressions(self) -> Vec<Arc<PhysicalExpr>> {
        self.expressions
    }

    pub fn layout(&self) -> &WorkspaceLayout {
        &self.layout
    }
}
