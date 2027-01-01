// Copyright (c) 2025 OceanBase.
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

use std::{collections::VecDeque, hash::{DefaultHasher, Hash, Hasher}, sync::Arc};

use crate::{CompileSettings, PointRead, QuerySource, Statement};

use values::ScalarValueView;
use query::Expr;

use super::{compile_read, parse, ReadExecution, ReadPlan};
use crate::rows::Access;

enum Shape {
    Literal { prefix: Vec<u8>, suffix: Vec<u8>, max_key: u64 },
    Prepared(Vec<u8>),
}

struct Entry {
    shape: Shape,
    settings: CompileSettings,
    table_name: String,
    plan: Arc<ReadPlan>,
}

fn rebind(access: &Access<'_>, table_name: &str, plan: &ReadPlan) -> error::Result<bool> {
    let current = access.cached_table(catalog::TableName {
        schema: "", table: table_name,
    })?;
    let Some(table) = current.filter(|table| {
        !table.has_descendants() && plan.primary_point_table().map(|id| id.version) == Some(table.version())
    }) else { return Ok(false) };
    access.bind(table);
    Ok(true)
}

fn parameter_table(
    access: &Access<'_>, plan: &ReadPlan, ty: &sql_types::SqlType,
) -> error::Result<Option<String>> {
    let Some(id) = plan.primary_point_table().filter(|_| {
        matches!(plan.columns(), [column] if !column.computed) && plan.parameter_type(0) == Some(ty)
    }) else { return Ok(None) };
    let table = access.resolve(id)?;
    Ok((!table.is_partitioned()).then(|| table.name.clone()))
}

impl Entry {
    fn retained_bytes(&self) -> Option<usize> {
        let (_, plan) = self.plan.generic_read()?;
        let sql = match &self.shape {
            Shape::Literal { prefix, suffix, .. } => prefix.capacity() + suffix.capacity(),
            Shape::Prepared(sql) => sql.capacity(),
        };
        // Include space for the Arc header and spare slots in the growing deque.
        Some(plan + sql + self.table_name.capacity() + 2 * size_of::<usize>()
            + 2 * size_of::<(Entry, executor::Reservation)>())
    }

    fn matches(&self, point: PointRead<'_>, settings: CompileSettings) -> bool {
        matches!(&self.shape, Shape::Literal { prefix, suffix, .. }
            if (prefix.as_slice(), suffix.as_slice()) == point.shape() && self.settings == settings
                && self.plan.parameter_type(0) == Some(Expr::signed_integer_type(point.value())))
    }

    fn bind(&self, point: PointRead<'_>) -> error::Result<ReadExecution> {
        let ty = self.plan.parameter_type(0).ok_or_else(sql_error::invalid_parameters)?;
        let key = ScalarValueView::signed_with_type(ty, point.value())
            .map_err(|_| sql_error::invalid_parameters())?;
        Ok(ReadExecution::Point(Arc::clone(&self.plan), key.into_owned()))
    }
}

#[derive(Default)]
pub(super) struct PointReads {
    entries: VecDeque<(Entry, executor::Reservation)>,
    memory: Option<executor::MemoryBudget>,
    recent: VecDeque<u64>,
    generation: u64,
}

impl PointReads {
    pub(super) fn new(memory: executor::MemoryBudget) -> Self {
        Self { memory: Some(memory), ..Self::default() }
    }

    pub(super) fn clear(&mut self) {
        self.entries = VecDeque::new();
        self.recent = VecDeque::new();
    }

    // Remember only a fingerprint on the first literal lookup. A collision
    // can admit a plan early, never match a plan for execution.
    fn seen_before(&mut self, point: PointRead<'_>) -> bool {
        const HISTORY: usize = 64;
        let mut hash = DefaultHasher::new();
        point.shape().hash(&mut hash);
        let key = hash.finish();
        if self.recent.contains(&key) {
            return true;
        }
        if self.recent.len() == HISTORY {
            self.recent.pop_front();
        }
        self.recent.push_back(key);
        false
    }

    // pg_operator and pg_proc can change without a table revision.
    // Private and older snapshots must neither import nor publish templates.
    fn current(&mut self, access: &Access<'_>) -> bool {
        let Some(generation) = access.snapshot.catalog_generation() else { return false };
        if self.generation != generation {
            self.clear();
            self.generation = generation;
        }
        true
    }

    fn insert(&mut self, entry: Entry) {
        // One-shot compilation has no cache budget. A rejected plan is
        // still executed by the caller and never changes the query result.
        let Some(memory) = &self.memory else { return };
        let Some(bytes) = entry.retained_bytes() else { return };
        let available = memory.remaining();
        if bytes > available {
            let reclaim = self.entries.iter().map(|(_, charge)| charge.bytes()).sum::<usize>();
            if bytes - available > reclaim {
                return;
            }
            while memory.remaining() < bytes && !self.entries.is_empty() {
                self.entries.pop_front();
            }
        }
        let mut charge = memory.reserve();
        if charge.grow(bytes).is_ok() {
            self.entries.push_back((entry, charge));
        }
    }

