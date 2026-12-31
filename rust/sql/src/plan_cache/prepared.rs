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


//! A text match can skip parsing. Only a snapshot-validated hit can skip
//! analysis or planning. A retry may turn any earlier text match into a miss.

use super::{eligibility, planner, PlanCache, ReadExecution, ReadPlans};
use crate::{
    rows::Access, select::{AnalyzedSelect, CachedRead, ReadDependency, ReadPlan},
    CompileSettings, PreparedMetadata, QuerySource,
};
use ::plan_cache::{Key, PlanDecision, PlanTemplate, PreparedQuery};
use std::sync::Arc;
use values::ScalarValue;

#[derive(Clone, Copy)]
pub(crate) enum Source<'a> {
    Parsed(QuerySource<'a>),
    Known { sql: &'a [u8], settings: CompileSettings },
}

enum Hit<'a, 'db> {
    Generic(Arc<ReadPlan>),
    Query {
        analyzed: AnalyzedSelect<'static, &'a Access<'db>>,
        saved: Arc<CachedRead>,
        qualified: bool,
    },
}

fn lookup<'a, 'db>(
    plans: &mut ReadPlans, access: &'a Access<'db>, sql: &[u8],
    settings: CompileSettings, metadata: &PreparedMetadata,
) -> error::Result<Option<Hit<'a, 'db>>> {
    let mode = super::mode(access.settings.ok_or_else(sql_error::invalid_row)?.1);
    plans.lookup(|key| key.matches(&metadata.usage, sql), |dependency, prepared| {
        metadata.validate_records(access.resolver()?)?;
        if let Some(plan) = prepared.choose_generic(mode, &metadata.usage, !metadata.parameters.is_empty()) {
            if !metadata.parameters.iter().enumerate().all(|(i, ty)| plan.executable.parameter_type(i) == ty.as_ref()) {
                return Ok(None);
            }
            return Ok(dependency.rebind(access)?.then(|| Hit::Generic(plan.executable.clone())));
        }
        let Some(query) = prepared.analyzed() else { return Ok(None) };
        let analyzed = query.revalidate(access, dependency, settings, metadata)?;
        Ok(analyzed.map(|analyzed| Hit::Query {
            analyzed, saved: query.clone(), qualified: dependency.qualified(),
        }))
    })
}

impl PlanCache {
    pub(crate) fn known_statement<'a>(
        &self, sql: &'a [u8], settings: CompileSettings, metadata: &PreparedMetadata,
    ) -> Option<Source<'a>> {
        let sql = sql.trim_ascii();
        self.keys(settings)?.any(|key| key.matches(&metadata.usage, sql))
            .then_some(Source::Known { sql, settings })
    }

    pub(crate) fn prepared(
        &mut self, access: &Access<'_>, request: Source<'_>,
        metadata: &PreparedMetadata, values: &[ScalarValue],
    ) -> error::Result<ReadExecution> {
        let (sql, settings, candidate) = match request {
            Source::Known { sql, settings } => (sql, settings, true),
            Source::Parsed(q) => (q.source, q.settings, eligibility::candidate(q, metadata)),
        };
        let mut plans = if candidate { self.open(access, settings) } else { None };
        let hit = match plans.as_deref_mut() {
            Some(store) => lookup(store, access, sql, settings, metadata)?,
            None => None,
        };
        let parsed;
        let fresh = hit.is_none();
        let (analyzed, saved, qualified) = match hit {
            Some(Hit::Generic(plan)) => {
                metadata.validate_result(plan.columns())?;
                let decision = PlanDecision::generic(&metadata.usage);
                return Ok(ReadExecution::Cached(plan, values.to_vec(), Some(decision)));
            }
            Some(Hit::Query { analyzed, saved, qualified }) => (analyzed, Some(saved), qualified),
            None => {
                let source = match request {
                    Source::Parsed(query) => query,
                    Source::Known { .. } => {
                        parsed = crate::statement::parse(sql, settings)?;
                        let crate::Statement::Select { query, explain: None } = parsed.classify()? else {
                            return Err(sql_error::invalid_row());
                        };
                        query
                    }
                };
                let analyzed = planner::analyze(access, source, metadata)?;
                let saved = plans.as_ref().and_then(|_| CachedRead::capture(&analyzed, metadata)).map(Arc::new);
                (analyzed, saved, eligibility::qualified(source))
            }
        };
        let (mut plan, decision) = planner::build(access, analyzed, metadata, values, candidate, |_| None)?;
        let runtime_key = eligibility::parameterized_key(&plan);
        if let Some(store) = plans {
            let key = || Key::statement(&metadata.usage, sql);
            let template_cost = decision.template_cost(values.is_empty() || runtime_key);
            if let Some((cost, table)) = template_cost.and_then(|cost| {
                eligibility::cacheable(access, &plan).map(|table| (cost, table))
            }) {
                let plan = Arc::new(plan);
                let template = PlanTemplate { executable: plan.clone(), cost };
                store.insert(key(), ReadDependency::new(&table, qualified), PreparedQuery::Planned { analyzed: saved, template });
                return Ok(ReadExecution::Cached(plan, values.to_vec(), Some(decision)));
            }
            // A custom plan can embed the bound key. Retain only its input.
            if let Some(query) = saved.filter(|_| fresh) {
                if let Some(table) = eligibility::dependency(access) {
                    store.insert(key(), ReadDependency::new(&table, qualified), PreparedQuery::Analyzed(query));
                }
            }
        }
        let values = crate::relation_names::bind(access, metadata.binding_parameters(), values)?.into_owned();
        if !decision.is_generic() && runtime_key {
            plan.specialize_primary_key(&values);
        }
        Ok(ReadExecution::Prepared(plan, values, decision))
    }
}
