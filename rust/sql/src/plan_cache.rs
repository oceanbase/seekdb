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

//! Entry points for reusable read plans. The session owns a PlanCache and
//! supplies a fresh Access on each attempt. Only the winning execution records
//! a choice. EXPLAIN runs the same planner with an observer, without storing it.

mod eligibility;
mod literal;
mod planner;
mod store;

pub(crate) use planner::plan;
pub(crate) use ::plan_cache::{Mode, PlanDecision, PlanStatistics};
pub(crate) use store::PlanCache;

use crate::{rows::Access, select::{self, CachedRead, ReadPlan}, CompileSettings, PreparedMetadata, QuerySource};
use eligibility::{cacheable, candidate, parameterized_key, qualified};
use std::sync::Arc;
use ::plan_cache::{Key, PlanTemplate, PreparedQuery, TemplateCost};
use store::Hit;
use values::ScalarValue;

pub(crate) fn mode(settings: &variables::SessionSettings) -> Mode {
    use variables::{Key, Value};
    match settings.get(Key::PlanCacheMode) {
        Some(Value::Text(mode)) if mode == "force_generic_plan" => Mode::ForceGeneric,
        Some(Value::Text(mode)) if mode == "force_custom_plan" => Mode::ForceCustom,
        _ => Mode::Auto,
    }
}

pub(crate) enum ReadExecution {
    Ordinary(ReadPlan, Vec<ScalarValue>),
    Prepared(ReadPlan, Vec<ScalarValue>, PlanDecision),
    Cached(Arc<ReadPlan>, Vec<ScalarValue>, Option<PlanDecision>),
}

impl ReadExecution {
    pub(crate) fn record(&self) {
        if let Self::Prepared(_, _, choice) | Self::Cached(_, _, Some(choice)) = self {
            choice.record();
        }
    }

    pub(crate) fn fresh_parts(&mut self) -> Option<(&mut ReadPlan, &[ScalarValue])> {
        match self {
            Self::Ordinary(plan, values) | Self::Prepared(plan, values, _) => Some((plan, values)),
            Self::Cached(..) => None,
        }
    }

    pub(crate) fn parts(&self) -> (&ReadPlan, &[ScalarValue]) {
        match self {
            Self::Ordinary(plan, values) | Self::Prepared(plan, values, _) => (plan, values),
            Self::Cached(plan, values, _) => (plan, values),
        }
    }
}

// A source hit only identifies an already parsed read. It grants no
// permission to run the plan before checking the executing snapshot.
#[derive(Clone, Copy)]
pub(crate) struct Source<'a> {
    sql: &'a [u8],
    settings: CompileSettings,
    node: Option<&'a parser::Node>,
}

impl<'a> From<QuerySource<'a>> for Source<'a> {
    fn from(query: QuerySource<'a>) -> Self {
        Self { sql: query.source, settings: query.settings, node: Some(query.node) }
    }
}

// Protocol statements outside the prepared read path count their use at
// dispatch. Prepared reads count only the chosen plan after any retries.
pub(crate) fn record_dispatch(
    statement: &crate::Statement<'_>, metadata: &PreparedMetadata, settings: &variables::SessionSettings,
) {
    if matches!(statement, crate::Statement::Select { query, explain: None } if candidate(*query, metadata)) {
        return;
    }
    metadata.usage.record(metadata.parameters.is_empty() || mode(settings) == Mode::ForceGeneric);
}