    // Only a direct column lookup has all its dependencies covered by
    // the table revision. Other statements still plan from type hints
    // alone, but must bind their relations again on each snapshot.
    pub(super) fn generic(
        &mut self, access: &Access<'_>, query: QuerySource<'_>,
        metadata: &super::PreparedMetadata, value: &values::ScalarValue,
    ) -> error::Result<ReadExecution> {
        let [Some(ty)] = metadata.parameters.as_slice() else { return Err(sql_error::invalid_parameters()) };
        let compile = || super::plan_read(access, query, metadata.binding_parameters(),
            super::ScanParameters::Execute(std::slice::from_ref(value)));
        if !self.current(access) {
            let plan = compile()?;
            metadata.validate_result(plan.columns())?;
            return Ok(ReadExecution::Ordinary(plan, vec![value.clone()]));
        }
        if let Some(index) = self.entries.iter().position(|(entry, _)| {
            matches!(&entry.shape, Shape::Prepared(sql) if sql == query.source)
                && entry.settings == query.settings && entry.plan.parameter_type(0) == Some(ty)
        }) {
            let (entry, _) = &self.entries[index];
            if rebind(access, &entry.table_name, &entry.plan)? {
                metadata.validate_result(entry.plan.columns())?;
                return Ok(ReadExecution::Point(Arc::clone(&entry.plan), value.clone()));
            }
            self.entries.remove(index);
        }
        let plan = compile()?;
        metadata.validate_result(plan.columns())?;
        if let Some(table_name) = parameter_table(access, &plan, ty)? {
            let plan = Arc::new(plan);
            self.insert(Entry {
                shape: Shape::Prepared(query.source.to_vec()), settings: query.settings,
                table_name, plan: Arc::clone(&plan),
            });
            return Ok(ReadExecution::Point(plan, value.clone()));
        }
        Ok(ReadExecution::Ordinary(plan, vec![value.clone()]))
    }

    pub(super) fn contains(
        &self,
        point: PointRead<'_>,
        settings: CompileSettings,
    ) -> bool {
        self.entries
            .iter()
            .any(|(entry, _)| entry.matches(point, settings))
    }

    pub(super) fn compile(
        &mut self,
        access: &Access<'_>,
        point: PointRead<'_>,
        query: Option<QuerySource<'_>>,
        settings: CompileSettings,
    ) -> error::Result<ReadExecution> {
        if !self.current(access) {
            return compile_literal(access, point, query, settings);
        }
        if let Some(index) = self
            .entries
            .iter()
            .position(|(entry, _)| entry.matches(point, settings))
        {
            let (entry, _) = &self.entries[index];
            let Shape::Literal { max_key, .. } = entry.shape else { unreachable!() };
            if point.value() as u64 > max_key {
                return compile_literal(access, point, query, settings);
            }
            if rebind(access, &entry.table_name, &entry.plan)? {
                return entry.bind(point);
            }
            self.entries.remove(index);
        }

        if let Some(entry) = compile_template(access, point, settings) {
            let execution = entry.bind(point)?;
            if self.memory.is_some() && self.seen_before(point) {
                self.insert(entry);
            }
            return Ok(execution);
        }

        compile_literal(access, point, query, settings)
    }
}

fn compile_template(
    access: &Access<'_>,
    point: PointRead<'_>,
    settings: CompileSettings,
) -> Option<Entry> {
    let template = point.template();
    let parsed = parse(&template, settings).ok()?;
    let Statement::Select {
        query,
        explain: None,
    } = parsed.classify().ok()?
    else {
        return None;
    };
    // Inferring the parameter from a BIGINT key would turn int84eq into int8eq.
    let literal = Expr::signed_integer_type(point.value());
    let parameters = [Some(literal.clone())];
    let resolver = access.resolver().ok()?;
    // A point plan caches one table version. A partition tree must be
    // routed again for each literal in the current snapshot.
    let analyzed = crate::select::analyze_select(
        resolver,
        b"",
        query,
        crate::select::SelectPurpose::Execute(binding::state::Parameters::Prepared(&parameters)),
        || Ok(access),
    ).ok()?;
    let base = analyzed.single_base_table()?;
    base.primary_key?;
    let crate::rows::Source::Stored(source, _, None) = &base.handle else { return None };
    if source.is_partitioned() {
        return None;
    }
    let plan = analyzed.plan(resolver).ok()?;
    // The relation version covers a direct column read. A computed value
    // such as current_schema also depends on namespaces with no such table.
    if !matches!(plan.columns(), [column] if !column.computed) {
        return None;
    }
    let table = access.resolve(plan.primary_point_table()?).ok()?;
    if plan.parameter_type(0)? != literal {
        return None;
    }
    let max_key = table.codec().max_primary_key()?;
    if point.value() as u64 > max_key {
        return None;
    }
    let (prefix, suffix) = point.shape();
    Some(Entry {
        shape: Shape::Literal { prefix: prefix.to_vec(), suffix: suffix.to_vec(), max_key },
        settings,
        table_name: table.name.clone(),
        plan: Arc::new(plan),
    })
}

fn compile_literal(
    access: &Access<'_>,
    point: PointRead<'_>,
    query: Option<QuerySource<'_>>,
    settings: CompileSettings,
) -> error::Result<ReadExecution> {
    let bind = |query| compile_read(access, query, binding::state::Parameters::Simple);
    let plan = if let Some(query) = query {
        bind(query)?
    } else {
        // A cached fast path has no outer ParsedStatement to locate errors
        // when a schema change invalidates the point plan.
        let parsed = parse(point.sql(), settings)?;
        let Statement::Select { query, explain: None } =
            parsed.classify().map_err(|err| parsed.locate(err))?
        else {
            return Err(sql_error::unsupported());
        };
        bind(query).map_err(|err| parsed.locate(err))?
    };
    Ok(ReadExecution::Ordinary(plan, Vec::new()))
}
