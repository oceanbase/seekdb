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

//! Prepare the description before execution, then attach the observations from that run.
use super::*;
use crate::select;
use crate::rows::DeferredChecks;
use crate::session::{functions, parallel::Mode, ReadPlan, Session};
use executor::{ExecContext, PlanMetrics};
use parser::query::PgExplainOptions;
use std::time::{Duration, Instant};
use values::ScalarValue;

pub(in crate::session) struct Analysis<'a> {
    pub session: &'a Session,
    pub control: ExecContext<'a>,
    pub pending: &'a mut DeferredChecks,
    pub values: &'a [ScalarValue],
    options: PgExplainOptions,
    pub summary: Option<Summary>,
    pub reads: u64,
}

#[derive(Default)]
pub(in crate::session) struct Summary {
    pub(super) planning: Duration,
    pub(super) execution: Option<Duration>,
}

impl Summary {
    pub(super) fn times(&self) -> (f64, Option<f64>) {
        let millis = |d: Duration| d.as_nanos() as f64 / 1_000_000.0;
        (millis(self.planning), self.execution.map(millis))
    }

    pub(in crate::session) fn planning<T>(
        enabled: bool,
        prepare: impl FnOnce() -> error::Result<T>,
    ) -> error::Result<(T, Option<Self>)> {
        let mut summary = enabled.then(Self::default);
        let start = Self::start(&summary);
        let plan = prepare()?;
        Self::planned(&mut summary, start);
        Ok((plan, summary))
    }

    pub(in crate::session) fn action(
        summary: Option<&mut Self>,
        start: Option<Instant>,
        timing: bool,
    ) -> Option<[Duration; 2]> {
        let elapsed = start?.elapsed();
        if let Some(summary) = summary {
            *summary.execution.get_or_insert_default() += elapsed;
        }
        timing.then_some([elapsed; 2])
    }

    pub(in crate::session) fn start(summary: &Option<Self>) -> Option<Instant> {
        summary.as_ref().map(|_| Instant::now())
    }

    pub(in crate::session) fn planned(summary: &mut Option<Self>, start: Option<Instant>) {
        if let (Some(summary), Some(start)) = (summary, start) {
            summary.planning += start.elapsed();
        }
    }

    pub(in crate::session) fn executed(summary: &mut Option<Self>, start: Option<Instant>) {
        if let (Some(summary), Some(start)) = (summary, start) {
            *summary.execution.get_or_insert_default() += start.elapsed();
        }
    }
}

impl Plan {
    pub(in crate::session) fn rows(
        self,
        json: bool,
        reads: Option<u64>,
        summary: Option<&Summary>,
    ) -> error::Result<QueryRows> {
        let times = summary.map(Summary::times);
        if json {
            json_plan::output(self.json(), reads, times, self.has_table_function())
        } else {
            let (columns, mut lines) = text(self);
            if let Some((planning, execution)) = times {
                lines.push(vec![system_view::text(format!("Planning Time: {planning:.3} ms"))]);
                if let Some(execution) = execution {
                    lines.push(vec![system_view::text(format!("Execution Time: {execution:.3} ms"))]);
                }
            }
            Ok((columns, lines))
        }
    }
}

impl<'a> Analysis<'a> {
    pub(in crate::session) fn new(
        session: &'a Session,
        control: ExecContext<'a>,
        pending: &'a mut DeferredChecks,
        values: &'a [ScalarValue],
        options: PgExplainOptions,
    ) -> Self {
        Self {
            session, control, pending, values, options,
            summary: options.summary.then(Summary::default),
            reads: 0,
        }
    }

    pub(in crate::session) fn output(&self, plan: Plan) -> error::Result<QueryRows> {
        plan.rows(self.options.json, self.options.buffers.then_some(self.reads), self.summary.as_ref())
    }

