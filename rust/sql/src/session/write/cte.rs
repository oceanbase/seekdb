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

mod traversal;

use super::{Access, AfterQueue, ExecContext, ScalarValue, Session, Writer};
use binding::state::Parameters;
use crate::rows::{CommonRows, DeferredChecks};
use crate::session::{QueryRows, compile_read, functions};
use crate::{QuerySource, WriteSource};
use sql_error::{Diagnostic, SqlState};
use std::num::NonZeroUsize;

impl<'a> From<WriteSource<'a>> for QuerySource<'a> {
    fn from(write: WriteSource<'a>) -> Self {
        Self { node: write.node, source: write.source, settings: write.settings }
    }
}

use crate::session::explain::{self, mutation::Modification, Plan};
use parser::query::PgExplainOptions;

pub(in crate::session) struct Writes<'a, 'w> {
    pub writer: &'a mut Writer<'w>,
    pub after: &'a mut AfterQueue,
}

pub(in crate::session) fn observed_write(
    access: &Access<'_>, mut query: QuerySource<'_>, types: Parameters<'_>, options: PgExplainOptions,
    run: Option<&mut explain::Analysis<'_>>, writes: Option<&mut Writes<'_, '_>>,
) -> error::Result<(Plan, QueryRows)> {
    // Serialization belongs to the final receiver.
    query.settings.explain_write = Some(PgExplainOptions {
        verbose: options.verbose,
        memory: options.memory,
        analyze: run.is_some(),
        ..Default::default()
    });
    let write = WriteSource { node: query.node, source: query.source, settings: query.settings };
    let (action, rows) = if let Some(run) = run {
        let writes = writes.ok_or_else(sql_error::unsupported)?;
        let writer = &mut writes.writer.nested();
        let planning = explain::Summary::start_planning(&run.summary);
        let mut plan = run.session.bind_mutation(access, writer, write, types, &[])?;
        let parameters = crate::relation_names::bind(access, types, run.values)?;
        explain::Summary::planned(&mut run.summary, planning);
        let start = explain::BufferReads::snapshot();
        let (result, action) = run.session.run_action(access, writer, run.control, run.pending, writes.after,
            write, &mut plan, &parameters, &[], Default::default(), run.summary.as_mut())?;
        run.reads += start.elapsed();
        if result.settings.is_some() {
            return Err(sql_error::unsupported());
        }
        (action, result.returned.unwrap_or_default())
    } else {
        let plan = super::WritePlan::compile(access, write, types)?;
        let action = Modification::direct(access, &plan, options, &[])?;
        (action, (plan.columns().to_vec(), Vec::new()))
    };
    Ok((Plan::modification(action), rows))
}

