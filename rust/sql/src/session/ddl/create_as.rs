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

//! Plan a source on one snapshot. The read plan and its EXPLAIN description
//! must outlive execution, including a write into a newly published target.
use super::super::{explain, ReadPlan, Reply};
use super::Session;
use crate::rows::Access;
use binding::state::Parameters;
use ddl::host::{Destination, QueryPlan};
use parser::query::PgExplainOptions;
use std::num::NonZeroUsize;
use values::ScalarValue;

pub(super) struct Plan<'a> {
    session: &'a Session,
    access: Access<'a>,
    input: ReadPlan,
    values: Vec<ScalarValue>,
    show_parameters: bool,
    output: explain::PlanOutput,
    origins: Option<explain::Origins>,
    summary: Option<explain::Summary>,
}

pub(super) fn plan<'a>(
    binding: &'a super::access::Binding<'a>,
    query: crate::QuerySource<'_>,
    explain: Option<PgExplainOptions>,
) -> error::Result<Plan<'a>> {
    let session = binding.env.session;
    let access = &binding.access;
    let args = query.node.execution_arguments();
    let statement = args.map(|args| session.require_statement(query.node.as_text(), args.len())).transpose()?;
    let parsed;
    let (mut query, parameters, values) = if let Some(saved) = &statement {
        parsed = saved.parse(query.settings)?;
        let query = saved.select(&parsed)?;
        let arguments = session.bind_execute_arguments(access, &saved.metadata, args.unwrap_or_default())?;
        let values = arguments.evaluate(session, access, access.statement_settings)?;
        (query, Parameters::Prepared(saved.metadata.parameters.as_slice()), values)
    } else if explain.is_some_and(|options| options.generic_plan) {
        (query, Parameters::Prepared(&[]), Vec::new())
    } else {
        (query, Parameters::Simple, Vec::new())
    };
    // EXECUTE arguments may change scan settings. Freeze them for both planning
    // and execution without borrowing the mutable attempt across further PL calls.
    // Keep the original DDL identity, namespace and catalog snapshot.
    let mut source = access.with_common(access.common);
    let mut settings = binding.env.settings();
    if statement.is_some() {
        if let Some(mut pending) = binding.env.attempt.borrow().clone() {
            if pending.current_role() != settings.current_role() {
                let role = (settings.current_role(), settings.current_user().to_owned(), settings.superuser());
                pending.set_identity(false, Some(role), true, true);
            }
            settings = binding.argument_settings.get_or_init(|| pending);
            source.settings = Some((session.config.as_ref(), settings));
            // The prepared statement's literals were parsed before evaluating the arguments.
            Session::apply_planner_settings(&mut query.settings, settings);
        }
    }
    let access = &source;
    let output = explain::PlanOutput::new(access, query.node, explain.unwrap_or_default());
    let values = match crate::relation_names::bind(access, parameters, &values)? {
        std::borrow::Cow::Borrowed(_) => values,
        std::borrow::Cow::Owned(bound) => bound,
    };
    let ((input, origins), summary) =
        explain::Summary::planning(output.options, || match explain {
            Some(_) => {
                let (plan, origins) = explain::plan_input(access, query, parameters, &values)?;
                Ok((plan, Some(origins)))
            }
            None => {
                let scans = crate::select::ScanParameters::Execute(&values);
                Ok((super::super::plan_read(access, query, parameters, scans)?, None))
            }
        })?;
    let show_parameters = if let Some(saved) = &statement {
        saved.metadata.validate_result(input.columns())?;
        let generic = saved.metadata.parameters.is_empty() || Session::force_generic_plan_for(settings);
        saved.metadata.usage.record(generic);
        !generic
    } else {
        false
    };
    Ok(Plan { session, access: source, input, values, show_parameters, output, origins, summary })
}

