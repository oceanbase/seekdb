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
        explain: Option<(bool, &mut Vec<String>)>,
    ) -> error::Result<u64> {
        let tx = ddl.storage().transaction();
        let engine = self.instance.engine();
        let mut access = self.access_for(Some(tx), None)?;
        access.transition_tables = relations;
        let resolver = access.resolver()?;
        let name = resolver.creation_target(crate::rows::table_name(target)?)?;
        // CTAS analyzes its query even when creation will be skipped.
        // Execution and volatile expressions still require a new target.
        let args = query.node.execution_arguments();
        if (args.is_some() || explain.is_some()) && if_not_exists && resolver.relation(name)?.is_some() {
            return super::relation_exists(name.table, true, notices).map(|()| 0);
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
        let plan = super::super::plan_read(&access, query, parameters, crate::select::ScanParameters::Execute(&values))?;
        if let Some(saved) = &statement {
            saved.metadata.validate_result(plan.columns())?;
            saved.metadata.usage.record(saved.metadata.parameters.is_empty() || self.force_generic_plan());
        }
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
            let (kind, size) = if ty.builtin().is_some() || ty.is_named_enum() {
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
        let metrics = explain.as_ref().map(|_| executor::PlanMetrics::default());
        if let Some((false, lines)) = explain {
            *lines = super::super::explain::physical_lines(&access, &plan, None)?;
            return Ok(0);
        }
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
                ddl.materialize(name, definition, data)?;
            }
            let count = if data {
                self.populate_heap(name, &plan, &access, &values, materialized, settings, metrics.as_ref())?
            } else { 0 };
            if let Some((_, lines)) = explain {
                *lines = super::super::explain::physical_lines(&access, &plan, metrics.as_ref())?;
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
        &self, ddl: &Ddl<'_>, name: catalog::TableName<'_>, data: bool,
    ) -> error::Result<()> {
        let (owner, query) = ddl.refresh_materialized_view(name, data)?;
        if data {
            let access = self.access_for(Some(ddl.storage().transaction()), None)?;
            let plan = crate::select::plan_stored(access.resolver()?, &access, owner, query)?;
            self.populate_heap(name, &plan, &access, &[], true, &mut None, None)?;
        }
        Ok(())
    }

    fn populate_heap(
        &self, name: catalog::TableName<'_>, plan: &super::super::ReadPlan, access: &crate::rows::Access<'_>,
        values: &[ScalarValue], materialized: bool, settings: &mut Option<Box<variables::SessionSettings>>,
        metrics: Option<&executor::PlanMetrics>,
    ) -> error::Result<u64> {
        let tx = access.owner.ok_or_else(sql_error::invalid_row)?;
        let engine = self.instance.engine();
        let current = engine.catalog_snapshot(tx)?;
        let table = self
            .instance
            .catalog()?
            .resolver(&current)
            .with_search_path(self.search_path())
            .relation(name)?
            .ok_or(catalog::Error::InvalidCatalog)?
            .open()?;
        let statement = engine.begin_statement(tx)?;
        let place = self.heap_placement(engine, tx, &table)?;
        let mut writer = row_store::RowWriter::new(engine.statement_writes(tx, &statement));
        let mut count = 0;
        let functions = super::super::functions::Calls::new(self, access);
        if materialized {
            functions.restrict_search_path();
        }
        let result = functions.evaluate(|eval| {
            let control = metrics.map(|m| executor::ExecContext::default().with_metrics(m)).unwrap_or_default();
            plan.execute(values, access, control, eval, |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::new(128).unwrap())? {
                    if place.is_none() { writer.reserve_hidden_ids(table.leaf()?.base.tablet, batch.len())?; }
                    for mut row in batch {
                        row.insert(0, ScalarValue::NULL);
                        writer.insert_returning_key(table.leaf()?, &row, place.as_ref().map(|f| f as &_))?;
                        count += 1;
                    }
                }
                Ok(())
            })
        });
        engine.end_statement(tx, &statement, result.is_err())?;
        result?;
        if !materialized {
            *settings = functions.changes();
        }
        Ok(count)
    }
}
