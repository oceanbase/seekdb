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

//! Correlated singleton arguments can run in the window's current frame.

use crate::logical_plan::scope::{Operand, Scope, SetInput};
use query::{
    Expr, Predicate, ScalarProjection, ScalarRows, ScalarSource, SubqueryKind, TargetEntry,
};
use sql_types::query::SetOperator;

impl ScalarSource for Scope<'_> {
    fn targets(&self) -> &[TargetEntry<'_>] {
        &self.output.columns
    }
    fn predicates(&self) -> &[Predicate] {
        &self.predicates
    }
    fn children(&self) -> &[Self] {
        &self.apply
    }
    fn singleton_source(&self) -> bool {
        match self.input.operands.as_slice() {
            [] => true,
            [Operand::Derived { query, .. }] => {
                query.input.operands.is_empty()
                    && query.predicates.is_empty()
                    && query.ungrouped()
                    && query.input.set.is_none()
                    && (0..query.output.columns.len()).all(|slot| {
                        query.project_scalar(slot).is_some_and(|expr| {
                            !expr.contains_set_returning_call()
                                && !expr.exceeds_volatility(
                                    sql_types::postgres::routines::Volatility::Stable,
                                )
                        })
                    })
            }
            _ => false,
        }
    }
    fn ungrouped(&self) -> bool {
        self.definitions.is_empty()
            && self.having.is_empty()
            && self.order.is_empty()
            && self.group.is_none()
            && self.limit.is_none()
            && self.input.lock.is_none()
    }
    fn rows(&self) -> Option<ScalarRows<'_, Self>> {
        let set = self.input.set.as_ref()?;
        Some(match (&set.input, set.operator) {
            (SetInput::Values { rows }, SetOperator::UnionAll | SetOperator::Union) => {
                ScalarRows::Values(rows)
            }
            (SetInput::Compound(arms), SetOperator::UnionAll | SetOperator::Union) => {
                ScalarRows::Union(arms.iter().collect())
            }
            _ => ScalarRows::Other,
        })
    }
}

impl Scope<'_> {
    fn has_local_probe(&mut self, test: fn(&Expr) -> bool) -> bool {
        let found = std::cell::Cell::new(false);
        super::visit_scoped_expressions(self, 0, |expr, depth| {
            if depth == 0 && test(expr) {
                found.set(true)
            }
        });
        found.get()
    }

    /// A correlated scalar SELECT without a FROM or a row filter can
    /// be evaluated directly against each candidate row in the frame.
    /// Uncorrelated SELECTs must retain their once-per-query evaluation.
    pub(crate) fn inline_window_subqueries(&mut self) {
        if self.apply.is_empty() {
            return;
        }
        let mut replaced = Vec::new();
        for (index, target) in self.output.columns.iter_mut().enumerate() {
            let Expr::Window(window) = &mut target.expression else {
                continue;
            };
            for (position, arg) in window.arguments.iter_mut().enumerate() {
                let Expr::Subquery {
                    index: child,
                    kind: SubqueryKind::Scalar,
                    width: 1,
                    ..
                } = arg
                else {
                    continue;
                };
                let Some(query) = self.apply.get(*child) else {
                    continue;
                };
                if !query
                    .output
                    .columns
                    .first()
                    .is_some_and(|p| p.expression.references_outer())
                {
                    continue;
                }
                if let Some(value) = query.single_row(1).and_then(|mut values| values.pop()) {
                    replaced.push((index, position, std::mem::replace(arg, value)));
                }
            }
        }
        if replaced.is_empty() {
            return;
        }
        // Probe numbers are local to the block. Avoid renumbering probes
        // belonging to other expressions when only part can be inlined.
        fn has_probe(expr: &Expr) -> bool {
            matches!(expr, Expr::Subquery { .. }) || expr.any_child(has_probe)
        }
        if self.has_local_probe(has_probe) {
            for (index, position, original) in replaced {
                if let Expr::Window(window) = &mut self.output.columns[index].expression {
                    window.arguments[position] = original;
                }
            }
        } else {
            self.apply.clear();
        }
    }
}