impl QueryPlan for Plan<'_> {
    type Output = Reply;

    fn columns(&self) -> impl ExactSizeIterator<Item = (&[u8], &sql_types::SqlType)> {
        self.input.columns().iter().map(|c| (c.name.as_slice(), &c.descriptor.sql_type))
    }

    fn execution(&mut self) -> error::Result<impl FnOnce(Option<Destination<'_>>) -> error::Result<Reply> + '_> {
        let Self { session, access, input, values, show_parameters, output, origins, summary } = self;
        let access = &*access;
        let input = &*input;
        let display = output.options;
        let parameters = if *show_parameters { &values[..] } else { &[] };
        let description = origins
            .as_ref()
            .map(|origins| {
                let mut description = origins.bound(access, input, display.verbose, parameters)
                    .ok_or_else(sql_error::unsupported)?;
                if display.costs {
                    description.estimate(access, input);
                }
                description.track_memory(input, display.memory);
                Ok::<_, error::Error>(description)
            })
            .transpose()?;
        let metrics = display.analyze.then(|| explain::metrics(display));
        let execution = explain::Summary::start(summary);
        Ok(move |target: Option<Destination<'_>>| {
            let _timing = engine::track_io_timing(display.buffers
                && access.settings.is_some_and(|(_, settings)| settings.track_io_timing()));
            let start = (display.analyze && display.buffers).then(explain::BufferReads::snapshot);
            let count = if let Some(target) = target {
                let tx = access.owner.ok_or_else(sql_error::invalid_row)?;
                let current = session.instance.engine().catalog_snapshot(tx)?;
                let table = session
                    .instance
                    .catalog()?
                    .resolver(&current)
                    .with_search_path(access.path)
                    .relation(target.name)?
                    .ok_or(catalog::Error::InvalidCatalog)?
                    .open()?;
                let populate =
                    || session.populate_heap(&table, input, access, values, target.restricted, metrics.as_ref());
                if target.restricted {
                    session.restricted_operation(populate)?
                } else {
                    populate()?
                }
            } else {
                0
            };
            let Some(mut description) = description else {
                return Ok(Reply::Command("SELECT", Some(count)));
            };
            let reads = start.map(explain::BufferReads::elapsed);
            if let Some(metrics) = &metrics {
                explain::Summary::executed(summary, execution);
                description.attach(metrics);
            }
            let plan = description.finish();
            let settings = access.statement_settings.map(|attempt| attempt.borrow());
            let rows = match settings.as_deref().and_then(|s| s.as_deref()) {
                Some(staged) if display.settings => plan.render(
                    *output, reads, summary.as_ref(), Some(explain::planning_settings(staged)),
                )?,
                _ => plan.rows(access, *output, reads, summary.as_ref())?,
            };
            Ok(Reply::Plan(rows))
        })
    }
}

pub(super) fn skipped(explain: Option<PgExplainOptions>, planned: bool) -> error::Result<Reply> {
    Ok(match explain {
        Some(options) if !planned && options.output != parser::query::PgExplainOutput::Text =>
            Reply::Plan(explain::encode(options.output, &serde_json::json!(["CREATE TABLE AS"]))?),
        Some(options) => Reply::Plan((explain::plan_columns(options), Vec::new())),
        None => Reply::Command("SELECT", Some(0)),
    })
}

impl Session {
    pub(super) fn populate_heap(
        &self,
        table: &catalog::Relation,
        plan: &super::super::ReadPlan,
        access: &crate::rows::Access<'_>,
        values: &[ScalarValue],
        materialized: bool,
        metrics: Option<&executor::PlanMetrics>,
    ) -> error::Result<u64> {
        let tx = access.owner.ok_or_else(sql_error::invalid_row)?;
        let engine = self.instance.engine();
        let statement = engine.begin_statement(tx)?;
        let temporary_id = self.temporary_row_id(engine, tx, table)?;
        let mut writer = row_store::RowWriter::new(engine.statement_writes(tx, &statement))
            .as_role(self.execution_settings().current_user());
        let mut count = 0;
        let local = super::super::AttemptSettings::default();
        let functions = super::super::functions::Calls::new(self, access);
        let functions = if materialized {
            let restricted = functions.with_settings(&local);
            restricted.restrict_search_path();
            restricted
        } else {
            functions
        };
        let result = functions.evaluate(|eval| {
            let effective = access.settings.map_or_else(|| self.execution_settings(), |(_, current)| current);
            let control = self.statement_limits(executor::ExecContext::default(), effective, &self.instance.active_workers);
            let control = metrics.map_or(control, |m| control.with_metrics(m));
            plan.execute(values, access, control, eval, |mut batches| {
                let mut batch = executor::RowBatch::new(NonZeroUsize::new(128).unwrap());
                loop {
                    batches.read_into(&mut batch)?;
                    if batch.is_empty() { break; }
                    if temporary_id.is_none() {
                        writer.reserve_hidden_ids(table.leaf()?.base.tablet, batch.len())?;
                    }
                    for mut row in batch.drain() {
                        row.insert(0, ScalarValue::NULL);
                        writer.insert_returning_key(
                            table.leaf()?,
                            &row,
                            temporary_id.as_ref().map(|f| f as &_),
                        )?;
                        count += 1;
                    }
                }
                Ok(())
            })
        });
        engine.end_statement(tx, &statement, result.is_err())?;
        result?;
        Ok(count)
    }
}
