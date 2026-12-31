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

//! SQL dependency validation. Only the current Access can acquire locks
//! and attach the fresh table handle to a reusable plan.

use super::{CachedRead, Key, PreparedMetadata, ReadPlan};
use crate::{rows::Access, select::AnalyzedSelect, CompileSettings};
use ::plan_cache::{PlanTemplate, PreparedQuery, Dependency};
use std::sync::Arc;

pub(super) enum Hit<'a, 'db> {
    Generic(Arc<ReadPlan>),
    Query {
        analyzed: AnalyzedSelect<'static, &'a Access<'db>>,
        saved: Arc<CachedRead>,
        qualified: bool,
    },
}

#[derive(Default)]
pub(crate) struct PlanCache {
    pub(super) sources: ::plan_cache::PlanCache<CachedRead, ReadPlan>,
    scope: Option<Box<Scope>>,
}

// All entries use the same settings. Keep one lazy copy per session.
struct Scope {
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
        if self.scope.as_ref()?.settings != settings { return None; }
        Some(self.sources.keys())
    }

    pub(crate) fn forget(&mut self, metadata: &PreparedMetadata) {
        self.sources.forget(&metadata.usage);
        if self.sources.is_empty() { self.clear(); }
    }

    pub(super) fn current(&mut self, access: &Access<'_>, settings: CompileSettings) -> bool {
        // Changes to functions and operators need not change the table version.
        // Never publish or import bindings from private or old snapshots.
        let Some(generation) = access.snapshot.catalog_generation() else { return false };
        let Some((_, session)) = access.settings else { return false };
        if !access.bindings.borrow().is_empty() || !access.common.is_empty() || !access.transition_tables.is_empty() {
            return false;
        }
        let role = session.current_role();
        let path = session.search_path();
        let random_page_cost = session.random_page_cost();
        if !self.scope.as_ref().is_some_and(|scope| scope.generation == generation
            && scope.role == role && scope.path == path && scope.settings == settings
            && scope.random_page_cost == random_page_cost)
        {
            self.sources = Default::default();
            self.scope = Some(Box::new(Scope { generation, role, random_page_cost, path: path.to_vec(), settings }));
        }
        true
    }

    pub(super) fn revalidate<'a, 'db>(
        &mut self, access: &'a Access<'db>, request: super::Source<'_>, metadata: &PreparedMetadata,
    ) -> error::Result<Option<Hit<'a, 'db>>> {
        let usage = &metadata.usage;
        let mode = super::mode(access.settings.ok_or_else(sql_error::invalid_row)?.1);
        self.sources.lookup(|key| key.matches(usage, request.sql), |dependency, prepared| {
            metadata.validate_records(access.resolver()?)?;
            if let Some(plan) = prepared.choose_generic(mode, usage, !metadata.parameters.is_empty()) {
                if !metadata.parameters.iter().enumerate().all(|(i, ty)| plan.executable.parameter_type(i) == ty.as_ref()) {
                    return Ok(None);
                }
                return Ok(rebind(access, dependency, plan)?.map(Hit::Generic));
            }
            let Some(query) = prepared.analyzed() else { return Ok(None) };
            let analyzed = query.revalidate(access, dependency, request.settings, metadata)?;
            Ok(analyzed.map(|analyzed| Hit::Query {
                analyzed, saved: query.clone(), qualified: dependency.schema.is_some(),
            }))
        })
    }

    pub(super) fn insert(
        &mut self, key: Key, table: &catalog::Relation, qualified: bool,
        query: PreparedQuery<CachedRead, ReadPlan>,
    ) {
        let dependency = Dependency {
            schema: qualified.then(|| table.schema_name.clone()),
            table: table.name.clone(),
            version: table.version(),
        };
        self.sources.insert(key, dependency, query);
    }
}

pub(super) fn rebind(
    access: &Access<'_>, dependency: &Dependency, plan: &PlanTemplate<ReadPlan>,
) -> error::Result<Option<Arc<ReadPlan>>> {
    let table = access.cached_table(catalog::TableName {
        schema: dependency.schema.as_deref().unwrap_or(""), table: &dependency.table,
    })?;
    let Some(table) = table.filter(|t| !t.has_descendants() && t.version() == dependency.version) else {
        return Ok(None);
    };
    access.bind(table);
    Ok(Some(plan.executable.clone()))
}