    fn run(
        &mut self,
        access: &Access<'_>,
        plan: &ReadPlan,
        metrics: &PlanMetrics,
        materialize: bool,
        mode: Mode,
    ) -> error::Result<(Vec<Vec<ScalarValue>>, Option<(usize, u64)>)> {
        let checks = Default::default();
        let functions = functions::Calls::new(self.session, access).with_checks(&checks);
        let mut rows = Vec::new();
        let mut retained = 0;
        let control = self.control.with_metrics(metrics);
        let mut delivered = 0;
        let execution = Summary::start(&self.summary);
        let start = engine::thread_block_reads();
        let worker_reads = functions.run_read(plan, self.values, control, mode, |batch| {
            delivered += batch.len() as u64;
            if materialize {
                control.account_rows(&mut retained, &batch)?;
                rows.extend(batch);
            }
            Ok(())
        })?;
        Summary::executed(&mut self.summary, execution);
        self.reads += engine::thread_block_reads().wrapping_sub(start) + worker_reads.unwrap_or(0);
        self.pending.append(checks.into_inner());
        Ok((
            rows,
            matches!(mode, Mode::SingleCopy { .. }).then_some((usize::from(worker_reads.is_some()), delivered)),
        ))
    }
}

// A utility statement may also consume a SELECT. Bind labels as it
// plans, then keep that exact plan alive through the caller's execution.
pub(in crate::session) fn plan_input(
    access: &Access<'_>,
    source: crate::QuerySource<'_>,
    types: Parameters<'_>,
    values: &[values::ScalarValue],
) -> error::Result<(crate::session::ReadPlan, physical::Origins)> {
    let resolver = access.resolver()?;
    let analyzed = select::analyze_select(
        resolver,
        b"",
        source,
        select::SelectPurpose::Explain(types),
        || Ok(access),
    )?;
    let mut origins = super::physical::Origins::new(&analyzed.query);
    let plan = select::plan_with_origins(
        resolver,
        analyzed,
        select::ScanParameters::Execute(values),
        Some(&mut origins),
        |_| Ok(()),
    )?;
    Ok((plan, origins))
}

// A trigger view without a joined write source reads its stored definition
// with the view owner's permissions. Keep that bound input through execution.
pub(crate) struct ViewInput {
    pub(in crate::session) plan: std::rc::Rc<crate::session::ReadPlan>,
    pub(in crate::session) origins: std::rc::Rc<Origins>,
    pub(in crate::session) metrics: Option<PlanMetrics>,
}

impl ViewInput {
    pub(in crate::session) fn for_product(&self) -> Self {
        Self {
            plan: self.plan.clone(),
            origins: self.origins.clone(),
            metrics: self.metrics.as_ref().map(|_| Default::default()),
        }
    }

    pub(in crate::session) fn bind(
        access: &Access<'_>,
        oid: catalog::Oid,
        analyze: bool,
    ) -> error::Result<Self> {
        let resolver = access.resolver()?;
        let query = resolver.view_source(oid)?;
        let bound = select::stored_definition(resolver, access, oid, query)?;
        let (plan, origins) = Origins::nested(resolver, bound, true)?;
        Ok(Self {
            plan: plan.into(),
            origins: origins.ok_or_else(sql_error::invalid_row)?.into(),
            metrics: analyze.then(Default::default),
        })
    }
}

// The input of a modification runs before duplicate targets are removed.
// Keep the independent input and startup measurements with the
// EXPLAIN-only terms, outside the ordinary write plan.
pub(crate) struct WriteSourcePlan {
    origins: std::rc::Rc<Origins>,
    options: parser::query::PgExplainOptions,
    measured: std::cell::RefCell<Option<Plan>>,
    custom: std::cell::Cell<bool>,
    gate: Option<String>,
    action_filter: bool,
    filtered: std::cell::Cell<u64>,
    metrics: std::cell::OnceCell<PlanMetrics>,
    admitted: std::cell::Cell<u64>,
}

