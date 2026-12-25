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

//! CREATE TABLE AS streams a normal read plan into a new heap in the
//! caller's transaction. The read snapshot predates target publication.
use super::{Ddl, Session};
use super::super::explain;
use binding::state::Parameters;
use crate::{QuerySource, TableReference};
use catalog_types::{
    change::FIRST_USER_COLUMN_ID,
    column_history::{ColumnDefinition, ColumnKind},
    native_table::{row_id, VersionedColumns},
};
use std::{collections::BTreeSet, num::NonZeroUsize};
use values::ScalarValue;

impl Session {
    pub(super) fn create_as(
        &self,
        ddl: &Ddl<'_>,
        target: TableReference<'_>,
        query: QuerySource<'_>,
        aliases: &[parser::Node],
        data: bool,
        materialized: bool,
        if_not_exists: bool,
        unlogged: bool,
        options: &[catalog::RelationOption<'_>],
        notices: &mut super::Notices,
        settings: &mut Option<Box<variables::SessionSettings>>,
        relations: &[crate::rows::CommonRows],
        explain: Option<(parser::query::PgExplainOptions, &mut super::super::QueryRows)>,
    ) -> error::Result<u64> {
        let tx = ddl.storage().transaction();
        let engine = self.instance.engine();
        let mut access = self.access_for(Some(tx), None)?;
        access.transition_tables = relations;
        let resolver = access.resolver()?;
        let target = crate::rows::table_name(target)?;
        // A plain EXPLAIN may be the first reference to pg_temp. Resolve
        // existing targets for IF NOT EXISTS without creating a namespace.
        let name = if target.schema == "pg_temp" && explain.as_ref().is_some_and(|(options, _)| !options.analyze) {
            target
        } else {
            resolver.creation_target(target)?
        };
        // CTAS analyzes its query even when creation will be skipped.
        // Execution and volatile expressions still require a new target.
        let args = query.node.execution_arguments();
        if (args.is_some() || explain.is_some()) && if_not_exists && resolver.relation(name)?.is_some() {
            super::relation_exists(name.table, true, notices)?;
            if let Some((options, rows)) = explain {
                if options.json { *rows = explain::json_rows(r#"["CREATE TABLE AS"]"#)?; }
            }
            return Ok(0);
        }
        let statement = args.map(|args| self.require_statement(query.node.as_text(), args.len())).transpose()?;
        let parsed;
        let query = if let Some(saved) = &statement {
            parsed = saved.parse(query.settings)?;
            saved.select(&parsed)?
        } else {
            query
        };
        // The stored rule keeps the unexpanded view references. Planning
        // consumes a separate tree and may inline and rewrite them.
        let definition = if materialized {
            Some(crate::select::analyze_select(resolver, b"", query, crate::select::SelectPurpose::View, || Ok(&access))?.query)
        } else {
            None
        };
        let (parameters, values) = if let Some(saved) = &statement {
            let values = self.execute_arguments(&access, &saved.metadata, args.unwrap_or_default())?;
            (Parameters::Prepared(saved.metadata.parameters.as_slice()), values)
        } else {
            (Parameters::Simple, Vec::new())
        };
        let values = crate::relation_names::bind(&access, parameters, &values)?;
        let display = explain.as_ref().map(|(options, _)| *options).unwrap_or_default();
        let mut summary = display.summary.then(explain::Summary::default);
        let planning = explain::Summary::start(&summary);
        let (plan, origins) = match explain {
            Some(_) => {
                let (plan, origins) = explain::plan_input(&access, query, parameters, &values)?;
                (plan, Some(origins))
            }
            None => {
                let scans = crate::select::ScanParameters::Execute(&values);
                (super::super::plan_read(&access, query, parameters, scans)?, None)
            }
        };
        explain::Summary::planned(&mut summary, planning);
        let display_values = if let Some(saved) = &statement {
            saved.metadata.validate_result(plan.columns())?;
            let generic = saved.metadata.parameters.is_empty() || self.force_generic_plan();
            saved.metadata.usage.record(generic);
            if generic { &[][..] } else { &values[..] }
        } else {
            &[]
        };
        if if_not_exists && resolver.relation(name)?.is_some() {
            return super::relation_exists(name.table, true, notices).map(|()| 0);
        }
        if aliases.len() > plan.columns().len() {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                "too many column names were specified").into());
        }
        let mut columns = vec![row_id()];
        let mut seen = BTreeSet::new();
        for (slot, output) in plan.columns().iter().enumerate() {
            let name = aliases
                .get(slot)
                .map_or(output.name.as_slice(), parser::Node::as_text);
            crate::ddl::check_column_name(name)?;
            if !seen.insert(name) {
                return Err(crate::diagnostic::duplicate_column());
            }
            let ty = output.descriptor.sql_type.clone();
            let (kind, size) = if ty.builtin().is_some() || ty.is_named_enum() || ty.is_domain() {
                crate::ddl::storage_type(ty.clone())?
            } else {
                resolver.composite_fields(ty.oid())?;
                (ColumnKind::Composite, u16::MAX.into())
            };
            let mut definition = ColumnDefinition::for_create(
                FIRST_USER_COLUMN_ID + slot as i64,
                name.to_vec(),
                kind,
                size,
                0,
                true,
            );
            if kind == ColumnKind::Composite || ty.is_named_enum() || ty.is_domain() {
                definition.sql_type = Some(ty);
            }
            columns.push(definition);
        }
        row_store::RowCodec::validate_layout(&columns)?;
        let schema = VersionedColumns::initial(columns);
        // Resolve the source against its original snapshot, before publishing
        // the target. WITH NO DATA keeps the plan and opens no read cursors.
        let description = origins.as_ref().map(|origins| {
            origins.bound(&access, &plan, display.verbose, display_values).ok_or_else(sql_error::unsupported)
        }).transpose()?;
        let render = |metrics: Option<&executor::PlanMetrics>, reads, summary| {
            let mut description = description.ok_or_else(sql_error::invalid_row)?;
            if let Some(metrics) = metrics { description.attach(metrics); }
            description.finish().rows(display.json, reads, summary)
        };
        if !display.analyze {
            if let Some((_, rows)) = explain {
                *rows = render(None, None, summary.as_ref())?;
                return Ok(0);
            }
        }
        let metrics = explain.as_ref().map(|_| executor::PlanMetrics::with_timing(display.timing));
        let execution = explain::Summary::start(&summary);
        let result = engine.with_savepoint(tx, || -> error::Result<u64> {
            ddl.create_table(
                name,
                catalog::TableDefinition {
                    unlogged,
                    options,
                    ..(&schema).into()
                },
            )?;
            if let Some(definition) = definition {
                ddl.materialize_view(name, definition, data)?;
            }
            let start = (display.json && display.buffers).then(engine::thread_block_reads);
            let count = if data {
                let current = engine.catalog_snapshot(tx)?;
                let table = self.instance.catalog()?.resolver(&current)
                    .with_search_path(self.search_path())
                    .relation(name)?.ok_or(catalog::Error::InvalidCatalog)?.open()?;
                let mut populate = || self.populate_heap(
                    &table, &plan, &access, &values, materialized, settings, metrics.as_ref(),
                );
                if materialized { self.restricted_operation(populate)? } else { populate()? }
            } else { 0 };
            if let Some((_, rows)) = explain {
                let reads = start.map(|n| engine::thread_block_reads().wrapping_sub(n));
                explain::Summary::executed(&mut summary, execution);
                *rows = render(metrics.as_ref(), reads, summary.as_ref())?;
            }
            Ok(count)
        });
        match result {
            Err(e) if matches!(e.downcast_ref(), Some(catalog::Error::TableExists)) => {
                super::relation_exists(name.table, if_not_exists, notices).map(|()| 0)
            }
            other => other,
        }
    }

    pub(super) fn refresh_materialized_view(
        &self, ddl: &Ddl<'_>, name: catalog::TableName<'_>, data: bool, concurrently: bool,
    ) -> error::Result<()> {
        use sql_error::{Diagnostic, SqlState};
        let tx = ddl.storage().transaction();
        let (owner, query, mut target, populated) = ddl.prepare_refresh(name, data, concurrently)?;
        if concurrently && !populated {
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                "CONCURRENTLY cannot be used when the materialized view is not populated").into());
        }
        if concurrently && !data {
            return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                "REFRESH options CONCURRENTLY and WITH NO DATA cannot be used together").into());
        }
        if !data { return Ok(()); }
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
            self.populate_heap(&target.into_descriptor()?, &plan, &access, &[], true, &mut None, None)?;
            Ok(())
        }))
    }

    fn populate_heap(
        &self, table: &catalog::Relation, plan: &super::super::ReadPlan, access: &crate::rows::Access<'_>,
        values: &[ScalarValue], materialized: bool, settings: &mut Option<Box<variables::SessionSettings>>,
        metrics: Option<&executor::PlanMetrics>,
    ) -> error::Result<u64> {
        let tx = access.owner.ok_or_else(sql_error::invalid_row)?;
        let engine = self.instance.engine();
        let statement = engine.begin_statement(tx)?;
        let temporary_id = self.temporary_row_id(engine, tx, table)?;
        let mut writer = row_store::RowWriter::new(engine.statement_writes(tx, &statement))
            .as_role(self.execution_settings().current_user());
        let mut count = 0;
        let attempt = super::super::AttemptSettings::from(if materialized { None } else { settings.take() });
        let functions = super::super::functions::Calls::new(self, access).with_settings(&attempt);
        if materialized {
            functions.restrict_search_path();
        }
        let result = functions.evaluate(|eval| {
            let control = metrics.map(|m| executor::ExecContext::default().with_metrics(m)).unwrap_or_default();
            plan.execute(values, access, control, eval, |mut batches| {
                let mut batch = executor::RowBatch::new(NonZeroUsize::new(128).unwrap());
                loop {
                    batches.read_into(&mut batch)?;
                    if batch.is_empty() { break; }
                    if temporary_id.is_none() { writer.reserve_hidden_ids(table.leaf()?.base.tablet, batch.len())?; }
                    for mut row in batch.drain() {
                        row.insert(0, ScalarValue::NULL);
                        writer.insert_returning_key(table.leaf()?, &row, temporary_id.as_ref().map(|f| f as &_))?;
                        count += 1;
                    }
                }
                Ok(())
            })
        });
        engine.end_statement(tx, &statement, result.is_err())?;
        result?;
        if !materialized {
            *settings = attempt.take();
        }
        Ok(count)
    }
}
