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
use super::{prepared::{PlanChoice, PlanUsage}, PreparedMetadata, ReadExecution, ReadPlan};
use crate::{rows::Access, CompileSettings, QuerySource};
use parser::{BinaryOperator, NodeKind};
use sql_types::{Oid, SqlType};
use std::{collections::VecDeque, sync::{Arc, Weak}};
use values::ScalarValue;

mod literal;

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
    Statement(Weak<PlanUsage>, Box<[u8]>),
    Literal { prefix: Box<[u8]>, suffix: Box<[u8]>, max: u64 },
}

struct Entry {
    key: Key,
    table: String,
    plan: Arc<ReadPlan>,
}

// A single relation version covers a direct projection and one equality.
// A physical point scan alone doesn't exclude subqueries or volatile filters.
fn operand(source: QuerySource<'_>) -> Option<parser::AstExpr<'_>> {
    let query = source.node.as_query()?;
    let [table] = query.sources() else { return None };
    let table = table.as_named_table()?;
    if source.source.len() > MAX_SOURCE || table.schema.is_some() || table.only
        || !query.has_only_projection_source_filter_limit() || query.limit().is_some()
        || !query.hints().is_empty() || query.projections().len() != 1
    {
        return None;
    }
    query.projections().next()?.expression().as_node().column_path()?;
    let (BinaryOperator::Equal, left, right) = query.filter()?.binary()? else { return None };
    left.as_node().column_path()?;
    Some(right)
}

pub(super) fn parameter<'a>(source: QuerySource<'_>, metadata: &'a PreparedMetadata) -> Option<&'a SqlType> {
    let [Some(ty)] = metadata.parameters.as_slice() else { return None };
    if !matches!(ty.oid(), Oid::INT2 | Oid::INT4 | Oid::INT8) { return None; }
    (operand(source)?.kind() == NodeKind::Parameter).then_some(ty)
}

pub(super) fn cacheable(access: &Access<'_>, plan: &ReadPlan, ty: &SqlType) -> Option<catalog::Relation> {
    if plan.requires_transaction || plan.locks_rows || plan.parameter_type(0) != Some(ty)
        || !matches!(plan.columns(), [column] if !column.computed)
        || access.bindings.borrow().len() != 1
    {
        return None;
    }
    let table = access.resolve(plan.primary_parameter_table()?).ok()?;
    (!table.is_partitioned() && !table.has_descendants() && !table.has_row_security()).then_some(table)
}

impl PlanCache {
    pub(super) fn forget(&mut self, metadata: &PreparedMetadata) {
        self.entries.retain(|entry| !matches!(&entry.key, Key::Statement(owner, _)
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

    fn insert(&mut self, key: Key, table: &catalog::Relation, plan: ReadPlan) -> Arc<ReadPlan> {
        self.entries.retain(|entry| !matches!(&entry.key, Key::Statement(owner, _) if owner.strong_count() == 0));
        if self.entries.len() == MAX_PLANS {
            self.entries.pop_front();
        }
        let plan = Arc::new(plan);
        self.entries.push_back(Entry { key, table: table.name.clone(), plan: plan.clone() });
        plan
    }

    fn lookup(&mut self, access: &Access<'_>, ty: &SqlType,
        matches: impl Fn(&Key) -> bool) -> error::Result<Option<Arc<ReadPlan>>>
    {
        let Some(index) = self.entries.iter().position(|e| matches(&e.key)) else { return Ok(None) };
        let entry = &self.entries[index];
        if entry.plan.parameter_type(0) == Some(ty) {
            // Resolve the name under today's search path, permissions and locks.
            let table = access.cached_table(catalog::TableName { schema: "", table: &entry.table })?;
            if let Some(table) = table.filter(|t| !t.has_descendants()
                && entry.plan.primary_parameter_table().is_some_and(|id| id.version == t.version()))
            {
                access.bind(table);
                return Ok(Some(entry.plan.clone()));
            }
        }
        self.entries.remove(index);
        Ok(None)
    }

    pub(super) fn prepared(&mut self, access: &Access<'_>, source: QuerySource<'_>,
        metadata: &PreparedMetadata, values: &[ScalarValue]) -> error::Result<ReadExecution>
    {
        let reusable = match values {
            [value] if metadata.usage.try_generic(access) => parameter(source, metadata)
                .filter(|_| self.current(access, source.settings))
                .map(|ty| (ty, value)),
            _ => None,
        };
        if let Some((ty, value)) = reusable {
            let hit = self.lookup(access, ty, |key| {
                matches!(key, Key::Statement(owner, sql)
                    if owner.as_ptr() == Arc::as_ptr(&metadata.usage) && sql.as_ref() == source.source)
            })?;
            if let Some(plan) = hit {
                metadata.records.validate(access.resolver()?, true)?;
                metadata.validate_result(plan.columns())?;
                return Ok(ReadExecution::Cached(plan, value.clone(), Some(PlanChoice::generic(metadata))));
            }
        }
        let (mut plan, _, choice) = super::prepared::plan(access, source, metadata, values, false)?;
        if let Some((ty, value)) = reusable.filter(|_| choice.generic) {
            if let Some(table) = cacheable(access, &plan, ty) {
                let key = Key::Statement(Arc::downgrade(&metadata.usage), source.source.into());
                let plan = self.insert(key, &table, plan);
                return Ok(ReadExecution::Cached(plan, value.clone(), Some(choice)));
            }
        }
        let values = crate::relation_names::bind(access, metadata.binding_parameters(), values)?.into_owned();
        if !choice.generic && plan.primary_parameter_table().is_some() {
            plan.specialize_primary_key(&values);
        }
        Ok(ReadExecution::Prepared(plan, values, choice))
    }
}