impl WriteSourcePlan {
    pub(in crate::session) fn new(
        origins: Box<Origins>,
        options: parser::query::PgExplainOptions,
        access: &Access<'_>,
        startup: &[std::sync::Arc<scalar::PhysicalExpr>],
        action_filter: bool,
    ) -> error::Result<Self> {
        let predicates = startup
            .iter()
            .map(|test| physical::assignment(access, test, &[]).ok_or_else(sql_error::unsupported))
            .collect::<error::Result<Vec<_>>>()?;
        let gate = match predicates.as_slice() {
            [] => None,
            [single] => Some(single.clone()),
            _ => Some(format!("({})", predicates.join(" AND "))),
        };
        Ok(Self::input(origins.into(), options, gate, action_filter))
    }

    pub(in crate::session) fn for_product(&self) -> Self {
        Self::input(
            self.origins.clone(),
            self.options,
            self.gate.clone(),
            self.action_filter,
        )
    }

    fn input(
        origins: std::rc::Rc<Origins>,
        options: parser::query::PgExplainOptions,
        gate: Option<String>,
        action_filter: bool,
    ) -> Self {
        Self {
            gate,
            action_filter,
            filtered: Default::default(),
            metrics: Default::default(),
            admitted: Default::default(),
            origins,
            options,
            measured: Default::default(),
            custom: Default::default(),
        }
    }

    pub(in crate::session) fn describe(
        &self,
        access: &Access<'_>,
        source: &crate::session::ReadPlan,
        values: &[values::ScalarValue],
    ) -> error::Result<Option<Plan>> {
        if self.options.analyze {
            self.custom.set(!values.is_empty());
            return Ok(None);
        }
        let description = self
            .origins
            .bound(access, source, self.options.verbose, values)
            .ok_or_else(sql_error::unsupported)?;
        Ok(Some(
            description.finish().with_gate(self.gate.as_deref(), None),
        ))
    }

    pub(in crate::session) fn rule_projection(
        &self,
        access: &Access<'_>,
        table: &catalog::Relation,
        operation: &executor::plan::write::WriteOperation,
        input: &crate::rows::RowInput,
    ) -> error::Result<()> {
        if self.options.verbose {
            if let crate::rows::RowInput::Rule { fields, .. } = input {
                self.measured
                    .borrow_mut()
                    .as_mut()
                    .ok_or_else(sql_error::invalid_row)?
                    .rule_projection(access, table, operation, fields)?;
            }
        }
        Ok(())
    }

    pub(in crate::session) fn write_leaves(&self) -> &[(crate::rows::BindingId, String)] {
        &self.origins.write_leaves
    }

    pub(in crate::session) fn admit(&self, rows: usize) {
        self.admitted.set(self.admitted.get() + rows as u64);
    }

    pub(in crate::session) fn candidates(&self) -> u64 {
        self.admitted.get() + self.filtered.get()
    }

    pub(in crate::session) fn skipped(
        &self,
        access: &Access<'_>,
        source: &crate::session::ReadPlan,
        values: &[values::ScalarValue],
    ) -> error::Result<()> {
        let values = if self.custom.get() { values } else { &[] };
        let mut description = self
            .origins
            .bound(access, source, self.options.verbose, values)
            .ok_or_else(sql_error::unsupported)?;
        description.attach(&PlanMetrics::default());
        *self.measured.borrow_mut() = Some(
            description
                .finish()
                .with_gate(self.gate.as_deref(), Some(0)),
        );
        Ok(())
    }

