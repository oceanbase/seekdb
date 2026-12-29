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

use crate::{Mode, PlanUsage};
use catalog_types::change::RelationVersion;
use std::sync::{Arc, Weak};

pub enum Key {
    Statement {
        owner: Weak<PlanUsage>,
        sql: Box<[u8]>,
    },
    Literal {
        prefix: Box<[u8]>,
        suffix: Box<[u8]>,
        max: u64,
    },
}

impl Key {
    pub fn matches(&self, usage: &Arc<PlanUsage>, sql: &[u8]) -> bool {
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
pub struct CachedPlan<P> {
    pub executable: Arc<P>,
    pub cost: Option<f64>,
}

/// Only generic plans may outlive execution. The SQL frontend supplies an
/// owned query with no borrowed parser data or live catalog handles.
pub struct CachedPlanSource<Q, P> {
    pub key: Key,
    pub dependency: Dependency,
    pub query: Option<Arc<Q>>,
    pub generic_plan: Option<CachedPlan<P>>,
}

impl<Q, P> CachedPlanSource<Q, P> {
    /// A plan saved in forced mode must still pass the cost check in auto.
    pub fn choose_generic(
        &self,
        mode: Mode,
        usage: &PlanUsage,
        has_parameters: bool,
    ) -> Option<&CachedPlan<P>> {
        self.generic_plan
            .as_ref()
            .filter(|plan| !has_parameters || mode.try_generic(usage, plan.cost))
    }
}
