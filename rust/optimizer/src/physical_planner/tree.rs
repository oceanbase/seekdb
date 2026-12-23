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

//! Assemble operators in execution order. Slot binding belongs to Codegen.

use super::ProjectionSpec;
use crate::plan::{OptimizedPlan, OrderKey, PlanNode, Projection, Source};
use crate::{key_output, RowLimit, Unsupported};
use query::{Expr, SortKey, TargetEntry};

impl OrderKey {
    fn new(column: usize, key: &SortKey) -> Self {
        Self {
            column,
            descending: key.descending,
            nulls_first: key.nulls_first,
        }
    }

    fn ascending(column: usize) -> Self {
        Self {
            column,
            descending: false,
            nulls_first: true,
        }
    }
}

impl<'sql, T, I> PlanNode<'sql, T, I> {
    fn sorted(self, keys: Vec<OrderKey>) -> Self {
        if keys.is_empty() {
            self
        } else {
            Self::Sort {
                input: Box::new(self),
                keys,
            }
        }
    }

    fn project(self, projection: Projection) -> Self {
        Self::Project {
            input: Box::new(self),
            projection,
        }
    }
}

impl<'sql> ProjectionSpec<'sql> {
    pub(super) fn finish<T, I>(
        self,
        source: Source<'sql, T, I>,
        limit: RowLimit,
    ) -> Result<OptimizedPlan<'sql, T, I>, Unsupported> {
        let set = matches!(
            source,
            Source::Values(_) | Source::Append(_) | Source::Function
        );
        let scalar = matches!(source, Source::ScalarSubquery(_))
            && matches!(
                self.projection.as_slice(),
                [TargetEntry {
                    expression: Expr::Subquery { .. },
                    ..
                }]
            );
        let mut root = PlanNode::Source(Box::new(source));
        if !self.filter.is_empty() {
            root = PlanNode::Filter {
                input: Box::new(root),
                predicates: self.filter,
            };
        }

        let output = self.projection;
        let grouped =
            !self.having.is_empty() || !self.group_keys.is_empty() || output.iter().any(|t| t.expression.contains_aggregate());
        let (keys, mut hidden) = order_keys(&output, self.order, set, grouped, self.distinct)?;
        let mut finish = false;
        if !set && !scalar {
            let window = window_keys(&output, &mut hidden);
            finish = !hidden.is_empty() || !self.final_outputs.is_empty();
            let compute_after_group = grouped
                && (!self.having.is_empty() || !hidden.is_empty() || needs_group_projection(&output, &self.group_keys));
            let groups: Vec<_> = self
                .group_keys
                .iter()
                .enumerate()
                .map(|(i, k)| OrderKey::new(i, k))
                .collect();
            root = root.project(Projection::Inputs {
                group_keys: self.group_keys,
                hidden,
                deferred: self.final_outputs,
                compute_after_group,
            });
            if grouped {
                root = PlanNode::Aggregate {
                    input: Box::new(root.sorted(groups.clone())),
                    keys: groups,
                };
                if !self.having.is_empty() {
                    root = PlanNode::Having {
                        input: Box::new(root),
                        predicates: self.having,
                    };
                }
                if compute_after_group {
                    root = root.project(Projection::AfterGroup);
                }
            }
            if let Some((column, partition, order)) = window {
                root = PlanNode::Window {
                    input: Box::new(root.sorted(order)),
                    partition,
                    column,
                };
            }
        }
        if self.distinct {
            root = PlanNode::Distinct {
                input: Box::new(root.sorted(keys.clone())),
                keys,
            };
        } else if !self.skip_sort {
            root = root.sorted(keys);
        }
        if limit.offset != 0 || limit.count.is_some_and(|n| !scalar || n == 0) {
            root = PlanNode::Limit {
                input: Box::new(root),
                limit,
            };
        }
        if finish {
            root = root.project(Projection::Final);
        }
        Ok(OptimizedPlan { root, output })
    }
}

/// Bind each ordering expression to a projected column. Keep extra expressions
/// even for an elided sort so binding and evaluation semantics stay intact.
fn order_keys(
    output: &[TargetEntry<'_>],
    order: Vec<SortKey>,
    set: bool,
    grouped: bool,
    distinct: bool,
) -> Result<(Vec<OrderKey>, Vec<Expr>), Unsupported> {
    let mut hidden = Vec::new();
    let mut keys = Vec::with_capacity(order.len());
    for key in order {
        let column = match &key.expression {
            Expr::OutputRef { index, .. } if index.0 < output.len() => Some(index.0),
            _ if set => return Err(Unsupported),
            expr if grouped => output
                .iter()
                .position(|t| t.expression == *expr)
                .or_else(|| {
                    hidden
                        .iter()
                        .position(|e| e == expr)
                        .map(|i| output.len() + i)
                }),
            expr => key_output(output, expr),
        };
        if let Some(i) = column {
            keys.push(OrderKey::new(i, &key));
        } else {
            if distinct {
                return Err(Unsupported);
            }
            keys.push(OrderKey::new(output.len() + hidden.len(), &key));
            hidden.push(key.expression);
        }
    }
    if distinct {
        for i in 0..output.len() {
            if !keys.iter().any(|k| k.column == i) {
                keys.push(OrderKey::ascending(i));
            }
        }
    }
    Ok((keys, hidden))
}

/// An expression such as SUM(x) + 1 runs over the aggregate results.
fn needs_group_projection(output: &[TargetEntry<'_>], groups: &[SortKey]) -> bool {
    output.iter().any(|t| t.expression.contains_aggregate())
        && output.iter().any(|target| {
            !matches!(target.expression, Expr::Aggregate(_))
                && !groups.iter().any(|key| {
                    let expr = match &key.expression {
                        Expr::OutputRef { index, .. } => output.get(index.0).map(|t| &t.expression),
                        expr => Some(expr),
                    };
                    expr == Some(&target.expression)
                })
        })
}

fn window_keys(
    output: &[TargetEntry<'_>],
    hidden: &mut Vec<Expr>,
) -> Option<(usize, Vec<OrderKey>, Vec<OrderKey>)> {
    let (column, window) = output.iter().enumerate().find_map(|(i, target)| {
        if let Expr::Window(window) = &target.expression {
            Some((i, &window.specification))
        } else {
            None
        }
    })?;
    let mut slot = |expr: &Expr| {
        key_output(output, expr).unwrap_or_else(|| {
            hidden.push(expr.clone());
            output.len() + hidden.len() - 1
        })
    };
    let partition: Vec<_> = window
        .partition
        .iter()
        .map(|e| OrderKey::ascending(slot(e)))
        .collect();
    let mut order = partition.clone();
    order.extend(
        window
            .order
            .iter()
            .map(|k| OrderKey::new(slot(&k.expression), k)),
    );
    Some((column, partition, order))
}
