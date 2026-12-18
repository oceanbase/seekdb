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
use super::Planner;
use crate::{access::read_primary, path, plan::*, LogicalPlan, PlanCatalog, Unsupported};
use executor::plan::PrimaryKeySelection;
use query::{JoinKind, Predicate, RelationIndex};

impl<C: PlanCatalog> Planner<'_, C> {
    pub(super) fn plan_join<'sql>(
        &mut self,
        mut source: LogicalPlan<'sql>,
        filters: &mut Vec<Predicate>,
    ) -> Result<Source<'sql, C::Table, C::Index>, C::Error> {
        if path::match_predicate(filters).is_some() {
            return Err(Unsupported.into());
        }
        let search = crate::join::reorder::apply(self.optimizer, &mut source, filters, |table| {
            self.catalog.join_stats(table)
        })?;
        let plan = self.joins(source, filters, false, &search.inputs)?;
        let positions = search.layout.map(|l| l.restore(filters));
        Ok(Source::Join { plan, positions })
    }

    pub(super) fn joins<'sql>(
        &mut self,
        mut node: LogicalPlan<'sql>,
        filters: &mut Vec<Predicate>,
        correlated: bool,
        estimates: &[crate::join::Input],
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
        let plain = !correlated
            && matches!(node, LogicalPlan::Scan { .. })
            && inputs.iter().all(|(right, kind, _)| {
                *kind == JoinKind::Inner && matches!(right, LogicalPlan::Scan { .. })
            });
        let driver = match node {
            LogicalPlan::OneRow if inputs.is_empty() => None,
            _ => Some(self.input(node, false)?),
        };
        let mut selection = PrimaryKeySelection::Full;
        let mut steps = Vec::with_capacity(inputs.len());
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
            if plain && width == 1 && !early.is_empty() {
                if let Some(Input::Table { origin, .. }) = &driver {
                    selection = read_primary(&early, origin.primary_key);
                    // Only a selected point read guarantees at most one driver row.
                    if matches!(selection, PrimaryKeySelection::Point(_)) {
                        outer_rows = Some(1.);
                    }
                }
            }
            let lateral = matches!(right, LogicalPlan::Inline { lateral: true, .. });
            let preserve_right = matches!(kind, JoinKind::Full | JoinKind::Right);
            if (lateral && correlated)
                || (preserve_right && (lateral || matches!(right, LogicalPlan::FunctionScan { .. })))
            {
                return Err(Unsupported.into());
            }
            let inner = self.input(right, lateral)?;
            // A post-join predicate must not decide whether an outer row matched.
            let use_where = !nullable && kind == JoinKind::Inner;
            let keys = conditions
                .iter()
                .chain(filters.iter().filter(|_| use_where))
                .filter(|_| !preserve_right)
                .filter_map(|p| path::join_keys(p, RelationIndex(width)))
                .take(if plain { usize::MAX } else { 1 });
            let rows = outer_rows.and_then(|n| estimates.get(width)?.probe_rows(n));
            let method = path::join_method(self.catalog, self.optimizer.probe_cost, rows, &inner, keys)?;
            if !matches!(method, JoinMethod::Primary(_)) {
                outer_rows = rows.map(|r| r.output);
            }
            steps.push(JoinStep {
                early,
                inner,
                kind,
                lateral,
                conditions,
                method,
            });
            if !anti {
                width += 1;
            }
        }
        Ok(JoinPlan {
            driver,
            selection,
            steps,
        })
    }
}
