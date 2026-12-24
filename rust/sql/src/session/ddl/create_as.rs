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
use super::{Ddl, Session};
use crate::rows::Access;
use binding::state::Parameters;
use ddl::host::{Destination, QueryPlan};
use parser::query::PgExplainOptions;
use std::num::NonZeroUsize;
use values::ScalarValue;

pub(super) struct Plan<'a> {
    session: &'a Session,
    access: &'a Access<'a>,
    input: ReadPlan,
    values: Vec<ScalarValue>,
    show_parameters: bool,
    explain: Option<PgExplainOptions>,
    origins: Option<explain::Origins>,
    summary: Option<explain::Summary>,
}

pub(super) fn plan<'a>(
    session: &'a Session,
    access: &'a Access<'a>,
    query: crate::QuerySource<'_>,
    explain: Option<PgExplainOptions>,
) -> error::Result<Plan<'a>> {
    let args = query.node.execution_arguments();
    let statement = args.map(|args| session.require_statement(query.node.as_text(), args.len())).transpose()?;
    let parsed;
    let (query, parameters, values) = if let Some(saved) = &statement {
        parsed = saved.parse(query.settings)?;
        let query = saved.select(&parsed)?;
        let values = session.execute_arguments(access, &saved.metadata, args.unwrap_or_default())?;
        (query, Parameters::Prepared(saved.metadata.parameters.as_slice()), values)
    } else {
        (query, Parameters::Simple, Vec::new())
    };
    let values = match crate::relation_names::bind(access, parameters, &values)? {
        std::borrow::Cow::Borrowed(_) => values,
        std::borrow::Cow::Owned(bound) => bound,
    };
    let ((input, origins), summary) =
        explain::Summary::planning(explain.is_some_and(|display| display.summary), || match explain {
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
        let generic = saved.metadata.parameters.is_empty() || session.force_generic_plan();
        saved.metadata.usage.record(generic);
        !generic
    } else {
        false
    };
    Ok(Plan { session, access, input, values, show_parameters, explain, origins, summary })
}

impl QueryPlan for Plan<'_> {
    type Output = Reply;

    fn columns(&self) -> impl ExactSizeIterator<Item = (&[u8], &sql_types::SqlType)> {
        self.input.columns().iter().map(|c| (c.name.as_slice(), &c.descriptor.sql_type))
    }

    fn execution(&mut self) -> error::Result<impl FnOnce(Option<Destination<'_>>) -> error::Result<Reply> + '_> {
        let Self { session, access, input, values, show_parameters, explain, origins, summary } = self;
        let input = &*input;
        let display = explain.unwrap_or_default();
        let parameters = if *show_parameters { &values[..] } else { &[] };
        let description = origins
            .as_ref()
            .map(|origins| {
                origins.bound(access, input, display.verbose, parameters).ok_or_else(sql_error::unsupported)
            })
            .transpose()?;
        let metrics = explain.filter(|o| o.analyze).map(|o| executor::PlanMetrics::with_timing(o.timing));
        let execution = explain::Summary::start(summary);
        Ok(move |target: Option<Destination<'_>>| {
            let start = (display.analyze && display.json && display.buffers).then(engine::thread_block_reads);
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
            let reads = start.map(|n| engine::thread_block_reads().wrapping_sub(n));
            if let Some(metrics) = &metrics {
                explain::Summary::executed(summary, execution);
                description.attach(metrics);
            }
            Ok(Reply::Plan(description.finish().rows(display.json, reads, summary.as_ref())?))
        })
    }
}

pub(super) fn skipped(explain: Option<PgExplainOptions>, planned: bool) -> error::Result<Reply> {
    Ok(match explain {
        Some(options) if !planned && options.json => Reply::Plan(explain::json_rows(r#"["CREATE TABLE AS"]"#)?),
        Some(options) => Reply::Plan((explain::plan_columns(options), Vec::new())),
        None => Reply::Command("SELECT", Some(0)),
    })
}

impl Session {
    pub(super) fn refresh_materialized_view(
        &self,
        ddl: &Ddl<'_>,
        name: catalog::TableName<'_>,
        data: bool,
        concurrently: bool,
    ) -> error::Result<()> {
        use sql_error::{Diagnostic, SqlState};
        let tx = ddl.storage().transaction();
        let (owner, query, mut target, populated) = ddl.prepare_refresh(name, data, concurrently)?;
        if concurrently && !populated {
            return Err(Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                "CONCURRENTLY cannot be used when the materialized view is not populated",
            )
            .into());
        }
        if concurrently && !data {
            return Err(Diagnostic::error(
                SqlState::SYNTAX_ERROR,
                "REFRESH options CONCURRENTLY and WITH NO DATA cannot be used together",
            )
            .into());
        }
        if !data {
            return Ok(());
        }
        self.with_execution_role(tx, owner, || self.restricted_operation(|| {
            let mut settings = self.execution_settings().clone();
            let path = variables::Value::Text(sql_types::postgres::MAINTENANCE_SEARCH_PATH.into());
            settings.assign(variables::Key::SearchPath, Some(path), true, true);
            let access = crate::rows::Access {
                path: self.path_for(&settings),
                settings: Some((self.config.as_ref(), &settings)),
                ..self.access_for(Some(tx), None)?
            };
            // Simplify a private copy. The catalog retains the original expression and dependencies.
            for index in &mut target.indexes {
                self.simplify_predicate(&access, &mut index.predicate)?;
            }
            if concurrently && !target.indexes.iter().any(|index| {
                index.ready && index.unique && !index.exclusion && index.predicate.is_none()
                    && !index.parts.iter().any(|part| matches!(part, catalog::IndexPart::Expression(..)))
            }) {
                let mut error = Diagnostic::error(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!(r#"cannot refresh materialized view "{}.{}" concurrently"#, name.schema, name.table));
                error.hint = Some("Create a unique index with no WHERE clause on one or more columns of the materialized view.".into());
                return Err(error.into());
            }
            let plan = crate::select::plan_stored(access.resolver()?, &access, target.oid, query)?;
            self.populate_heap(&target.into_descriptor()?, &plan, &access, &[], true, None)?;
            Ok(())
        }))
    }

    fn populate_heap(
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
            let control = metrics.map(|m| executor::ExecContext::default().with_metrics(m)).unwrap_or_default();
            plan.execute(values, access, control, eval, |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::new(128).unwrap())? {
                    if temporary_id.is_none() {
                        writer.reserve_hidden_ids(table.leaf()?.base.tablet, batch.len())?;
                    }
                    for mut row in batch {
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
