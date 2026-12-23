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

//! Dispatch sources to their planners. Nested queries re-enter Planner::block.
use super::{scan::{self, IndexPolicy}, subquery, BlockMode, Planner, ProjectionSpec};
use crate::{plan::*, LogicalPlan, PlanCatalog, Unsupported};

/// The policy belongs to this input only. Codegen receives the chosen
/// access method, never the hint or the search policy.
pub(super) struct PlannedInput<'sql, T, I> {
    pub input: Input<'sql, T, I>,
    pub policy: IndexPolicy,
}

impl<C: PlanCatalog> Planner<'_, C> {
    pub(super) fn source<'sql>(
        &mut self,
        node: LogicalPlan<'sql>,
        spec: &mut ProjectionSpec<'sql>,
        limit: crate::RowLimit,
        mode: BlockMode,
    ) -> Result<Source<'sql, C::Table, C::Index>, C::Error> {
        Ok(match node {
            mut node if mode == BlockMode::Correlated => {
                node.collect_inner_filters(&mut spec.filter)?;
                let input = self.joins(node, &mut spec.filter, mode, &[])?;
                Source::Join {
                    plan: JoinPlan::BindOuter(Box::new(input)),
                    positions: None,
                }
            }
            LogicalPlan::Scan { relation, table } => {
                self.plan_scan(spec, relation, &table, limit, mode == BlockMode::Parallel)?
            }
            LogicalPlan::Join { .. } | LogicalPlan::FunctionScan { .. } => {
                // Fulltext access requires a single scan.
                if scan::match_predicate(&spec.filter).is_some() {
                    return Err(Unsupported.into());
                }
                self.plan_join(node, &mut spec.filter)?
            }
            LogicalPlan::ScalarApply { outer, probes } => {
                let mut outer = *outer;
                let mut filters = outer.take_filters();
                outer.collect_inner_filters(&mut filters)?;
                let outer = self.joins(outer, &mut filters, BlockMode::Serial, &[])?;
                filters.append(&mut spec.filter);
                spec.filter = filters;
                Source::Apply {
                    outer,
                    probes: self.probes(probes)?,
                }
            }
            LogicalPlan::SubqueryFilter {
                outer,
                inner,
                predicates,
                test,
            } => Source::SubqueryFilter {
                outer: self.plan_input(*outer, BlockMode::Serial)?.input,
                inner: self.plan_input(*inner, BlockMode::Serial)?.input,
                use_membership: subquery::use_membership(&predicates, &test),
                predicates,
                test,
            },
            LogicalPlan::Append { branches } => Source::Append(
                branches
                    .into_iter()
                    .map(|b| self.block(b, BlockMode::Serial))
                    .collect::<Result<_, _>>()?,
            ),
            LogicalPlan::OneRow
                if spec.projection.len() == 1
                    && spec.filter.is_empty()
                    && spec.projection[0].expression.returns_set() =>
            {
                Source::Function
            }
            LogicalPlan::OneRow => Source::OneRow,
            LogicalPlan::Values { cells } => Source::Values(cells),
            LogicalPlan::Inline { .. } => Source::Inline(self.plan_input(node, BlockMode::Serial)?.input),
            LogicalPlan::ScalarSubquery { input } => {
                Source::ScalarSubquery(Box::new(self.block(*input, BlockMode::Serial)?))
            }
            _ => return Err(Unsupported.into()),
        })
    }

    pub(super) fn plan_input<'sql>(
        &mut self,
        node: LogicalPlan<'sql>,
        mode: BlockMode,
    ) -> Result<PlannedInput<'sql, C::Table, C::Index>, C::Error> {
        let mut policy = IndexPolicy::Search;
        let input = match node {
            LogicalPlan::Scan { table, .. } => {
                // Join probes cannot enforce index hint lists.
                policy = IndexPolicy::for_unmodeled_hints(table.index_hints.as_ref())?;
                let table = self.catalog.take_table(&table)?;
                if !table.ordinary {
                    return Err(Unsupported.into());
                }
                self.catalog.require_base(&table.handle)?;
                Input::Table {
                    table: table.handle,
                    slots: table.slots,
                    origin: table.origin,
                }
            }
            LogicalPlan::FunctionScan { argument, ordinality } => {
                let fields = argument.output_fields().into_iter()
                    .map(|(_, oid)| self.catalog.function_type(oid))
                    .collect::<Result<_, _>>()?;
                Input::Function { argument, ordinality, fields }
            }
            LogicalPlan::Inline {
                input,
                schema,
                alias,
                name,
                ..
            } => Input::Query {
                plan: Box::new(self.block(*input, mode)?),
                origin: ColumnOrigin {
                    schema,
                    alias,
                    table: name,
                    primary_key: None,
                },
            },
            _ => return Err(Unsupported.into()),
        };
        Ok(PlannedInput { input, policy })
    }
}
