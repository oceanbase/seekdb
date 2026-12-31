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

//! The owned part of an analyzed direct read. This is deliberately smaller
//! than AnalyzedSelect: no borrowed SQL, catalog, scan handle or snapshot.

use super::{AnalyzedSelect, ColumnChecks, ReadCatalog, ReadSource};
use crate::{rows::{Access, Source}, CompileSettings, TableReference};
use query::{Query, RangeTableEntry, RelationRef, SourceId, TargetEntry};
use std::{borrow::Cow, sync::Arc};

/// Re-resolve unqualified names on the executing search path. Never keep
/// a catalog handle or a lock in the cache between executions.
pub(crate) struct ReadDependency {
    schema: Option<Arc<str>>,
    table: String,
    version: catalog::RelationVersion,
}

impl ReadDependency {
    pub(crate) fn new(table: &catalog::Relation, qualified: bool) -> Self {
        Self {
            schema: qualified.then(|| table.schema_name.clone()),
            table: table.name.clone(),
            version: table.version(),
        }
    }

    pub(crate) fn qualified(&self) -> bool { self.schema.is_some() }

    pub(crate) fn rebind(&self, access: &Access<'_>) -> error::Result<bool> {
        let table = access.cached_table(catalog::TableName {
            schema: self.schema.as_deref().unwrap_or(""), table: &self.table,
        })?;
        let Some(table) = table.filter(|t| !t.has_descendants() && t.version() == self.version) else {
            return Ok(false);
        };
        access.bind(table);
        Ok(true)
    }
}

pub(crate) struct CachedRead {
    projection: Vec<TargetEntry<'static>>,
    filter: Vec<query::Predicate>,
    alias: Option<Vec<u8>>,
    root: SourceId,
    binding: Option<query::ScanSlot>,
    parallel: bool,
    parameters: Vec<Option<sql_types::SqlType>>,
}

impl CachedRead {
    pub(crate) fn capture(read: &AnalyzedSelect<'_, &Access<'_>>, metadata: &crate::PreparedMetadata) -> Option<Self> {
        let table = read.single_base_table()?;
        let Source::Stored(scan, _, None) = &table.handle else { return None };
        let q = &read.query;
        let [RangeTableEntry::Table(r)] = q.relations.as_slice() else { return None };
        let [(root, query::Source::Table(query::RelationIndex(0)))] = q.sources.nodes.as_slice() else {
            return None;
        };
        let opt = &q.options;
        if scan.is_partitioned() || !table.virtuals.is_empty() || read.timeout_hint_us.is_some()
            || read.stored_access.is_some() || read.write_input.is_some()
            || q.sources.root_id() != Some(*root) || !q.hints.items.is_empty()
            || !q.hints.name.is_empty() || q.hints.enable_hidden_rowid || q.hints.from_collapse_limit.is_some()
            || opt.row_presence || opt.values_list || opt.distinct || opt.distinct_on != 0
            || opt.requested_order != 0 || opt.straight_join || opt.calc_found_rows
            || q.lock.is_some() || !q.lock_targets.is_empty() || !q.named_window_columns.is_empty()
            || q.grouping.is_some() || !q.having.is_empty() || !q.order.is_empty() || q.limit.is_some()
            || !q.warnings.is_empty() || !q.subqueries.is_empty() || !q.common_tables.is_empty()
            || q.set.is_some() || r.only || r.shared_binding || r.returning_image || r.index_hints.is_some()
            || r.snapshot.is_some() || r.sampling.is_some() || r.partitions.is_some()
            || r.column_labels.is_some() || !q.called_functions().is_empty()
        {
            return None;
        }
        let mut projection = Vec::with_capacity(q.projection.len());
        for item in &q.projection {
            if !matches!(item.expression, query::Expr::Column(_)) || item.parameter_template.is_some() {
                return None;
            }
            projection.push(TargetEntry {
                sql_type: item.sql_type.clone(),
                expression: item.expression.clone(),
                source_name: Cow::Owned(item.source_name.to_vec()),
                original_name: item.original_name.as_ref().map(|s| Cow::Owned(s.to_vec())),
                display_name: Cow::Owned(item.display_name.to_vec()),
                from_star: item.from_star,
                explicit_alias: item.explicit_alias,
                parameter_template: None,
            });
        }
        Some(Self {
            parameters: metadata.parameters.clone(),
            projection, filter: q.filter.clone(), root: *root, binding: r.binding,
            alias: r.alias.as_ref().map(|s| s.to_vec()), parallel: read.parallel,
        })
    }

    pub(crate) fn revalidate<'a, 'db>(
        &self, mut catalog: &'a Access<'db>, dependency: &ReadDependency, settings: CompileSettings, metadata: &crate::PreparedMetadata,
    ) -> error::Result<Option<AnalyzedSelect<'static, &'a Access<'db>>>> {
        if self.parameters != metadata.parameters { return Ok(None); }
        let name = TableReference {
            schema: dependency.schema.as_deref().map(str::as_bytes),
            name: dependency.table.as_bytes(),
        };
        let mut checks = ColumnChecks::default();
        let Some(ReadSource::Base(table)) = catalog.lookup_source(name, &mut checks)? else {
            return Ok(None);
        };
        let Source::Stored(scan, _, None) = &table.handle else { return Ok(None) };
        if table.columns.id != dependency.version.oid || table.columns.version != dependency.version.revision
            || !table.virtuals.is_empty() || scan.is_partitioned()
        {
            return Ok(None);
        }
        catalog.authorize_select(&table.handle)?;
        let relation = RelationRef {
            id: table.columns.id, version: table.columns.version,
            schema: table.columns.schema.clone(), name: table.name.clone(),
            alias: self.alias.clone().map(Cow::Owned), schema_explicit: name.schema.is_some(),
            binding: self.binding, shared_binding: false,
            returning_image: false, only: false, index_hints: None, sampling: None,
            snapshot: None, partitions: None, column_labels: None,
        };
        let query = Query {
            options: Default::default(), hints: Default::default(), lock: None, lock_targets: vec![],
            projection: self.projection.clone(), relations: vec![RangeTableEntry::Table(relation)],
            sources: query::Sources {
                nodes: vec![(self.root, query::Source::Table(query::RelationIndex(0)))],
                roots: vec![self.root],
            },
            filter: self.filter.clone(), named_window_columns: vec![], grouping: None,
            having: vec![], warnings: vec![], order: vec![], limit: None, subqueries: vec![],
            common_tables: vec![], set: None,
        };
        checks.enforce(&query)?;
        Ok(Some(AnalyzedSelect {
            query, write_input: None, stored_access: None, views: Default::default(),
            catalog, tables: vec![table], parallel: self.parallel, index_scan: settings.index_scan,
            joins: settings.joins, collapse: settings.collapse, timeout_hint_us: None,
        }))
    }
}
