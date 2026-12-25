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

//! VACUUM, ANALYZE and the physical rewrites shared by CLUSTER and REINDEX.
use crate::{notices::Notices, Ddl};
use catalog::{CatalogEdit, TableChange, TableEdit, TableName};
use parser::{Node, TableReference};
use storage_row::RowRead;

pub(crate) struct TableMaintenance<'sql> {
    tables: Vec<(TableReference<'sql>, Vec<&'sql str>)>,
    pub(crate) vacuum: bool,
    full: bool,
    analyze: bool,
}

impl<'sql> TableMaintenance<'sql> {
    pub(crate) fn parse(node: &'sql Node) -> error::Result<Self> {
        let (vacuum, analyze, full) = node.maintenance_options();
        let mut tables = Vec::new();
        for (name, fields) in node.maintenance_tables() {
            let columns = fields.iter().map(|c| std::str::from_utf8(c.as_text())).collect::<Result<_, _>>()?;
            tables.push((name.into(), columns));
        }
        Ok(Self { tables, vacuum, analyze, full })
    }

    pub(crate) fn execute(
        self,
        ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
        statistics_target: Option<i64>,
        notices: &mut Notices,
    ) -> error::Result<&'static str> {
        let target = statistics_target.ok_or(catalog::Error::InvalidCatalog)?;
        let mut maintain = |name: TableName<'_>, columns: &[&str]| -> error::Result<()> {
            if self.full {
                ddl.vacuum_full(name, columns)?;
            }
            if !ddl.maintain_table(name, columns, self.analyze.then_some(target))? {
                let operation = if self.vacuum { "vacuum" } else { "analyze" };
                notices.warning(
                    sql_error::SqlState::WARNING,
                    format!(r#"permission denied to {operation} "{}", skipping it"#, name.table),
                );
            }
            Ok(())
        };
        if self.tables.is_empty() {
            let tables = ddl.resolve(|resolver| Ok(resolver.maintenance_tables(ddl.actor)?))?;
            for (schema, table) in tables {
                maintain(TableName { schema: &schema, table: &table }, &[])?;
            }
        } else {
            let targets = self.tables.into_iter()
                .map(|(table, columns)| ddl.lookup_name(table).map(|name| (name, columns)))
                .collect::<error::Result<Vec<_>>>()?;
            for (name, columns) in targets {
                maintain(name, &columns)?;
            }
        }
        Ok(if self.vacuum { "VACUUM" } else { "ANALYZE" })
    }
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    /// Publish cardinality from the same snapshot for ANALYZE and VACUUM.
    /// Storage maintenance owns flushing and reclaiming tablet generations.
    fn maintain_table(
        &self,
        name: TableName<'_>,
        columns: &[&str],
        analyze_target: Option<i64>,
    ) -> error::Result<bool> {
        use std::ops::Bound::Unbounded;
        self.execute(|catalog| {
            let mut targets = catalog.lock_maintenance(name, columns, analyze_target)?;
            if targets.is_empty() { return Ok(false); }
            for i in 0..targets.len() {
                let (ancestors, rest) = targets.split_at_mut(i);
                let target = &mut rest[0];
                let Some(heap) = target.heap() else { continue };
                let read = self.storage.read(heap.tablet)?;
                if let Some(sample) = &mut target.sample {
                    let relation = sample.relation().clone();
                    let mut mappings = Vec::new();
                    let mut next = target.parent;
                    while let Some(index) = next {
                        let parent = &ancestors[index];
                        if let Some(sample) = &parent.sample {
                            mappings.push((index, sample.leaf_mapping(&relation)?));
                        }
                        next = parent.parent;
                    }
                    let mut rows = row_store::scan(relation.codec(), &read, None, None)?;
                    while let Some(row) = rows.advance()? {
                        sample.observe(row.values());
                        for (index, mapping) in &mappings {
                            if let Some(parent) = &mut ancestors[*index].sample {
                                parent.observe(&mapping.parent_values(row.values())?);
                            }
                        }
                        target.count += 1;
                    }
                } else {
                    let rows = read.scan(storage_row::ScanRange {
                        lower: Unbounded, upper: Unbounded, reverse: false, limit: usize::MAX,
                    })?;
                    for row in rows {
                        row?;
                        target.count += 1;
                    }
                }
            }
            while let Some(mut target) = targets.pop() {
                if let Some(index) = target.parent {
                    targets[index].count += target.count;
                }
                if let Some(sample) = target.sample.take() {
                    catalog.publish_statistics(&mut target, sample, self.notice)?;
                }
                catalog.publish_cardinality(target)?;
            }
            Ok(true)
        })
    }

    pub(crate) fn cluster_table(&self, name: TableName<'_>, index: Option<&str>) -> error::Result<()> {
        self.execute(|catalog| {
            let (edit, sort) = catalog.lock_cluster_table(name, index)?;
            self.rewrite_table(&catalog, edit, sort)
        })
    }

    fn vacuum_full(&self, name: TableName<'_>, columns: &[&str]) -> error::Result<()> {
        self.execute(|catalog| {
            let edit = catalog.lock_for_maintenance(name, columns, catalog_storage::ObjectLockMode::AccessExclusive)?;
            self.rewrite_table(&catalog, edit, None)
        })
    }

    pub(crate) fn rewrite_table(
        &self, catalog: &CatalogEdit<'_>, mut edit: TableEdit, sort: Option<catalog::Oid>,
    ) -> error::Result<()> {
        let source = edit.table().clone().into_descriptor()?;
        let schema = edit.table().schema().clone();
        let action = crate::table::layout::StorageAction::Rewrite;
        let retired = self.stage_altered_layout(catalog, &mut edit, &schema, action)?;
        let target = edit.table().clone().into_descriptor()?;
        catalog.stage_table(edit, TableChange::Storage)?;
        if let Some(id) = sort {
            self.cluster_heap(&source, &target, id)?;
            self.retire(&retired)
        } else {
            self.apply_rows(crate::rewrite::RowWork {
                source, target, schema, action, retired,
                checks: Vec::new(), transforms: Default::default(),
                generated: Vec::new(), identities: Vec::new(),
            })
        }
    }

    fn cluster_heap(
        &self, source: &catalog::Relation, target: &catalog::Relation, id: catalog::Oid,
    ) -> error::Result<()> {
        let index = source.index_target(id)?;
        let read = self.storage.read(source.leaf()?.base.tablet)?;
        let mut rows = row_store::scan(source.codec(), &read, None, None)?;
        let mut sorted = Vec::new();
        while let Some(row) = rows.advance()? {
            let primary = row_store::row_key(source.codec(), row.values())?;
            let mut entries = index.entries_with_notice(source.codec(), &primary, row.values(), self.notice)?;
            let key = entries.pop().ok_or(catalog::Error::InvalidCatalog)?.key;
            sorted.push((key, row));
        }
        sorted.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let leaf = target.leaf()?;
        self.storage.with_statement(|statement| {
            let writer = row_store::RowWriter::new(statement);
            for (_, row) in sorted {
                writer.insert_rewritten_with_notice(leaf, row.values(), self.notice)
                    .map_err(|error| crate::index::backfill::index_build_error(target, error, row.values()))?;
            }
            Ok(())
        })
    }
}