impl PlanCache {
    pub(crate) fn read(
        &mut self, access: &Access<'_>, query: QuerySource<'_>,
        prepared: Option<(&PreparedMetadata, &[ScalarValue])>,
    ) -> error::Result<ReadExecution> {
        let (types, values) = if let Some((metadata, values)) = prepared {
            if candidate(query, metadata) {
                return self.prepared(access, query.into(), metadata, values);
            }
            metadata.validate_records(access.resolver()?)?;
            (metadata.binding_parameters(), values)
        } else {
            if let Some(execution) = self.simple(access, query)? {
                return Ok(execution);
            }
            (binding::state::Parameters::Simple, &[][..])
        };
        let mut plan = select::plan_read(access, query, types, select::ScanParameters::Execute(values))?;
        let values = crate::relation_names::bind(access, types, values)?.into_owned();
        if !values.is_empty() && access.settings.is_some_and(|(_, s)| mode(s) == Mode::ForceCustom) {
            plan.specialize_primary_key(&values);
        }
        Ok(ReadExecution::Ordinary(plan, values))
    }

    pub(crate) fn known_statement<'a>(&self, sql: &'a [u8], settings: CompileSettings,
        metadata: &PreparedMetadata) -> Option<Source<'a>>
    {
        let sql = sql.trim_ascii();
        self.keys(settings)?.any(|key| key.matches(&metadata.usage, sql))
            .then_some(Source { sql, settings, node: None })
    }

    pub(crate) fn prepared(
        &mut self, access: &Access<'_>, request: Source<'_>,
        metadata: &PreparedMetadata, values: &[ScalarValue],
    ) -> error::Result<ReadExecution> {
        let usage = &metadata.usage;
        let candidate = request.node.is_none_or(|node| candidate(QuerySource {
            node, settings: request.settings, source: request.sql,
        }, metadata));
        let reusable = candidate && self.current(access, request.settings);
        let hit = if reusable { self.revalidate(access, request, metadata)? } else { None };
        let parsed;
        let fresh = hit.is_none();
        let (analyzed, saved, qualified) = match hit {
            Some(Hit::Generic(plan)) => {
                metadata.validate_result(plan.columns())?;
                return Ok(ReadExecution::Cached(plan, values.to_vec(), Some(PlanDecision::generic(usage))));
            }
            Some(Hit::Query { analyzed, saved, qualified }) => (analyzed, Some(saved), qualified),
            None => {
                let source = if let Some(node) = request.node {
                    QuerySource { node, settings: request.settings, source: request.sql }
                } else {
                    // The lookup may have identified the SQL before a DDL or lock retry.
                    parsed = crate::statement::parse(request.sql, request.settings)?;
                    let crate::Statement::Select { query, explain: None } = parsed.classify()? else {
                        return Err(sql_error::invalid_row());
                    };
                    query
                };
                let analyzed = planner::analyze(access, source, metadata)?;
                let saved = if reusable { CachedRead::capture(&analyzed, metadata).map(Arc::new) } else { None };
                (analyzed, saved, qualified(source))
            }
        };
        let (mut plan, choice) = planner::build(access, analyzed, metadata, values, candidate, |_| None)?;
        let runtime_key = parameterized_key(&plan);
        if reusable {
            let key = || Key::Statement { owner: Arc::downgrade(usage), sql: request.sql.into() };
            if let Some(cost) = choice.template_cost(values.is_empty() || runtime_key) {
                if let Some(table) = cacheable(access, &plan) {
                    let plan = Arc::new(plan);
                    let template = PlanTemplate { executable: plan.clone(), cost };
                    self.insert(key(), &table, qualified, PreparedQuery::Planned { analyzed: saved, template });
                    return Ok(ReadExecution::Cached(plan, values.to_vec(), Some(choice)));
                }
            }
            // A custom plan can embed the bound key. Retain only its input.
            if let Some(query) = saved.filter(|_| fresh) {
                if let Some(table) = eligibility::dependency(access) {
                    self.insert(key(), &table, qualified, PreparedQuery::Analyzed(query));
                }
            }
        }
        let values = crate::relation_names::bind(access, metadata.binding_parameters(), values)?.into_owned();
        if !choice.is_generic() && runtime_key {
            plan.specialize_primary_key(&values);
        }
        Ok(ReadExecution::Prepared(plan, values, choice))
    }
}
