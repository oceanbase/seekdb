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

//! A statement's analyzed query may be reused even when the planner
//! must build a fresh execution plan for every set of parameters.

use crate::{Mode, PlanStatistics, TemplateCost};
use catalog_types::change::RelationVersion;
use std::sync::{Arc, Weak};

pub enum Key {
    Statement {
        owner: Weak<PlanStatistics>,
        sql: Box<[u8]>,
    },
    Literal {
        prefix: Box<[u8]>,
        suffix: Box<[u8]>,
        max: u64,
    },
}

impl Key {
    pub fn matches(&self, usage: &Arc<PlanStatistics>, sql: &[u8]) -> bool {
        matches!(self, Self::Statement { owner, sql: saved }
            if owner.as_ptr() == Arc::as_ptr(usage) && saved.as_ref() == sql)
    }
}

/// The name must still resolve to this revision under the current search path.
pub struct Dependency {
    pub schema: Option<Arc<str>>,
    pub table: String,
    pub version: RelationVersion,
}

/// Execution keeps its own reference, so invalidation cannot free an active plan.
pub struct PlanTemplate<P> {
    pub executable: Arc<P>,
    pub cost: TemplateCost,
}

/// Custom executions retain only their input. A generic template can
/// coexist with that input for a later custom execution. Literal reads
/// retain only a template.
pub enum PreparedQuery<Q, P> {
    Analyzed(Arc<Q>),
    Planned {
        analyzed: Option<Arc<Q>>,
        template: PlanTemplate<P>,
    },
}

impl<Q, P> PreparedQuery<Q, P> {
    pub fn analyzed(&self) -> Option<&Arc<Q>> {
        match self {
            Self::Analyzed(query) => Some(query),
            Self::Planned { analyzed, .. } => analyzed.as_ref(),
        }
    }

    pub fn template(&self) -> Option<&PlanTemplate<P>> {
        match self {
            Self::Analyzed(_) => None,
            Self::Planned { template, .. } => Some(template),
        }
    }

    /// A plan saved in forced mode must still pass the cost check in auto.
    pub fn choose_generic(
        &self,
        mode: Mode,
        usage: &PlanStatistics,
        has_parameters: bool,
    ) -> Option<&PlanTemplate<P>> {
        self.template()
            .filter(|plan| !has_parameters || mode.try_generic(usage, plan.cost))
    }
}