impl Session {
    pub(in crate::session) fn analyze_query(
        &self, access: &Access<'_>, writer: &mut Writer<'_>, control: ExecContext<'_>,
        pending: &mut DeferredChecks, mut query: QuerySource<'_>,
        params: (Parameters<'_>, &[ScalarValue]), output: explain::PlanOutput,
        expected: &[catalog::RelationVersion],
    ) -> error::Result<QueryRows> {
        let options = output.options;
        if query.node.requires_cte_materialization() && super::commands::has_commands(query) {
            query.settings.explain_write = Some(options);
            let mut after = AfterQueue::default();
            let (super::commands::Output::Read(_), Some(mut group)) = self.command_group(
                access, writer, control, pending, &mut after, query, params, expected, None,
            )? else {
                return Err(sql_error::invalid_row());
            };
            let execution = explain::Summary::start(&group.summary);
            after.finish(access, writer, pending)?;
            explain::Summary::executed(&mut group.summary, execution);
            return group
                .plan
                .rows(access, output, group.reads, group.summary.as_ref());
        }
        if query.node.requires_cte_materialization() {
            super::commands::check_streamed(access, writer, query, expected)?;
        }
        let mut run = explain::Analysis::new(self, control, pending, params.1, output);
        let mut after = (query.node.requires_cte_materialization()
            && query
                .node
                .materialized_with_clause()
                .definitions()
                .any(|d| d.query.as_query().is_none()))
        .then(AfterQueue::default);
        let writes = after.as_mut().map(|after| Writes { writer, after });
        let plan = explain::read(access, query, params.0, &[], options, Some(&mut run), writes)?;
        if let Some(after) = after {
            let execution = explain::Summary::start(&run.summary);
            after.finish(access, writer, run.pending)?;
            explain::Summary::executed(&mut run.summary, execution);
        }
        run.output(access, plan)
    }


    /// Classify only after resolving functions. A NOT MATERIALIZED request
    /// cannot override a volatile expression or a locking SELECT.
    pub(in crate::session) fn read_cte_policy(
        &self, query: QuerySource<'_>, types: Parameters<'_>,
    ) -> error::Result<Option<parser::Node>> {
        Self::resolve_read_ctes(query, types, || self.read_access())
    }

    pub(in crate::session) fn resolve_read_ctes<'a>(
        query: QuerySource<'_>, types: Parameters<'_>,
        read_access: impl FnOnce() -> error::Result<Access<'a>>,
    ) -> error::Result<Option<parser::Node>> {
        use crate::select::{analyze_select, SelectPurpose};
        let clause = query.node.with_clause();
        let mut defs = clause.definitions();
        let Some(def) = defs.next() else {
            let Some(lifted) = query.node.lift_shared_definitions() else { return Ok(None) };
            // Lifting a WITH definition into a command would eagerly execute
            // a materialized input whose only consumers are dead sublinks.
            let access = read_access()?;
            if let Ok(mut analyzed) = analyze_select(access.resolver()?, b"", query,
                SelectPurpose::Execute(types), || Ok(&access))
            {
                if optimizer::prune_scalar_outputs(&mut analyzed.query, &mut Vec::new()).is_some() {
                    return Ok(None);
                }
            }
            return Ok(Some(lifted));
        };
        if clause.is_recursive() || defs.next().is_some() || def.materialized
            || query.node.as_query().is_none() || def.query.as_query().is_none()
            || !def.inline_requested && query.node.requires_cte_materialization()
        { return Ok(None); }
        let access = read_access()?;
        let part = QuerySource { node: def.query, ..query };
        let Ok(analyzed) = analyze_select(access.resolver()?, b"", part, SelectPurpose::Execute(types), || Ok(&access))
            else { return Ok(None) };
        if analyzed.can_inline_cte() {
            Ok(query.node.inline_shared_definition())
        } else {
            Ok(query.node.materialize_definition())
        }
    }