    pub(in crate::session) fn execute<T>(
        &self,
        access: &Access<'_>,
        source: &crate::session::ReadPlan,
        values: &[values::ScalarValue],
        control: executor::ExecContext<'_>,
        execute: impl FnOnce(executor::ExecContext<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        let values = if self.custom.get() { values } else { &[] };
        let mut description = self
            .origins
            .bound(access, source, self.options.verbose, values)
            .ok_or_else(sql_error::unsupported)?;
        // A command chain may reopen this input once per producer row.
        // The counters belong to the source across all of those openings.
        let metrics = self.metrics.get_or_init(|| PlanMetrics::with_timing(self.options.timing));
        let output = execute(control.with_metrics(metrics))?;
        if self.action_filter {
            // The inlined anti join tests the missing key above the left
            // join. Only that selector rejects MERGE candidates. Filters
            // inside the scans have independent counters.
            use executor::plan::PhysicalNode;
            let mut root = source.root();
            while let PhysicalNode::Projection { input, .. } = root {
                root = input;
            }
            if let PhysicalNode::Filter { .. } = root {
                if let Some(removed) = metrics.get(root).and_then(|stats| stats.rows_removed) {
                    self.filtered.set(removed);
                }
            }
        }
        description.attach(metrics);
        *self.measured.borrow_mut() = Some(
            description
                .finish()
                .with_gate(self.gate.as_deref(), Some(self.admitted.get())),
        );
        Ok(output)
    }

    pub(in crate::session) fn take(&self) -> error::Result<Plan> {
        self.measured.take().ok_or_else(sql_error::invalid_row)
    }
}

impl physical::Origins {
    // Capture range instances before rewriting a nested read. An ordinary
    // mutation keeps only its execution plan.
    pub(in crate::session) fn nested(
        resolver: catalog::Resolver<'_, '_>,
        analyzed: select::AnalyzedSelect<'_, &Access<'_>>,
        explain: bool,
    ) -> error::Result<(crate::session::ReadPlan, Option<Box<Self>>)> {
        let (planned, origins) = Self::optimize_nested(resolver, analyzed, explain)?;
        Ok((planned.generate()?, origins))
    }

    pub(in crate::session) fn optimize_nested<'sql>(
        resolver: catalog::Resolver<'_, '_>,
        analyzed: select::AnalyzedSelect<'sql, &Access<'_>>,
        explain: bool,
    ) -> error::Result<(select::PlannedRead<'sql, crate::rows::BindingId, catalog::Oid>, Option<Box<Self>>)> {
        let mut origins = explain.then(|| Box::new(Self::new(&analyzed.query)));
        if let Some(observer) = &mut origins {
            if matches!(
                &analyzed.write_input,
                Some(crate::write::WriteInput::Key { columns, .. })
                    if columns.len() == 1 && columns[0].id == catalog_types::ROWID_COLUMN
            ) {
                let target = analyzed
                    .query
                    .relations
                    .first()
                    .ok_or_else(sql_error::invalid_row)?;
                observer.heap_input = Some(sql_types::postgres::identifier::quote(
                    std::str::from_utf8(target.visible_name())?.to_owned(),
                ));
            }
        }
        let plan = select::optimize_with_origins(
            resolver,
            analyzed,
            select::ScanParameters::Execute(&[]),
            origins.as_deref_mut().map(|o| o as &mut dyn select::PlanOrigins<_, _>),
            |_| Ok(()),
        )?;
        Ok((plan, origins))
    }

    pub(in crate::session) fn describe<'a>(
        &'a self,
        access: &Access<'_>,
        plan: &'a crate::session::ReadPlan,
        verbose: bool,
    ) -> Option<physical::Description<'a>> {
        self.bound(access, plan, verbose, &[])
    }

    pub(in crate::session) fn bound<'a>(
        &'a self,
        access: &Access<'_>,
        plan: &'a crate::session::ReadPlan,
        verbose: bool,
        values: &[values::ScalarValue],
    ) -> Option<physical::Description<'a>> {
        physical::Description::build(
            access,
            plan,
            self,
            verbose,
            physical::Parameters::Values(values),
        )
    }

    pub(in crate::session) fn prepared(
        &self,
        access: &Access<'_>,
        plan: &crate::session::ReadPlan,
        choice: &crate::session::prepared::PlanChoice,
        values: &[values::ScalarValue],
        options: parser::query::PgExplainOptions,
        analysis: Option<&mut Analysis<'_>>,
    ) -> error::Result<Plan> {
        let parameters = if choice.generic { &[][..] } else { values };
        let mut description = self
            .bound(access, plan, options.verbose, parameters)
            .ok_or_else(sql_error::unsupported)?;
        choice.record();
        let mode = Mode::for_plan(access, plan);
        let mut gather = None;
        if let Some(run) = analysis {
            let metrics = PlanMetrics::with_timing(run.options.timing);
            gather = run.run(access, plan, &metrics, false, mode)?.1;
            description.attach(&metrics);
        }
        Ok(description.finish_read(mode, gather, false))
    }
}

