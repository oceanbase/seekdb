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


//! A materialized CTE owns fresh rows each time. A consumer that references
//! only slot zero can reuse its plan across recursive steps and executions.

use super::{admission, planner, shape, snapshot, CachedStatement, PlanCache, StatementPlans};
use crate::{rows::{Access, Source}, select::ReadPlan, PreparedMetadata, QuerySource};
use ::plan_cache::{Key, PlanDecision, TemplateCost};
use std::sync::Arc;

pub(super) struct CommonTemplate {
    columns: Vec<(Vec<u8>, sql_types::ColumnDesc)>,
    plan: Arc<ReadPlan>,
}

pub(crate) struct CommonAttempt<'a> {
    pub(crate) decision: PlanDecision,
    pub(crate) recursive: bool,
    plans: Option<&'a mut StatementPlans>,
    metadata: &'a PreparedMetadata,
    sql: &'a [u8],
}

impl PlanCache {
    pub(crate) fn common_attempt<'a>(
        &'a mut self, access: &Access<'_>, query: QuerySource<'a>, metadata: &'a PreparedMetadata,
    ) -> error::Result<CommonAttempt<'a>> {
        let decision = planner::decision(access, metadata)?;
        let clause = query.node.materialized_with_clause();
        let mut definitions = clause.definitions();
        let plans = if decision.allows(TemplateCost::Stable) && shape::bounded(query.source, metadata)
            && definitions.len() == 1 && definitions.next().is_some_and(|def|
                def.query.as_query().is_some() && def.search.is_none() && def.cycle.is_none())
        {
            self.open(access, query.settings)
        } else { None };
        Ok(CommonAttempt { plans, decision, recursive: clause.is_recursive(), metadata, sql: query.source })
    }
}

impl CommonAttempt<'_> {
    pub(crate) fn plan(&mut self, access: &Access<'_>, part: QuerySource<'_>) -> error::Result<Option<Arc<ReadPlan>>> {
        let Some(plans) = self.plans.as_deref_mut() else { return Ok(None) };
        let [work] = access.common else { return Ok(None) };
        if work.implicit_suffix.unwrap_or(0) != 0 || work.columns.len() > shape::MAX_COLUMNS { return Ok(None); }
        let metadata = self.metadata;
        let hit = plans.lookup(|key| key.matches(&metadata.usage, self.sql), |entry| -> error::Result<_> {
            let CachedStatement::Common(template) = entry else { return Ok(None) };
            let same = template.columns.len() == work.columns.len()
                && template.columns.iter().zip(&work.columns).all(|((name, ty), c)| *name == c.name && *ty == c.descriptor);
            Ok((same && template.plan.matches_parameters(&metadata.parameters)).then(|| template.plan.clone()))
        })?;
        if let Some(plan) = hit {
            self.decision.consider(TemplateCost::Stable);
            return Ok(Some(plan));
        }
        let analyzed = planner::analyze(access, part, metadata)?;
        let q = &analyzed.query;
        let reusable = analyzed.single_base_table().is_some_and(|t| matches!(t.handle, Source::Common(_, 0)))
            && q.relations.len() == 1 && q.subqueries.is_empty() && q.common_tables.is_empty()
            && q.set.is_none() && !q.locks_rows() && q.warnings.is_empty() && snapshot::reusable(q);
        let plan = Arc::new(analyzed.plan(access.resolver()?)?);
        if reusable && plan.reusable_block() && plan.matches_parameters(&metadata.parameters)
            && plan.planning_memory().allocated_bytes <= admission::MAX_BLOCK_PLAN_BYTES
        {
            let columns = work.columns.iter().map(|c| (c.name.clone(), c.descriptor.clone())).collect();
            let entry = CommonTemplate { columns, plan: plan.clone() };
            plans.insert(Key::statement(&metadata.usage, self.sql), CachedStatement::Common(entry));
            self.decision.consider(TemplateCost::Stable);
        }
        Ok(Some(plan))
    }
}