    pub(in crate::session) fn execute_writable_query(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        query: QuerySource<'_>,
        params: (Parameters<'_>, &[ScalarValue]),
        expected: &[catalog::RelationVersion],
        mut attempt: Option<&mut crate::plan_cache::CommonAttempt<'_>>,
    ) -> error::Result<QueryRows> {
        let mut after = AfterQueue::default();
        if super::commands::has_commands(query) {
            let (result, _) = self.command_group(access, writer, control, pending, &mut after, query, params, expected, None)?;
            let super::commands::Output::Read(rows) = result else { return Err(sql_error::invalid_row()) };
            after.finish(access, writer, pending)?;
            return Ok(rows);
        }
        super::commands::check_streamed(access, writer, query, expected)?;
        let common = self.execute_definitions(access, writer, control, pending, &mut after, query, params, attempt.as_deref_mut())?;
        let body = query.node.without_with_clause();
        let result = self.collect_part(&access.with_common(&common), control, pending,
            QuerySource { node: &body, ..query }, params, attempt.filter(|a| !a.recursive))?;
        after.finish(access, writer, pending)?;
        Ok(result)
    }

    /// Run data-modifying definitions once, even when nobody consumes their
    /// output. Siblings communicate through RETURNING, never a fresh snapshot.
    pub(super) fn execute_definitions(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        after: &mut AfterQueue,
        query: QuerySource<'_>,
        params: (Parameters<'_>, &[ScalarValue]),
        mut attempt: Option<&mut crate::plan_cache::CommonAttempt<'_>>,
    ) -> error::Result<Vec<CommonRows>> {
        let mut visit = |scope: &Access<'_>, part: QuerySource<'_>, owner: Definition<'_>| {
            if part.node.as_query().is_some() {
                let step = attempt.as_deref_mut().filter(|a| a.recursive && owner.depth == 0 && matches!(owner.part, Part::Iteration));
                return self.collect_part(scope, control, pending, part, params, step);
            }
            let write = WriteSource {
                node: part.node,
                source: part.source,
                settings: part.settings,
            };
            let result =
                self.execute_mutation(scope, &mut writer.nested(), control, pending, after, write, params, &[], None)?;
            if result.settings.is_some() {
                return Err(sql_error::unsupported());
            }
            Ok(result.returned.unwrap_or_default())
        };
        walk_observed(access, query, params.0, control, &query.node.required_ctes(), &mut visit)
    }

    pub(in crate::session) fn describe_writable_query(
        &self,
        query: QuerySource<'_>,
        hints: Parameters<'_>,
        count: usize,
        targets: &mut Vec<catalog::RelationVersion>,
        records: &mut crate::session::record::RecordCasts,
    ) -> error::Result<(Vec<Option<sql_types::SqlType>>, Vec<crate::SelectColumn>)> {
        let mut types = vec![None; count];
        let (columns, _) = walk_query(&self.read_access()?, query, hints, |scope, part| {
            let (inputs, output) = if part.node.as_query().is_some() {
                let plan = compile_read(scope, part, hints)?;
                records.include(scope.resolver()?, &plan, true)?;
                (plan.parameter_types(count), plan.columns().to_vec())
            } else if let Some(node) = part.node.merge_read() {
                let plan = compile_read(scope, QuerySource { node, ..part }, hints)?;
                (plan.parameter_types(count), Vec::new())
            } else {
                let write = WriteSource {
                    node: part.node,
                    source: part.source,
                    settings: part.settings,
                };
                let plan = super::WritePlan::compile(scope, write, hints)?;
                targets.push(plan.target_version());
                (plan.parameter_types(count), plan.columns().to_vec())
            };
            for (i, (slot, input)) in types.iter_mut().zip(inputs).enumerate() {
                if let Some(input) = input {
                    if slot.as_ref().is_some_and(|old| old != &input) {
                        return Err(Diagnostic::error(
                            SqlState::AMBIGUOUS_PARAMETER,
                            format!("inconsistent types deduced for parameter ${}", i + 1),
                        )
                        .into());
                    }
                    *slot = Some(input);
                }
            }
            Ok((output, Vec::new()))
        })?;
        Ok((types, columns))
    }

    pub(in crate::session) fn function_definitions(
        &self, access: &Access<'_>, query: QuerySource<'_>, types: Parameters<'_>,
        execution: Option<(&[ScalarValue], ExecContext<'_>)>,
    ) -> error::Result<Vec<CommonRows>> {
        let control = execution.map(|(_, control)| control).unwrap_or_default();
        walk_definitions(access, query, types, control, &query.node.required_ctes(), |scope, part| {
            if part.node.as_query().is_none() { return Err(sql_error::unsupported()); }
            if let Some((values, control)) = execution {
                self.collect_common_rows(scope, control, &mut DeferredChecks::default(), part, (types, values))
            } else {
                Ok((compile_read(scope, part, types)?.columns().to_vec(), Vec::new()))
            }
        })
    }

    fn collect_part(
        &self, access: &Access<'_>, control: ExecContext<'_>, pending: &mut DeferredChecks,
        part: QuerySource<'_>, params: (Parameters<'_>, &[ScalarValue]),
        attempt: Option<&mut crate::plan_cache::CommonAttempt<'_>>,
    ) -> error::Result<QueryRows> {
        if let Some(attempt) = attempt {
            if let Some(plan) = attempt.plan(access, part)? {
                self.check_worker_read(access, &plan)?;
                return self.collect_plan(access, control, pending, &plan, params.1);
            }
        }
        self.collect_common_rows(access, control, pending, part, params)
    }

    fn collect_common_rows(
        &self,
        access: &Access<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        query: QuerySource<'_>,
        (types, parameters): (Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<QueryRows> {
        let plan = compile_read(access, query, types)?;
        self.check_worker_read(access, &plan)?;
        self.collect_plan(access, control, pending, &plan, parameters)
    }

    pub(super) fn collect_plan(
        &self, access: &Access<'_>, control: ExecContext<'_>, pending: &mut DeferredChecks,
        plan: &crate::session::ReadPlan, parameters: &[ScalarValue],
    ) -> error::Result<QueryRows> {
        let checks = Default::default();
        let functions = functions::Calls::new(self, access).with_checks(&checks);
        let mut rows = Vec::new();
        let mut retained = 0;
        functions.evaluate(|eval| {
            plan.execute(parameters, access, control, eval, |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::new(64).unwrap())? {
                    control.account_rows(&mut retained, &batch)?;
                    rows.extend(batch);
                }
                Ok(())
            })
        })?;
        pending.append(checks.into_inner());
        Ok((plan.columns().to_vec(), rows))
    }
}

// Describe walks the same namespaces with empty rows. It must never run a
// modifying definition just to obtain the next definition's column types.
fn walk_query(
    access: &Access<'_>,
    query: QuerySource<'_>,
    types: Parameters<'_>,
    mut visit: impl FnMut(&Access<'_>, QuerySource<'_>) -> error::Result<QueryRows>,
) -> error::Result<QueryRows> {
    let common = walk_definitions(access, query, types, ExecContext::default(), &[], &mut visit)?;
    let body = query.node.without_with_clause();
    visit(&access.with_common(&common), QuerySource { node: &body, ..query })
}

// Local names shadow outer names. Cloning the descriptors shares each
// row set through Arc, so a step sees one snapshot of the working table.
fn visible<'a>(scope: &Access<'a>, local: &'a [CommonRows]) -> std::borrow::Cow<'a, [CommonRows]> {
    if scope.common.is_empty() {
        std::borrow::Cow::Borrowed(local)
    } else {
        std::borrow::Cow::Owned(local.iter().chain(scope.common).cloned().collect())
    }
}

#[derive(Clone, Copy)]
pub(in crate::session) struct Definition<'a> {
    pub name: &'a [u8],
    pub depth: usize,
    pub part: Part,
}