use super::super::write::cte::{self, Definition, Part};
use physical::recursive::Iterations;

#[derive(Default)]
struct Scope {
    definitions: Vec<(String, physical::Plan)>,
    recursive: Option<Iterations>,
}

struct Reader<'p, 'a, 's, 'w> {
    writes: Option<cte::Writes<'a, 'w>>,
    types: Parameters<'p>,
    display: &'p [values::ScalarValue],
    verbose: bool,
    analysis: Option<&'a mut Analysis<'s>>,
    scopes: Vec<Scope>,
}

impl Reader<'_, '_, '_, '_> {
    fn part(
        &mut self,
        scope: &Access<'_>,
        query: crate::QuerySource<'_>,
        retain: bool,
        skip: bool,
    ) -> error::Result<(physical::Plan, QueryRows)> {
        if query.node.as_query().is_none() {
            return cte::observed_write(
                scope,
                query,
                self.types,
                self.verbose,
                self.analysis.as_deref_mut(),
                self.writes.as_mut(),
            );
        }
        let values = self
            .analysis
            .as_ref()
            .map_or(self.display, |run| run.values);
        let start = self.analysis.as_ref().and_then(|run| Summary::start(&run.summary));
        let (plan, origins) = plan_input(scope, query, self.types, values)?;
        if let Some(run) = self.analysis.as_deref_mut() {
            Summary::planned(&mut run.summary, start);
        }
        let mut description = origins
            .bound(scope, &plan, self.verbose, self.display)
            .ok_or_else(sql_error::unsupported)?;
        let mode = Mode::for_plan(scope, &plan);
        let mut gather = None;
        let mut rows = Vec::new();
        if let Some(run) = self.analysis.as_deref_mut() {
            let metrics = PlanMetrics::with_timing(run.options.timing);
            if !skip {
                (rows, gather) = run.run(scope, &plan, &metrics, retain, mode)?;
            }
            description.attach(&metrics);
        }
        // Only a materialized definition exports its tuple descriptor.
        let columns = if retain {
            plan.columns().to_vec()
        } else {
            Vec::new()
        };
        Ok((
            description.finish_read(mode, gather, skip && self.analysis.is_some()),
            (columns, rows),
        ))
    }

    fn register(&mut self, owner: Definition<'_>, plan: physical::Plan) -> error::Result<()> {
        if self.scopes.len() <= owner.depth {
            self.scopes.resize_with(owner.depth + 1, Scope::default);
        }
        let nested = if self.scopes.len() > owner.depth + 1 {
            self.scopes
                .pop()
                .ok_or_else(sql_error::invalid_row)?
                .definitions
        } else {
            Vec::new()
        };
        let plan = plan.with_definitions(nested);
        let scope = &mut self.scopes[owner.depth];
        match owner.part {
            Part::Read => scope
                .definitions
                .push((std::str::from_utf8(owner.name)?.to_owned(), plan)),
            Part::Seed => scope.recursive = Some(Iterations::new(plan)),
            Part::CycleValues => scope
                .recursive
                .as_mut()
                .ok_or_else(sql_error::invalid_row)?
                .marks(plan),
            Part::Iteration => scope
                .recursive
                .as_mut()
                .ok_or_else(sql_error::invalid_row)?
                .record(plan),
        }
        Ok(())
    }
}

