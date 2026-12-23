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

//! Plan a left-deep join in execution order.

mod equality;
mod keys;
mod method;
mod reorder;
mod search;

pub use crate::catalog::JoinStats;
pub use search::{order, Edge, IndexKeys, Input, Search};

use super::{scan::IndexPolicy, BlockMode, Planner};
use crate::access::{local_relation, read_primary, PrimaryKeySelection};
use crate::plan::{self, Join, JoinMethod, JoinPlan, Source};
use crate::{LogicalPlan, PlanCatalog, Unsupported};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};

impl<C: PlanCatalog> Planner<'_, C> {
    pub(super) fn plan_join<'sql>(
        &mut self,
        mut source: LogicalPlan<'sql>,
        filters: &mut Vec<Predicate>,
    ) -> Result<Source<'sql, C::Table, C::Index>, C::Error> {
        let mut local = Vec::new();
        source.collect_inner_filters(&mut local)?;
        let search =
            reorder::apply(self.optimizer, &mut source, filters, &mut local, |table| {
                self.catalog.join_stats(table)
            })?;
        if !search.inputs.is_empty() {
            self.place_probe_filters(&mut source, &mut local);
        }
        // Driver predicates feed the early/PK path. Other unplaced filters
        // retain the same fallback as a query with no structural rules.
        filters.append(&mut local);
        let plan = self.joins(source, filters, BlockMode::Serial, &search.inputs)?;
        let positions = search.layout.map(|l| l.restore(filters));
        Ok(Source::Join { plan, positions })
    }

    /// Called after validating a plain inner join and remapping relation IDs.
    /// A probe-local comparison can run as soon as its row is available.
    fn place_probe_filters(&self, mut node: &mut LogicalPlan<'_>, local: &mut Vec<Predicate>) {
        while let LogicalPlan::Join {
            left,
            right,
            conditions,
            ..
        } = node
        {
            if local.is_empty() {
                break;
            }
            let LogicalPlan::Scan { relation, .. } = right.as_ref() else {
                break;
            };
            conditions.extend(local.extract_if(.., |p| {
                local_relation(p) == Some(*relation) && self.optimizer.can_push(p, relation.0 + 1)
            }));
            node = left;
        }
    }

    pub(super) fn joins<'sql>(
        &mut self,
        mut node: LogicalPlan<'sql>,
        filters: &mut Vec<Predicate>,
        mode: BlockMode,
        estimates: &[Input],
    ) -> Result<JoinPlan<'sql, C::Table, C::Index>, C::Error> {
        let mut inputs = Vec::new();
        while let LogicalPlan::Join {
            left,
            right,
            kind,
            conditions,
        } = node
        {
            inputs.push((*right, kind, conditions));
            node = *left;
        }
        let plain = mode == BlockMode::Serial
            && matches!(node, LogicalPlan::Scan { .. })
            && inputs.iter().all(|(right, kind, _)| {
                *kind == JoinKind::Inner && matches!(right, LogicalPlan::Scan { .. })
            });
        if matches!(node, LogicalPlan::OneRow) && inputs.is_empty() {
            return Ok(JoinPlan::OneRow);
        }
        let driver = self.plan_input(node, BlockMode::Serial)?;
        let mut root = JoinPlan::Driver {
            input: driver.input,
            selection: PrimaryKeySelection::Full,
        };
        let nullable = inputs
            .iter()
            .any(|(_, kind, _)| matches!(kind, JoinKind::Full | JoinKind::Right));
        let mut width = 1;
        let mut outer_rows = estimates.first().and_then(|input| input.scan_rows());
        for (right, kind, conditions) in inputs.into_iter().rev() {
            let anti = kind == JoinKind::Anti;
            let early: Vec<_> = filters
                .extract_if(.., |p| !anti && !nullable && self.optimizer.can_push(p, width))
                .collect();
            if plain && driver.policy == IndexPolicy::Search && width == 1 && !early.is_empty() {
                if let JoinPlan::Driver {
                    input: plan::Input::Table { origin, .. },
                    selection,
                } = &mut root {
                    *selection = read_primary(&early, origin.primary_key);
                    // Only a selected point read guarantees at most one driver row.
                    if matches!(selection, PrimaryKeySelection::Point(_)) {
                        outer_rows = Some(1.);
                    }
                }
            }
            let lateral = matches!(right, LogicalPlan::Inline { lateral: true, .. });
            let preserve_right = matches!(kind, JoinKind::Full | JoinKind::Right);
            if (lateral && mode == BlockMode::Correlated)
                || (preserve_right && (lateral || matches!(right, LogicalPlan::FunctionScan { .. })))
            {
                return Err(Unsupported.into());
            }
            let inner_mode = if lateral { BlockMode::Correlated } else { BlockMode::Serial };
            let inner = self.plan_input(right, inner_mode)?;
            // A post-join predicate must not decide whether an outer row matched.
            let use_where = !nullable && kind == JoinKind::Inner;
            let keys = conditions
                .iter()
                .chain(filters.iter().filter(|_| use_where))
                .filter(|_| kind != JoinKind::Right)
                .filter_map(|p| keys::join_keys(p, RelationIndex(width)))
                .take(if plain { usize::MAX } else { 1 });
            let rows = outer_rows.and_then(|n| estimates.get(width)?.probe_rows(n));
            let method = match inner.policy {
                IndexPolicy::FullScan => JoinMethod::NestedLoop,
                IndexPolicy::Search => {
                    method::join_method(self.catalog, self.optimizer.probe_cost, rows, &inner.input, kind, keys)?
                }
            };
            if !matches!(method, JoinMethod::Primary(_)) {
                outer_rows = rows.map(|r| r.output);
            }
            if !early.is_empty() {
                root = JoinPlan::Filter { input: Box::new(root), predicates: early };
            }
            root = JoinPlan::Join(Box::new(Join {
                outer: root,
                inner: inner.input,
                kind,
                lateral,
                conditions,
                method,
            }));
            if !anti {
                width += 1;
            }
        }
        Ok(root)
    }
}

fn prefix_filter(predicate: &Predicate, width: usize) -> bool {
    fn available(expr: &Expr, width: usize) -> bool {
        match expr {
            Expr::Column(ColumnRef::Column(var)) => var.relation.0 < width,
            Expr::Literal(_) | Expr::SignedInteger { .. } | Expr::Parameter(_) => true,
            Expr::Call {
                function: query::Function::Cast | query::Function::AssignmentCast,
                operands,
                ..
            } => operands.iter().all(|v| available(v, width)),
            _ => false,
        }
    }
    matches!(predicate, Predicate::Compare { left, right, .. }
        if available(left, width) && available(right, width))
}

impl crate::Optimizer {
    fn can_push(&self, predicate: &Predicate, width: usize) -> bool {
        prefix_filter(predicate, width) && (self.pushdown)(predicate, width)
    }

    /// Search sees logical IDs. Test a validated column/literal equality in
    /// the same physical position it would have as the first join input.
    fn can_drive(&self, predicate: &Predicate) -> bool {
        let mut candidate = predicate.clone();
        let Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(key)),
            ..
        } = &mut candidate
        else {
            return false;
        };
        key.relation = RelationIndex(0);
        self.can_push(&candidate, 1)
    }
}
