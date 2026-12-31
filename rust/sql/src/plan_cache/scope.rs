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

//! One lazy store per session. A change in the compilation environment
//! invalidates the entire scope before the next lookup.

use super::{dependency::ReadDependency, snapshot::CachedRead};
use crate::{rows::Access, select::ReadPlan, CompileSettings, PreparedMetadata};
use ::plan_cache::{Key, PlanStore, PlanTemplate, PreparedQuery, TemplateCost};
use std::sync::Arc;

pub(super) type StatementPlans = PlanStore<CachedStatement>;

pub(super) enum CachedStatement {
    Read { dependency: ReadDependency, prepared: PreparedQuery<CachedRead, ReadPlan> },
    Write(Box<crate::write::WriteTemplate>),
    Common(super::common::CommonTemplate),
}

impl CachedStatement {
    pub(super) fn store_read(
        plans: &mut StatementPlans, key: Key, dependency: ReadDependency, analyzed: Option<Arc<CachedRead>>,
        plan: ReadPlan, cost: TemplateCost,
    ) -> Arc<ReadPlan> {
        let plan = Arc::new(plan);
        let template = PlanTemplate { executable: plan.clone(), cost };
        let prepared = PreparedQuery::Planned { analyzed, template };
        plans.insert(key, Self::Read { dependency, prepared });
        plan
    }
}

#[derive(Default)]
pub(crate) struct PlanCache {
    scope: Option<Box<Scope>>,
}

// All entries use the same settings. Keep one lazy copy per session.
struct Scope {
    plans: StatementPlans,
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

    pub(super) fn keys(&self, settings: CompileSettings) -> Option<impl Iterator<Item = &Key>> {
        let scope = self.scope.as_ref()?;
        (scope.settings == settings).then(|| {
            scope.plans.entries().filter_map(|(key, statement)|
                matches!(statement, CachedStatement::Read { .. }).then_some(key))
        })
    }

    pub(crate) fn forget(&mut self, metadata: &PreparedMetadata) {
        let Some(scope) = self.scope.as_mut() else { return };
        scope.plans.forget(&metadata.usage);
        if scope.plans.is_empty() { self.clear(); }
    }

    pub(super) fn open(&mut self, access: &Access<'_>, settings: CompileSettings) -> Option<&mut StatementPlans> {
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
                generation, role, random_page_cost, path: path.to_vec(), settings, plans: StatementPlans::default(),
            }));
        }
        Some(&mut self.scope.as_mut()?.plans)
    }
}