#[derive(Clone, Copy)]
pub(in crate::session) enum Part {
    Read,
    Seed,
    CycleValues,
    Iteration,
}

/// Report the same inputs consumed by the materializer. Ordinary callers
/// only supply a read callback and retain no history of the iterations.
pub(in crate::session) trait Visitor {
    fn read(&mut self, access: &Access<'_>, query: QuerySource<'_>, owner: Definition<'_>)
        -> error::Result<QueryRows>;

    fn skipped(&mut self, _access: &Access<'_>, _query: QuerySource<'_>, _owner: Definition<'_>)
        -> error::Result<()> { Ok(()) }

    fn complete(&mut self, _owner: Definition<'_>, _distinct: bool,
        _traversal: &physical_expr::traversal::Traversal, _result: &CommonRows)
        -> error::Result<()> { Ok(()) }
}

impl<F> Visitor for F
where F: FnMut(&Access<'_>, QuerySource<'_>, Definition<'_>) -> error::Result<QueryRows> {
    fn read(&mut self, access: &Access<'_>, query: QuerySource<'_>, owner: Definition<'_>)
        -> error::Result<QueryRows> {
        self(access, query, owner)
    }
}

fn read_part(
    scope: &Access<'_>, part: QuerySource<'_>, types: Parameters<'_>, control: ExecContext<'_>,
    visit: &mut dyn Visitor, demand: Option<usize>, owner: Definition<'_>,
) -> error::Result<QueryRows> {
    if part.node.as_query().is_none() || !part.node.requires_cte_materialization() {
        return visit.read(scope, part, owner);
    }
    let common = walk_bounded(scope, part, types, control, &part.node.required_ctes(), demand, visit, owner.depth + 1)?;
    let inputs = visible(scope, &common);
    let body = part.node.without_with_clause();
    visit.read(&scope.with_common(&inputs), QuerySource { node: &body, ..part }, owner)
}

// A LIMIT can stop recursion only for a one-to-one consumer. Sorting,
// filtering, grouping, additional readers or ties can require later rows.
fn recursive_demand(access: &Access<'_>, query: QuerySource<'_>, types: Parameters<'_>,
    inherited: Option<usize>) -> Option<usize> {
    use crate::select::{analyze_select, SelectPurpose};
    let syntax = query.node.as_query()?;
    if inherited.is_none() { syntax.limit()?; }
    if syntax.with_clause().definitions().len() != 1 { return None; }
    let [source] = syntax.sources() else { return None };
    let table = source.table_relation()?;
    if table.schema.is_some() || table.name.as_text() != syntax.with_clause().definitions().next()?.name.as_text() {
        return None;
    }
    let body = query.node.without_with_clause();
    let part = QuerySource { node: &body, ..query };
    let plan = analyze_select(access.resolver().ok()?, b"", part, SelectPurpose::Execute(types), || Ok(access)).ok()?.query;
    if plan.relations.len() != 1 || !plan.filter.is_empty() || !plan.order.is_empty()
        || plan.options.distinct || plan.grouping.is_some() || !plan.having.is_empty()
        || plan.set.is_some() || !plan.subqueries.is_empty() || plan.lock.is_some()
        || plan.projection.iter().any(|t| t.expression.contains_aggregate()
            || t.expression.contains_window() || t.expression.contains_set_returning_call())
    { return None; }
    let Some(limit) = plan.limit else { return inherited };
    if limit.with_ties { return None; }
    let number = |n: &query::LimitValue| {
        let n = crate::select::constant_value(&n.expression)?.as_i64().ok()??;
        usize::try_from(n).ok()
    };
    let count = match limit.count.as_ref() {
        Some(n) => { let own = number(n)?; inherited.map_or(own, |n| n.min(own)) }
        None => inherited?,
    };
    let offset = limit.offset.as_ref().map_or(Some(0), number)?;
    offset.checked_add(count)
}

pub(in crate::session) fn walk_definitions(
    access: &Access<'_>,
    query: QuerySource<'_>,
    types: Parameters<'_>,
    control: ExecContext<'_>,
    required: &[bool],
    mut visit: impl FnMut(&Access<'_>, QuerySource<'_>) -> error::Result<QueryRows>,
) -> error::Result<Vec<CommonRows>> {
    let mut read = |scope: &Access<'_>, part: QuerySource<'_>, _: Definition<'_>| visit(scope, part);
    walk_observed(access, query, types, control, required, &mut read)
}

pub(in crate::session) fn walk_observed(
    access: &Access<'_>, query: QuerySource<'_>, types: Parameters<'_>, control: ExecContext<'_>,
    required: &[bool],
    visit: &mut dyn Visitor,
) -> error::Result<Vec<CommonRows>> {
    walk_bounded(access, query, types, control, required, None, visit, 0)
}

// Forward references make declaration order unsuitable for propagating
// demand. Walk the dependency order backwards, starting with the main
// statement and every write (including writes without RETURNING).
fn recursive_inputs(node: &parser::Node, ordered: &[parser::query::CommonTable<'_>]) -> Vec<bool> {
    let body = node.without_with_clause();
    let mut inputs: std::collections::HashSet<_> =
        body.free_relations().into_iter().map(|n| n.as_text()).collect();
    let mut required = vec![false; ordered.len()];
    for (i, table) in ordered.iter().enumerate().rev() {
        if table.query.as_query().is_none() || inputs.contains(table.name.as_text()) {
            required[i] = true;
            inputs.extend(table.query.free_relations().into_iter().map(|n| n.as_text()));
        }
    }
    required
}

fn walk_bounded(
    access: &Access<'_>, query: QuerySource<'_>, types: Parameters<'_>,
    control: ExecContext<'_>, required: &[bool], inherited: Option<usize>, visit: &mut dyn Visitor, depth: usize,
) -> error::Result<Vec<CommonRows>> {
    let mut retained = 0;
    let mut common: Vec<CommonRows> = Vec::new();
    let definitions = binding::ordered_ctes(query.node.materialized_with_clause())?;
    // An empty mask means the caller needs to visit all definitions to
    // describe the query or build a command dependency graph.
    let recursive;
    let required = if !required.is_empty() && query.node.materialized_with_clause().is_recursive() {
        recursive = recursive_inputs(query.node, &definitions);
        &recursive[..]
    } else {
        required
    };
    for definition in definitions {
        // Bind unused reads for names, types and privileges. The same
        // bind-only visitor must cover nested WITH, seed, step and CYCLE.
        let mut bind_only = |scope: &Access<'_>, part: QuerySource<'_>, _: Definition<'_>| {
            Ok((compile_read(scope, part, types)?.columns().to_vec(), Vec::new()))
        };
        let visit: &mut dyn Visitor = if required.get(common.len()) == Some(&false) {
            &mut bind_only
        } else {
            &mut *visit
        };
        let name = definition.name.as_text();
        let owner = Definition { name, depth, part: Part::Read };
        if common.iter().any(|entry| entry.name == name) {
            return Err(Diagnostic::error(
                SqlState::DUPLICATE_ALIAS,
                format!(
                    "WITH query name \"{}\" specified more than once",
                    String::from_utf8_lossy(name)
                ),
            )
            .into());
        }
        let terms = if query.node.materialized_with_clause().is_recursive() {
            binding::recursive_terms(&definition, query.settings.binding(b"", false))?
        } else { None };
        if terms.is_none() && (definition.search.is_some() || definition.cycle.is_some()) {
            return Err(Diagnostic::error(SqlState::SYNTAX_ERROR, "WITH query is not recursive")
                .at_offset(definition.name.span().start).into());
        }
        // Definitions attached to the UNION itself are shared by its
        // anchor and step. Initialize them once, before opening the seed.
        let inner;
        let scoped;
        let access = if terms.is_some() && definition.query.with_clause().definitions().len() != 0 {
            let prior = visible(access, &common);
            let local = access.with_common(&prior);
            let source = QuerySource { node: definition.query, ..query };
            inner = walk_bounded(&local, source, types, control, &definition.query.required_ctes(), None, visit, depth + 1)?
                .into_iter().chain(access.common.iter().cloned()).collect::<Vec<_>>();
            scoped = access.with_common(&inner);
            &scoped
        } else { access };
        let node = terms.map_or(definition.query, |(seed, _)| seed);
        let distinct = terms.is_some() && definition.query.as_query().and_then(|q| q.set_query())
            .is_some_and(|set| set.operator == parser::SetOperator::Union);
        let mut seen = distinct.then(std::collections::HashSet::new);
        let (mut columns, mut rows) = {
            let inputs = visible(access, &common);
            let scope = access.with_common(&inputs);
            let part = QuerySource { node, ..query };
            let stage = if terms.is_some() { Part::Seed } else { Part::Read };
            read_part(&scope, part, types, control, visit, None, Definition { part: stage, ..owner })?
        };
        binding::check_alias_count(&definition, columns.len())?;
        if distinct && columns.iter().any(|c| matches!(c.descriptor.sql_type.base_type().oid(),
            sql_types::Oid::VARBIT | sql_types::Oid::BIT)) {
            let mut error = Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                "could not implement recursive UNION");
            error.detail = Some("All column datatypes must be hashable.".into());
            return Err(error.into());
        }
        for (column, alias) in columns.iter_mut().zip(definition.columns) {
            column.name = alias.as_text().to_vec();
        }
        let traversal = traversal::prepare(&definition, &mut columns, |values| {
            let part = QuerySource { node: values, ..query };
            visit.read(access, part, Definition { part: Part::CycleValues, ..owner })
        })?;
        if traversal.width() > 0 {
            for row in &mut rows { traversal.extend(row, &[], 0)?; }
        }
        retain_iteration(control, &mut retained, &mut seen, &mut rows)?;
        common.push(CommonRows {
            implicit_suffix: None,
            name: name.to_vec(),
            columns,
            rows: rows.into(),
        });
        if let Some((_, step)) = terms {
            // The recursive term reads only the previous iteration. Keep
            // the complete result separate until the working table is empty.
            // Describe and empty seeds still bind the recursive term once.
            let expanded;
            let step = if traversal.width() > 0 {
                expanded = definition.traversal_step(step).ok_or_else(sql_error::unsupported)?;
                &expanded
            } else { step };
            let part = QuerySource { node: step, ..query };
            let demand = {
                let inputs = visible(access, &common);
                let scope = access.with_common(&inputs);
                recursive_demand(&scope, query, types, inherited)
            };
            common.last_mut().ok_or_else(sql_error::invalid_row)?.implicit_suffix = Some(traversal.width());
            {
                let inputs = visible(access, &common);
                let scope = access.with_common(&inputs);
                let work = common.last().ok_or_else(sql_error::invalid_row)?;
                validate_step(&scope, part, types, work, node)?;
            }
            let iteration = Definition { part: Part::Iteration, ..owner };
            let mut started = false;
            let mut depth = 0i64;
            let mut result = Vec::new();
            loop {
                control.check()?;
                let work = common.last_mut().ok_or_else(sql_error::invalid_row)?;
                if demand.is_some_and(|n| result.len().saturating_add(work.rows.len()) >= n) {
                    result.append(std::sync::Arc::make_mut(&mut work.rows));
                    work.rows = result.into();
                    break;
                }
                let pending = demand.map(|n| n.saturating_sub(result.len()).saturating_sub(work.rows.len()));
                // Keep cycle-closing rows in the output, but exclude them
                // from the next scan of this level's working table.
                if traversal.cycle.is_some() {
                    let current = std::mem::take(&mut work.rows);
                    work.rows = current.iter().filter(|row| traversal.expandable(row))
                        .cloned().collect::<Vec<_>>().into();
                    result.append(&mut std::sync::Arc::unwrap_or_clone(current));
                    if work.rows.is_empty() && !result.is_empty() {
                        work.rows = result.into();
                        break;
                    }
                }
                let (columns, mut next) = {
                    let inputs = visible(access, &common);
                    // Only a one-to-one inner consumer may inherit the
                    // outstanding row demand from the parent work table.
                    started = true;
                    read_part(&access.with_common(&inputs), part, types, control, visit, pending, iteration)?
                };
                let work = common.last_mut().ok_or_else(sql_error::invalid_row)?;
                if work.columns.len() != columns.len() || work.columns.iter().zip(&columns)
                    .any(|(a, b)| !recursive_type_matches(a.descriptor.sql_type.oid(), b.descriptor.sql_type.oid())) {
                    return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                        "recursive query column types do not match the non-recursive term").into());
                }
                if traversal.width() > 0 {
                    depth = depth.checked_add(1).ok_or_else(sql_error::unsupported)?;
                    for row in &mut next {
                        control.check()?;
                        let width = row.len().checked_sub(traversal.width()).ok_or_else(sql_error::invalid_row)?;
                        let parent = row.split_off(width);
                        traversal.extend(row, &parent, depth)?;
                    }
                }
                retain_iteration(control, &mut retained, &mut seen, &mut next)?;
                if traversal.cycle.is_none() {
                    result.append(std::sync::Arc::make_mut(&mut work.rows));
                }
                if next.is_empty() {
                    work.rows = result.into();
                    break;
                }
                work.rows = next.into();
            }
            if !started {
                let inputs = visible(access, &common);
                visit.skipped(&access.with_common(&inputs), part, iteration)?;
            }
            let work = common.last_mut().ok_or_else(sql_error::invalid_row)?;
            work.implicit_suffix = None;
            visit.complete(owner, distinct, &traversal, work)?;
        }
    }
    Ok(common)
}

