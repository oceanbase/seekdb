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
mod prepared;

pub(crate) use planner::plan;
pub(crate) use ::plan_cache::{Mode, PlanDecision, PlanStatistics};
pub(crate) use prepared::Source;

use crate::{rows::Access, select::{self, CachedRead, ReadDependency, ReadPlan}, CompileSettings, PreparedMetadata, QuerySource};
use eligibility::candidate;
use std::sync::Arc;
use ::plan_cache::{Key, PlanStore};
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

    pub(crate) fn into_decision(self) -> Option<PlanDecision> {
        match self {
            Self::Ordinary(..) => None,
            Self::Prepared(_, _, choice) => Some(choice),
            Self::Cached(_, _, choice) => choice,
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

type ReadPlans = PlanStore<ReadDependency, CachedRead, ReadPlan>;

#[derive(Default)]
pub(crate) struct PlanCache {
    scope: Option<Box<Scope>>,
}

// All entries use the same settings. Keep one lazy copy per session.
struct Scope {
    plans: ReadPlans,
    generation: u64,
    role: u32,
    random_page_cost: f64,
    path: Vec<String>,
    settings: CompileSettings,
}

impl PlanCache {
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    fn keys(&self, settings: CompileSettings) -> Option<impl Iterator<Item = &Key>> {
        let scope = self.scope.as_ref()?;
        (scope.settings == settings).then(|| scope.plans.keys())
    }

    pub(crate) fn forget(&mut self, metadata: &PreparedMetadata) {
        let Some(scope) = self.scope.as_mut() else { return };
        scope.plans.forget(&metadata.usage);
        if scope.plans.is_empty() { self.clear(); }
    }

    fn open(&mut self, access: &Access<'_>, settings: CompileSettings) -> Option<&mut ReadPlans> {
        // Changes to functions and operators need not change the table version.
        // Never publish or import bindings from private or old snapshots.
        let generation = access.snapshot.catalog_generation()?;
        let (_, session) = access.settings?;
        if !access.bindings.borrow().is_empty() || !access.common.is_empty() || !access.transition_tables.is_empty() {
            return None;
        }
        let role = session.current_role();
        let path = session.search_path();
        let random_page_cost = session.random_page_cost();
        if !self.scope.as_ref().is_some_and(|scope| scope.generation == generation
            && scope.role == role && scope.path == path && scope.settings == settings
            && scope.random_page_cost == random_page_cost)
        {
            self.scope = Some(Box::new(Scope {
                generation, role, random_page_cost, path: path.to_vec(), settings, plans: ReadPlans::default(),
            }));
        }
        Some(&mut self.scope.as_mut()?.plans)
    }

    pub(crate) fn read(
        &mut self, access: &Access<'_>, query: QuerySource<'_>,
        prepared: Option<(&PreparedMetadata, &[ScalarValue])>,
    ) -> error::Result<ReadExecution> {
        let (types, values) = if let Some((metadata, values)) = prepared {
            if candidate(query, metadata) {
                return self.prepared(access, Source::Parsed(query), metadata, values);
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
}
