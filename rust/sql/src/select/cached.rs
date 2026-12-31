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

//! A cached query owns its syntax-independent data, never a snapshot, lock
//! or catalog handle. Physical bindings are rebuilt in execution order.

mod snapshot;

use super::{AnalyzedSelect, ColumnChecks, ReadCatalog, ReadPlan, ReadSource, ReadTable};
use crate::{rows::{Access, Source}, CompileSettings, PreparedMetadata, TableReference};
use query::Query;
use std::sync::Arc;

struct NamedTable {
    schema: Option<Arc<str>>,
    table: String,
    version: catalog::RelationVersion,
}

impl NamedTable {
    fn resolve(&self, access: &Access<'_>) -> error::Result<Option<catalog::Relation>> {
        let table = access.cached_table(catalog::TableName {
            schema: self.schema.as_deref().unwrap_or(""), table: &self.table,
        })?;
        Ok(table.filter(|t| t.version() == self.version && !t.has_descendants()))
    }
}

// A self join has several occurrences of the same relation. Keep the names
// as written, even when the optimizer has eliminated a scan or reordered it.
enum Dependencies {
    Single(NamedTable),
    Block { names: Arc<[NamedTable]>, slots: Box<[usize]> },
}

pub(crate) struct ReadDependency(Dependencies);

impl ReadDependency {
    pub(crate) fn new(table: &catalog::Relation, qualified: bool) -> Self {
        Self(Dependencies::Single(NamedTable {
            schema: qualified.then(|| table.schema_name.clone()),
            table: table.name.clone(),
            version: table.version(),
        }))
    }

    fn names(&self) -> &[NamedTable] {
        match &self.0 {
            Dependencies::Single(name) => std::slice::from_ref(name),
            Dependencies::Block { names, .. } => names,
        }
    }

    pub(crate) fn qualified(&self) -> bool {
        matches!(&self.0, Dependencies::Single(name) if name.schema.is_some())
    }

    pub(crate) fn rebind(&self, access: &Access<'_>) -> error::Result<bool> {
        match &self.0 {
            Dependencies::Single(name) => {
                let Some(table) = name.resolve(access)? else { return Ok(false) };
                access.bind(table);
            }
            Dependencies::Block { names, slots } => {
                // A late miss must leave an empty Access for ordinary planning.
                let mut tables = Vec::with_capacity(names.len());
                for name in names.iter() {
                    let Some(table) = name.resolve(access)? else { return Ok(false) };
                    tables.push(table);
                }
                for &slot in slots.iter() {
                    access.bind(tables[slot].clone());
                }
            }
        }
        Ok(true)
    }
}

pub(crate) struct CachedRead {
    query: Query<'static>,
    parallel: bool,
    parameters: Vec<Option<sql_types::SqlType>>,
    // Direct scans use the compact single dependency, also shared by literal reads.
    names: Option<Arc<[NamedTable]>>,
}

fn ordinary(table: &ReadTable<Source>) -> bool {
    matches!(&table.handle, Source::Stored(scan, _, None) if scan.is_single_relation())
        && table.virtuals.is_empty()
}

impl CachedRead {
    pub(crate) fn capture(read: &AnalyzedSelect<'_, &Access<'_>>, metadata: &PreparedMetadata, block: bool) -> Option<Self> {
        if read.tables.is_empty() || read.tables.len() > 16 || !read.tables.iter().all(ordinary)
            || !read.views.is_empty() || read.timeout_hint_us.is_some()
            || read.stored_access.is_some() || read.write_input.is_some()
        {
            return None;
        }
        let q = &read.query;
        if block {
            if !snapshot::reusable(q) { return None; }
        } else if read.tables.len() != 1 || !q.called_functions().is_empty()
            || q.projection.iter().any(|p| !matches!(p.expression, query::Expr::Column(_)) || p.parameter_template.is_some())
        {
            return None;
        }
        let mut names = Vec::new();
        let query = snapshot::copy(q, 0, &mut |r| {
            if block {
                let schema = if r.schema_explicit { Some(Arc::from(std::str::from_utf8(&r.schema).ok()?)) } else { None };
                names.push(NamedTable {
                    schema, table: String::from_utf8(r.name.clone()).ok()?,
                    version: catalog::RelationVersion { oid: r.id, revision: r.version },
                });
            }
            Some(())
        })?;
        if block && names.len() != read.tables.len() { return None; }
        let names = block.then(|| Arc::from(names));
        Some(Self { query, names, parallel: read.parallel, parameters: metadata.parameters.clone() })
    }

    pub(crate) fn block(&self) -> bool { self.names.is_some() }

    pub(crate) fn dependencies(&self, access: &Access<'_>) -> Option<ReadDependency> {
        let names = self.names.as_ref()?;
        let bindings = access.bindings.borrow();
        let slots = bindings.iter().map(|binding| {
            let table = &binding.table;
            if table.is_partitioned() || table.has_descendants() || table.has_row_security()
                || table.codec().has_virtual_columns()
            {
                return None;
            }
            names.iter().position(|name| name.version == table.version())
        }).collect::<Option<Box<[_]>>>()?;
        Some(ReadDependency(Dependencies::Block { names: names.clone(), slots }))
    }

    pub(crate) fn revalidate<'a, 'db>(
        &self, mut catalog: &'a Access<'db>, dependency: &ReadDependency, settings: CompileSettings, metadata: &PreparedMetadata,
    ) -> error::Result<Option<AnalyzedSelect<'static, &'a Access<'db>>>> {
        if self.parameters != metadata.parameters { return Ok(None); }
        let mut checks = ColumnChecks::default();
        let mut tables = Vec::with_capacity(dependency.names().len());
        for name in dependency.names() {
            let reference = TableReference {
                schema: name.schema.as_deref().map(str::as_bytes), name: name.table.as_bytes(),
            };
            let Some(ReadSource::Base(table)) = catalog.lookup_source(reference, &mut checks)? else {
                return Ok(None);
            };
            if !ordinary(&table) || table.columns.id != name.version.oid || table.columns.version != name.version.revision {
                return Ok(None);
            }
            catalog.authorize_select(&table.handle)?;
            tables.push(table);
        }
        checks.enforce(&self.query)?;
        let Some(query) = snapshot::copy(&self.query, 0, &mut |_| Some(())) else { return Ok(None) };
        Ok(Some(AnalyzedSelect {
            query, write_input: None, stored_access: None, views: Default::default(),
            catalog, tables, parallel: self.parallel, index_scan: settings.index_scan,
            joins: settings.joins, collapse: settings.collapse, timeout_hint_us: None,
        }))
    }
}

impl ReadPlan {
    pub(crate) fn reusable_block(&self) -> bool {
        !self.requires_transaction && !self.locks_rows && !self.expanded && self.records.is_empty()
            && self.timeout_hint_us.is_none()
    }
}
