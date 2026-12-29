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

//! Session-owned templates. Registration, plan choice and template reuse
//! have separate lifetimes. Only the current Access owns relation bindings.
use crate::plan_cache::{Mode, PlanChoice, PlanUsage};
use super::{PreparedMetadata, ReadExecution, ReadPlan};
use crate::{rows::Access, CompileSettings, QuerySource};
use std::{collections::VecDeque, sync::{Arc, Weak}};
use values::ScalarValue;

mod eligibility;
mod literal;

pub(super) use eligibility::{cacheable, candidate, parameterized_key};
use eligibility::{direct_read, qualified};

// Bound the number and shape of retained plans. An unused session allocates nothing.
const MAX_PLANS: usize = 16;
const MAX_SOURCE: usize = 256;

#[derive(Default)]
pub(super) struct PlanCache {
    entries: VecDeque<Entry>,
    scope: Option<Box<Scope>>,
}

// All entries use the same settings. Keep one lazy copy per session.
struct Scope {
    generation: u64,
    role: u32,
    path: Vec<String>,
    settings: CompileSettings,
}

enum Key {
    // Metadata clones share one usage identity. A cached plan must not keep
    // the statement alive, or be inherited by the next use of its name.
    Statement { owner: Weak<PlanUsage>, sql: Box<[u8]>, cost: Option<f64> },
    Literal { prefix: Box<[u8]>, suffix: Box<[u8]>, max: u64 },
}

struct Entry {
    key: Key,
    schema: Option<Arc<str>>,
    table: String,
    plan: Arc<ReadPlan>,
}

// A source hit only identifies an already parsed read. It grants no
// permission to run the plan before checking the executing snapshot.
#[derive(Clone, Copy)]
pub(super) struct Source<'a> {
    sql: &'a [u8],
    settings: CompileSettings,
    node: Option<&'a parser::Node>,
}

impl<'a> From<QuerySource<'a>> for Source<'a> {
    fn from(query: QuerySource<'a>) -> Self {
        Self { sql: query.source, settings: query.settings, node: Some(query.node) }
    }
}

impl PlanCache {
    pub(super) fn forget(&mut self, metadata: &PreparedMetadata) {
        self.entries.retain(|entry| !matches!(&entry.key, Key::Statement { owner, .. }
            if owner.as_ptr() == Arc::as_ptr(&metadata.usage)));
        if self.entries.is_empty() { *self = Self::default(); }
    }

    fn current(&mut self, access: &Access<'_>, settings: CompileSettings) -> bool {
        // Changes to functions and operators need not change the table version.
        // Never publish or import bindings from private or old snapshots.
        let Some(generation) = access.snapshot.catalog_generation() else { return false };
        let Some((_, session)) = access.settings else { return false };
        if !access.bindings.borrow().is_empty() { return false; }
        let role = session.current_role();
        let path = session.search_path();
        if !self.scope.as_ref().is_some_and(|scope| scope.generation == generation
            && scope.role == role && scope.path == path && scope.settings == settings)
        {
            self.entries.clear();
            self.scope = Some(Box::new(Scope { generation, role, path: path.to_vec(), settings }));
        }
        true
    }

    fn insert(&mut self, key: Key, table: &catalog::Relation, qualified: bool, plan: ReadPlan) -> Arc<ReadPlan> {
        self.entries.retain(|entry| match (&entry.key, &key) {
            (Key::Statement { owner, .. }, Key::Statement { owner: new, .. }) =>
                owner.strong_count() != 0 && !Weak::ptr_eq(owner, new),
            (Key::Statement { owner, .. }, _) => owner.strong_count() != 0,
            _ => true,
        });
        if self.entries.len() == MAX_PLANS {
            self.entries.pop_front();
        }
        let plan = Arc::new(plan);
        let schema = qualified.then(|| table.schema_name.clone());
        self.entries.push_back(Entry { key, schema, table: table.name.clone(), plan: plan.clone() });
        plan
    }

