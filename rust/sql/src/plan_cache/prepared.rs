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

use super::{eligibility::{self, Candidate}, planner, snapshot::CachedRead, PlanCache, ReadExecution, ReadPlans};
use crate::{
    rows::Access, select::{AnalyzedSelect, ReadPlan},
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

impl<'a> Source<'a> {
    // An invalidated text hit needs the original SQL again. Keep the parser
    // owner in the caller until planning has consumed all borrowed nodes.
    fn query<'q>(self, parsed: &'q mut Option<crate::ParsedStatement<'a>>) -> error::Result<QuerySource<'q>>
    where 'a: 'q {
        match self {
            Self::Parsed(query) => Ok(query),
            Self::Known { sql, settings } => {
                let statement = parsed.insert(crate::statement::parse(sql, settings)?);
                match statement.classify()? {
                    crate::Statement::Select { query, explain: None } => Ok(query),
                    _ => Err(sql_error::invalid_row()),
                }
            }
        }
    }
}

enum Hit<'a, 'db> {
    Generic(Arc<ReadPlan>, PlanDecision),
    Query {
        analyzed: Box<AnalyzedSelect<'static, &'a Access<'db>>>,
        saved: Arc<CachedRead>,
        qualified: bool,
    },
}

fn lookup<'a, 'db>(
    plans: &mut ReadPlans, access: &'a Access<'db>, sql: &[u8],
    settings: CompileSettings, metadata: &PreparedMetadata,
) -> error::Result<Option<Hit<'a, 'db>>> {
    plans.lookup(|key| key.matches(&metadata.usage, sql), |dependency, prepared| {
        metadata.validate_records(access.resolver()?)?;
        if let Some(template) = prepared.template() {
            let mut decision = planner::decision(access, metadata)?;
            if decision.consider(template.cost) {
                let plan = &template.executable;
                if !eligibility::compatible(plan, metadata) || !dependency.rebind(access)? { return Ok(None); }
                return Ok(Some(Hit::Generic(plan.clone(), decision)));
            }
        }
        let Some(query) = prepared.analyzed() else { return Ok(None) };
        let analyzed = query.revalidate(access, dependency, settings, metadata)?;
        Ok(analyzed.map(|analyzed| Hit::Query {
            analyzed: Box::new(analyzed), saved: query.clone(), qualified: dependency.qualified(),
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
        let (sql, settings, requested) = match request {
            Source::Known { sql, settings } => (sql, settings, None),
            Source::Parsed(q) => (q.source, q.settings, Some(eligibility::candidate(q, metadata))),
        };
        let mut plans = if requested != Some(Candidate::None) { self.open(access, settings) } else { None };
        let hit = match plans.as_deref_mut() {
            Some(store) => lookup(store, access, sql, settings, metadata)?,
            None => None,
        };
        let mut parsed = None;
        let fresh = hit.is_none();
        let (analyzed, saved, qualified, candidate) = match hit {
            Some(Hit::Generic(plan, decision)) => {
                metadata.validate_result(plan.columns())?;
                return Ok(ReadExecution::Cached(plan, values.to_vec(), Some(decision)));
            }
            Some(Hit::Query { analyzed, saved, qualified }) => {
                let candidate = if saved.block() { Candidate::Block } else { Candidate::Direct };
                (*analyzed, Some(saved), qualified, candidate)
            }
            None => {
                let source = request.query(&mut parsed)?;
                let analyzed = planner::analyze(access, source, metadata)?;
                let candidate = requested.unwrap_or_else(|| eligibility::candidate(source, metadata));
                let block = candidate == Candidate::Block;
                let saved = plans.as_ref().and_then(|_| CachedRead::capture(&analyzed, metadata, block)).map(Arc::new);
                // Never treat a rejected block as a single-table read, even
                // if optimization happens to leave only one physical scan.
                let candidate = if block && saved.is_none() { Candidate::None } else { candidate };
                (analyzed, saved, eligibility::qualified(source), candidate)
            }
        };
        let (mut plan, decision) = planner::build(access, analyzed, metadata, values, candidate, |_| None)?;
        let cost = decision.template_cost().filter(|_| eligibility::compatible(&plan, metadata));
        // Custom executions never replace an existing generic template.
        if let Some(store) = plans.filter(|_| candidate != Candidate::None && (fresh || cost.is_some())) {
            let key = || Key::statement(&metadata.usage, sql);
            match eligibility::admission(access, &plan, saved.as_deref(), qualified, cost) {
                Some((dependency, Some(cost))) => {
                    let plan = Arc::new(plan);
                    let template = PlanTemplate { executable: plan.clone(), cost };
                    store.insert(key(), dependency, PreparedQuery::Planned { analyzed: saved, template });
                    return Ok(ReadExecution::Cached(plan, values.to_vec(), Some(decision)));
                }
                Some((dependency, None)) if fresh => {
                    if let Some(query) = saved {
                        store.insert(key(), dependency, PreparedQuery::Analyzed(query));
                    }
                }
                _ => {}
            }
        }
        let values = crate::relation_names::bind(access, metadata.binding_parameters(), values)?.into_owned();
        if !decision.is_generic() && eligibility::parameterized_key(&plan) {
            plan.specialize_primary_key(&values);
        }
        Ok(ReadExecution::Prepared(plan, values, decision))
    }
}
