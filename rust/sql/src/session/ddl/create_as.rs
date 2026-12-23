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
use crate::{catalog::Parameters, ddl::CreateAsStatement, TableReference};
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
        ddl: Ddl<'_>,
        statement: CreateAsStatement<'_>,
        notices: &mut super::Notices,
        settings: &super::super::functions::AttemptSettings,
    ) -> error::Result<u64> {
        let CreateAsStatement {
            target, query, aliases, materialized, data, if_not_exists, unlogged, storage,
        } = statement;
        let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
        let engine = self.instance.engine();
        let access = self.read_access()?;
        let resolver = access.resolver()?;
        let name = resolver.creation_target(crate::rows::table_name(target)?)?;
        // CTAS analyzes its query even when creation will be skipped.
        // Execution and volatile expressions still require a new target.
        let statement = query.node.named_execution().map(|name| self.require_statement(name, 0)).transpose()?;
        let parsed;
        let query = if let Some(saved) = &statement {
            parsed = saved.parse(query.settings)?;
            saved.select(&parsed)?
        } else {
            query
        };
        let plan = super::super::compile_read(&access, query, Parameters::Simple)?;
        if let Some(saved) = &statement {
            saved.validate_result(plan.columns())?;
        }
        if if_not_exists && resolver.relation(name)?.is_some() {
            return super::relation_exists(name.table, true, notices).map(|()| 0);
        }
        if aliases.len() > plan.columns().len() {
            return Err(sql_error::syntax());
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
        let result = engine.with_savepoint(tx, || -> error::Result<u64> {
            ddl.create_table(
                name,
                catalog::TableDefinition {
                    unlogged,
                    options: &storage,
                    ..(&schema).into()
                },
            )?;
            if materialized {
                let definition = crate::select::analyze_select(
                    resolver, b"", query, crate::select::SelectPurpose::View, || Ok(&access),
                )?;
                ddl.materialize_view(name, definition.query, data)?;
            }
            if !data {
                return Ok(0);
            }
            let current = engine.catalog_snapshot(tx)?;
            let table = self
                .instance
                .catalog()?
                .resolver(&current)
                .with_search_path(self.search_path())
                .relation(name)?
                .ok_or(catalog::Error::InvalidCatalog)?
                .open()?;
            if materialized {
                self.restricted_operation(|| self.populate(&access, &table, plan, &Default::default()))
            } else {
                self.populate(&access, &table, plan, settings)
            }
        });
        match result {
            Err(e) if matches!(e.downcast_ref(), Some(catalog::Error::TableExists)) => {
                super::relation_exists(name.table, if_not_exists, notices).map(|()| 0)
            }
            other => other,
        }
    }

    pub(super) fn refresh_view(
        &self, ddl: &Ddl<'_>, target: TableReference<'_>, data: bool, concurrently: bool,
    ) -> error::Result<()> {
        use sql_error::{Diagnostic, SqlState};
        let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
        let engine = self.instance.engine();
        let name = self.existing_name(target)?;
        engine.with_savepoint(tx, || -> error::Result<()> {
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
            let outer = self.read_access()?;
            // As in RestrictSearchPath(), run the stored query and any nested
            // routines with the owner's identity and a private search path.
            let mut settings = self.routine_settings(&outer, owner)?;
            let key = variables::Key::SearchPath;
            let path = settings.parse(key, "pg_catalog, pg_temp").map_err(crate::diagnostic::configuration)?;
            settings.assign(key, Some(path), false, false);
            let access = crate::rows::Access {
                path: catalog::SearchPath::new(settings.search_path(), settings.current_user()),
                settings: Some((self.config.as_ref(), &settings)), ..outer
            };
            self.restricted_operation(|| {
                // Simplify a private executable copy, preserving the catalog
                // expression and its dependencies for future refreshes.
                for index in &mut target.indexes {
                    self.simplify_predicate(&access, &mut index.predicate)?;
                }
                if concurrently && !target.indexes.iter().any(usable_unique_index) {
                    let mut error = Diagnostic::error(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!(r#"cannot refresh materialized view "{}.{}" concurrently"#, name.schema, name.table));
                    error.hint = Some("Create a unique index with no WHERE clause on one or more columns of the materialized view.".into());
                    return Err(error.into());
                }
                let table = target.into_descriptor()?;
                let plan = crate::select::plan_stored(access.resolver()?, query, &access)?;
                self.populate(&access, &table, plan, &Default::default())
            })?;
            Ok(())
        })
    }

    fn populate(
        &self, access: &crate::rows::Access<'_>, table: &catalog::Relation, plan: super::super::ReadPlan,
        settings: &super::super::functions::AttemptSettings,
    ) -> error::Result<u64> {
        let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
        let engine = self.instance.engine();
        let statement = engine.begin_statement(tx)?;
        let writer = row_store::RowWriter::new(engine.statement_writes(tx, &statement));
        let mut count = 0;
        let functions = super::super::functions::Calls::new(self, access).with_settings(settings);
        let result = functions.evaluate(|eval| {
            plan.execute(&[], access, Default::default(), eval, |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::new(128).unwrap())? {
                    for mut row in batch {
                        row.insert(0, ScalarValue::NULL);
                        writer.insert(table.leaf()?, &row)?;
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


fn usable_unique_index(index: &catalog::Index) -> bool {
    index.unique && !index.exclusion && index.predicate.is_none()
        && index.parts.iter().all(|part| !matches!(part, catalog::IndexPart::Expression(_)))
}