impl cte::Visitor for Reader<'_, '_, '_, '_> {
    fn read(
        &mut self,
        scope: &Access<'_>,
        query: crate::QuerySource<'_>,
        owner: Definition<'_>,
    ) -> error::Result<QueryRows> {
        let (plan, rows) = self.part(scope, query, true, false)?;
        self.register(owner, plan)?;
        Ok(rows)
    }

    fn skipped(
        &mut self,
        scope: &Access<'_>,
        query: crate::QuerySource<'_>,
        owner: Definition<'_>,
    ) -> error::Result<()> {
        let (plan, _) = self.part(scope, query, false, true)?;
        self.register(owner, plan)
    }

    fn complete(
        &mut self,
        owner: Definition<'_>,
        distinct: bool,
        traversal: &scalar::traversal::Traversal,
        result: &crate::rows::CommonRows,
    ) -> error::Result<()> {
        let scope = self
            .scopes
            .get_mut(owner.depth)
            .ok_or_else(sql_error::invalid_row)?;
        let iterations = scope.recursive.take().ok_or_else(sql_error::invalid_row)?;
        let plan = iterations
            .finish(
                distinct,
                traversal,
                result,
                self.analysis.is_some(),
                self.verbose,
            )
            .ok_or_else(sql_error::unsupported)?;
        scope
            .definitions
            .push((std::str::from_utf8(owner.name)?.to_owned(), plan));
        Ok(())
    }
}

type Definitions = Vec<(String, physical::Plan)>;

pub(in crate::session) fn definitions(
    access: &Access<'_>,
    source: crate::QuerySource<'_>,
    types: Parameters<'_>,
    verbose: bool,
    display: &[values::ScalarValue],
    analysis: Option<&mut Analysis<'_>>,
    writes: Option<cte::Writes<'_, '_>>,
) -> error::Result<(Vec<crate::rows::CommonRows>, Definitions)> {
    let control = analysis.as_ref().map(|run| run.control).unwrap_or_default();
    let mut reader = Reader {
        display,
        writes,
        types,
        verbose,
        analysis,
        scopes: Vec::new(),
    };
    let common = cte::walk_observed(
        access,
        source,
        types,
        control,
        &source.node.required_ctes(),
        &mut reader,
    )?;
    Ok((common, reader.scopes.pop().unwrap_or_default().definitions))
}

pub(in crate::session) fn read(
    access: &Access<'_>,
    source: crate::QuerySource<'_>,
    types: Parameters<'_>,
    verbose: bool,
    analysis: Option<&mut Analysis<'_>>,
    writes: Option<cte::Writes<'_, '_>>,
) -> error::Result<physical::Plan> {
    if analysis.is_none()
        && source.node.requires_cte_materialization()
        && super::super::write::commands::has_commands(source)
    {
        return super::super::write::commands::describe(access, source, types, verbose, None);
    }
    let mut analysis = analysis;
    let (common, inputs) = if source.node.requires_cte_materialization() {
        definitions(
            access,
            source,
            types,
            verbose,
            &[],
            analysis.as_deref_mut(),
            writes,
        )?
    } else {
        (Vec::new(), Vec::new())
    };
    let mut reader = Reader {
        writes: None,
        display: &[],
        types,
        verbose,
        analysis,
        scopes: Vec::new(),
    };
    if !source.node.requires_cte_materialization() {
        return Ok(reader.part(access, source, false, false)?.0);
    }
    let body = source.node.without_with_clause();
    let (main, _) = reader.part(
        &access.with_common(&common),
        crate::QuerySource {
            node: &body,
            ..source
        },
        false,
        false,
    )?;
    Ok(main.with_definitions(inputs))
}

fn text(plan: physical::Plan) -> QueryRows {
    let lines = plan.text();
    (
        columns(),
        lines
            .into_iter()
            .map(|s| vec![system_view::text(s)])
            .collect(),
    )
}