    fn lookup(&mut self, access: &Access<'_>,
        matches: impl Fn(&Key, &ReadPlan) -> bool) -> error::Result<Option<Arc<ReadPlan>>>
    {
        let Some(index) = self.entries.iter().rposition(|e| matches(&e.key, &e.plan)) else { return Ok(None) };
        let entry = &self.entries[index];
        if let Some((id, _)) = entry.plan.template_scan() {
            // Resolve the name under today's search path, permissions and locks.
            let table = access.cached_table(catalog::TableName { schema: entry.schema.as_deref().unwrap_or(""), table: &entry.table })?;
            if let Some(table) = table.filter(|t| !t.has_descendants() && id.version == t.version()) {
                access.bind(table);
                let plan = entry.plan.clone();
                // A hot statement should survive a stream of one-off queries.
                if index + 1 != self.entries.len() {
                    if let Some(hit) = self.entries.remove(index) { self.entries.push_back(hit); }
                }
                return Ok(Some(plan));
            }
        }
        self.entries.remove(index);
        Ok(None)
    }

    pub(super) fn known_statement<'a>(&self, sql: &'a [u8], settings: CompileSettings,
        metadata: &PreparedMetadata) -> Option<Source<'a>>
    {
        if self.scope.as_ref()?.settings != settings { return None; }
        let sql = sql.trim_ascii();
        self.entries.iter().rev().any(|entry| matches!(&entry.key, Key::Statement { owner, sql: saved, .. }
            if owner.as_ptr() == Arc::as_ptr(&metadata.usage) && saved.as_ref() == sql))
            .then_some(Source { sql, settings, node: None })
    }

    pub(super) fn prepared(&mut self, access: &Access<'_>, request: Source<'_>,
        metadata: &PreparedMetadata, values: &[ScalarValue]) -> error::Result<ReadExecution>
    {
        let usage = &metadata.usage;
        let mode = access.settings.map(|(_, settings)| Mode::from_settings(settings));
        let reusable = (values.is_empty() || mode.is_some_and(|m| m.try_generic(usage, None)))
            && request.node.is_none_or(|node| candidate(QuerySource {
                node, settings: request.settings, source: request.sql,
            }, metadata))
            && self.current(access, request.settings);
        if reusable {
            let hit = self.lookup(access, |key, plan| {
                let Key::Statement { owner, sql, cost } = key else { return false };
                owner.as_ptr() == Arc::as_ptr(usage) && sql.as_ref() == request.sql
                    && (values.is_empty() || mode.is_some_and(|m| m.try_generic(usage, *cost)))
                    && metadata.parameters.iter().enumerate().all(|(i, ty)| plan.parameter_type(i) == ty.as_ref())
            })?;
            if let Some(plan) = hit {
                metadata.records.validate(access.resolver()?, true)?;
                metadata.validate_result(plan.columns())?;
                return Ok(ReadExecution::Cached(plan, values.to_vec(), Some(PlanChoice::generic(metadata))));
            }
        }
        let parsed;
        let source = if let Some(node) = request.node {
            QuerySource { node, settings: request.settings, source: request.sql }
        } else {
            // A lock retry, invalidation or switch to custom can turn a source
            // hit into a plan miss. Only now pay for parsing the saved text.
            parsed = super::parse(request.sql, request.settings)?;
            let crate::Statement::Select { query, explain: None } = parsed.classify()? else {
                return Err(sql_error::invalid_row());
            };
            query
        };
        let (mut plan, _, choice) = super::prepared::plan(access, source, metadata, values, false)?;
        if reusable && choice.generic {
            // Full scans with parameters must pass the cost comparison on
            // every auto execution, even when first built in forced mode.
            let stable = values.is_empty() || parameterized_key(&plan);
            let cost = choice.scan_cost();
            if let Some(table) = cacheable(access, &plan).filter(|_| stable || cost.is_some()) {
                let key = Key::Statement { owner: Arc::downgrade(usage), sql: source.source.into(), cost };
                let plan = self.insert(key, &table, qualified(source), plan);
                return Ok(ReadExecution::Cached(plan, values.to_vec(), Some(choice)));
            }
        }
        let values = crate::relation_names::bind(access, metadata.binding_parameters(), values)?.into_owned();
        if !choice.generic && parameterized_key(&plan) {
            plan.specialize_primary_key(&values);
        }
        Ok(ReadExecution::Prepared(plan, values, choice))
    }
}