// UNION filters duplicates against all previous iterations, including the
// seed and other rows in the same batch. NULLs compare equal for this purpose.
fn retain_iteration(
    control: ExecContext<'_>,
    used: &mut usize,
    seen: &mut Option<std::collections::HashSet<Vec<u8>>>,
    rows: &mut Vec<Vec<ScalarValue>>,
) -> error::Result<()> {
    if let Some(seen) = seen {
        let mut keep = 0;
        for i in 0..rows.len() {
            control.check()?;
            let key = row_store::not_distinct_key(&rows[i])?;
            let bytes = size_of::<Vec<u8>>().saturating_add(key.capacity());
            if seen.insert(key) {
                control.account_bytes(used, bytes)?;
                rows.swap(keep, i);
                keep += 1;
            }
        }
        rows.truncate(keep);
    }
    control.account_rows(used, rows)?;
    Ok(())
}

// A global aggregate can produce a row even for an empty working table.
// Check the bound expressions once, before any recursive iteration runs.
fn validate_step(
    access: &Access<'_>, part: QuerySource<'_>, types: Parameters<'_>,
    work: &CommonRows, anchor: &parser::Node,
) -> error::Result<()> {
    use crate::select::{SelectPurpose, analyze_select};
    if part.node.with_clause().is_recursive() {
        let common = walk_definitions(access, part, types, ExecContext::default(), &[], |scope, source| {
            Ok((compile_read(scope, source, types)?.columns().to_vec(), Vec::new()))
        })?;
        let inputs = visible(access, &common);
        let body = part.node.without_with_clause();
        return validate_step(&access.with_common(&inputs), QuerySource { node: &body, ..part }, types, work, anchor);
    }
    let term = analyze_select(access.resolver()?, b"", part, SelectPurpose::Execute(types), || Ok(access))?.query;
    if let Some(i) = term.projection.iter().position(|column| column.expression.contains_aggregate()) {
        let error = Diagnostic::error(SqlState::INVALID_RECURSION,
            "aggregate functions are not allowed in a recursive query's recursive term");
        if let Some(target) = part.node.as_query().and_then(|q| q.projections().nth(i)) {
            return Err(error.at_offset(target.node().span().start).into());
        }
        return Err(error.into());
    }
    if (term.grouping.is_some() && work.implicit_suffix == Some(0)) || !term.having.is_empty() || !term.order.is_empty() || term.limit.is_some() {
        return Err(sql_error::unsupported());
    }
    if term.projection.len() != work.columns.len() {
        return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
            "each UNION query must have the same number of columns").into());
    }
    // A parent LIMIT can consume just the seed. Check the recursive
    // declaration even when its first row will never be requested.
    for (i, (column, target)) in work.columns.iter().zip(&term.projection).enumerate() {
        let seed = &column.descriptor.sql_type;
        let Some(step) = target.sql_type.as_ref().or_else(|| target.expression.try_return_type()) else { continue };
        if step.is_null() || (recursive_type_matches(seed.oid(), step.oid())
            && (seed.typmod() < 0 || seed.typmod() == step.typmod())) { continue; }
        let resolver = access.resolver()?;
        let mut error = Diagnostic::error(SqlState::DATATYPE_MISMATCH, format!(
            r#"recursive query "{}" column {} has type {} in non-recursive term but type {} overall"#,
            std::str::from_utf8(&work.name)?, i + 1,
            resolver.format_type(seed.oid(), Some(seed.typmod()))?,
            resolver.format_type(step.oid(), Some(-1))?,
        ));
        error.hint = Some("Cast the output of the non-recursive term to the correct type.".into());
        if let Some(projection) = anchor.as_query().filter(|q| !q.values_list()).and_then(|q| q.projections().nth(i)) {
            let span = projection.node().span();
            if span.end > span.start { return Err(error.at_offset(span.start).into()); }
        }
        return Err(error.into());
    }
    Ok(())
}

// These aliases have mutually implicit binary casts and use the same
// work-table representation. Preserve the anchor's declared type.
fn recursive_type_matches(seed: sql_types::Oid, step: sql_types::Oid) -> bool {
    use sql_types::Oid;
    seed == step || matches!((seed, step), (Oid::REGCLASS, Oid::OID) | (Oid::OID, Oid::REGCLASS))
}
