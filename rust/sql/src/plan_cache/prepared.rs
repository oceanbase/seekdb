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

use super::{
    admission::{parameterized_key, Admission, Entry},
    shape::{candidate, Candidate},
    planner, PlanCache, ReadExecution, CachedStatement, StatementPlans,
};
use crate::{
    rows::Access, select::{AnalyzedSelect, ReadPlan}, CompileSettings, PreparedMetadata, QuerySource,
};
use ::plan_cache::{Key, PlanDecision};
use std::sync::Arc;
use values::ScalarValue;

#[derive(Clone, Copy)]
pub(crate) struct Source<'a> {
    sql: &'a [u8],
    settings: CompileSettings,
    parsed: Option<(&'a parser::Node, Candidate)>,
}

impl<'a> Source<'a> {
    pub(crate) fn parsed(query: QuerySource<'a>, metadata: &PreparedMetadata) -> Self {
        Self { sql: query.source, settings: query.settings, parsed: Some((query.node, candidate(query, metadata))) }
    }

    pub(super) fn bypass(&self) -> bool {
        matches!(self.parsed, Some((_, Candidate::Bypass)))
    }

    // A stale text hit must parse and classify the original statement again.
    fn resolve<'q>(
        self, owner: &'q mut Option<crate::ParsedStatement<'a>>, metadata: &PreparedMetadata,
    ) -> error::Result<(QuerySource<'q>, Candidate)>
    where 'a: 'q {
        if let Some((node, shape)) = self.parsed {
            return Ok((QuerySource { node, source: self.sql, settings: self.settings }, shape));
        }
        let statement = owner.insert(crate::statement::parse(self.sql, self.settings)?);
        let crate::Statement::Select { query, explain: None } = statement.classify()? else {
            return Err(sql_error::invalid_row());
        };
        Ok((query, candidate(query, metadata)))
    }
}

enum Hit<'a, 'db> {
    Generic(Arc<ReadPlan>, PlanDecision),
    Query {
        analyzed: Box<AnalyzedSelect<'static, &'a Access<'db>>>,
        admission: Admission,
    },
}

fn lookup<'a, 'db>(
    plans: &mut StatementPlans, access: &'a Access<'db>, sql: &[u8],
    settings: CompileSettings, metadata: &PreparedMetadata,
) -> error::Result<Option<Hit<'a, 'db>>> {
    plans.lookup(|key| key.matches(&metadata.usage, sql), |statement| {
        let CachedStatement::Read { dependency, prepared } = statement else { return Ok(None) };
        metadata.validate_records(access.resolver()?)?;
        if let Some(template) = prepared.template() {
            let mut decision = planner::decision(access, metadata)?;
            if decision.consider(template.cost) {
                let plan = &template.executable;
                if !plan.matches_parameters(&metadata.parameters) || !dependency.rebind(access, plan.locks_rows)? { return Ok(None); }
                return Ok(Some(Hit::Generic(plan.clone(), decision)));
            }
        }
        let Some(query) = prepared.analyzed() else { return Ok(None) };
        let analyzed = query.revalidate(access, dependency, settings, metadata)?;
        Ok(analyzed.map(|analyzed| Hit::Query {
            analyzed: Box::new(analyzed), admission: Admission::hit(dependency, query),
        }))
    })
}

impl PlanCache {
    pub(crate) fn known_statement<'a>(
        &self, sql: &'a [u8], settings: CompileSettings, metadata: &PreparedMetadata,
    ) -> Option<Source<'a>> {
        let sql = sql.trim_ascii();
        self.keys(settings)?.any(|key| key.matches(&metadata.usage, sql))
            .then_some(Source { sql, settings, parsed: None })
    }

    /// A generic hit executes immediately. An analyzed hit and a miss
    /// converge on the same planner and admission checks.
    pub(crate) fn prepared(
        &mut self, access: &Access<'_>, request: Source<'_>,
        metadata: &PreparedMetadata, values: &[ScalarValue],
    ) -> error::Result<ReadExecution> {
        let mut plans = if request.bypass() { None } else { self.open(access, request.settings) };
        let hit = match plans.as_deref_mut() {
            Some(store) => lookup(store, access, request.sql, request.settings, metadata)?,
            None => None,
        };
        let mut parsed = None;
        let (analyzed, admission) = match hit {
            Some(Hit::Generic(plan, decision)) => {
                metadata.validate_result(plan.columns())?;
                return Ok(ReadExecution::Cached(plan, values.to_vec(), Some(decision)));
            }
            Some(Hit::Query { analyzed, admission }) => (*analyzed, admission),
            None => {
                let (source, shape) = request.resolve(&mut parsed, metadata)?;
                let analyzed = planner::analyze(access, source, metadata)?;
                let admission = Admission::capture(shape, &analyzed, metadata, plans.is_some());
                (analyzed, admission)
            }
        };
        let (mut plan, decision) = planner::build(access, analyzed, metadata, values, admission.candidate(), |_| None)?;
        if let Some(store) = plans {
            let cost = decision.template_cost().filter(|_| plan.matches_parameters(&metadata.parameters));
            let key = || Key::statement(&metadata.usage, request.sql);
            match admission.entry(access, &plan, cost) {
                Some(Entry::Template(dependency, analyzed, cost)) => {
                    let plan = CachedStatement::store_read(store, key(), dependency, analyzed, plan, cost);
                    return Ok(ReadExecution::Cached(plan, values.to_vec(), Some(decision)));
                }
                Some(Entry::Analyzed(dependency, query)) => {
                    let prepared = ::plan_cache::PreparedQuery::Analyzed(query);
                    store.insert(key(), CachedStatement::Read { dependency, prepared });
                }
                None => {}
            }
        }
        let values = crate::relation_names::bind(access, metadata.binding_parameters(), values)?.into_owned();
        if !decision.is_generic() && parameterized_key(&plan) {
            plan.specialize_primary_key(&values);
        }
        Ok(ReadExecution::Prepared(plan, values, decision))
    }
}
