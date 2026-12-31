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

mod dependency;
mod eligibility;
mod literal;
mod planner;
mod prepared;
mod scope;
mod snapshot;

pub(crate) use literal::Literal;
pub(crate) use planner::plan;
pub(crate) use ::plan_cache::{Mode, PlanDecision, PlanStatistics};
pub(crate) use prepared::Source;
pub(crate) use scope::PlanCache;

use crate::{rows::Access, select::{self, ReadPlan}, PreparedMetadata, QuerySource};
use eligibility::{candidate, Candidate};
use std::sync::Arc;
use scope::ReadPlans;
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

    pub(crate) fn plan(&self) -> &ReadPlan {
        self.parts().0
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
    if matches!(statement, crate::Statement::Select { query, explain: None } if candidate(*query, metadata) != Candidate::None) {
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
            if candidate(query, metadata) != Candidate::None {
                return self.prepared(access, Source::Parsed(query), metadata, values);
            }
            metadata.validate_records(access.resolver()?)?;
            (metadata.binding_parameters(), values)
        } else {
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
