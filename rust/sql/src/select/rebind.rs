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

//! Reopen ordinary base tables on the current statement snapshot.
//! An owned query has no authority to reuse a previous execution's grants.

use super::{AnalyzedSelect, ColumnChecks, ReadCatalog, ReadSource, ReadTable};
use crate::{rows::{Access, Source}, CompileSettings, TableReference};

fn ordinary(table: &ReadTable<Source>) -> bool {
    matches!(&table.handle, Source::Stored(scan, _, None) if scan.is_single_relation())
        && table.virtuals.is_empty()
}

impl<'sql, 'a, 'db> AnalyzedSelect<'sql, &'a Access<'db>> {
    /// Only plain base scans can be reconstructed from names and versions.
    pub(crate) fn base_sources(&self) -> Option<&[ReadTable<Source>]> {
        if !self.views.is_empty() || self.timeout_hint_us.is_some()
            || self.stored_access.is_some() || self.write_input.is_some()
            || !self.tables.iter().all(ordinary)
        {
            return None;
        }
        Some(&self.tables)
    }

    pub(crate) fn parallel(&self) -> bool { self.parallel }

    pub(crate) fn rebind<'n>(
        mut catalog: &'a Access<'db>,
        mut query: query::Query<'sql>,
        sources: impl ExactSizeIterator<Item = (TableReference<'n>, catalog::RelationVersion)>,
        settings: CompileSettings,
        parallel: bool,
    ) -> error::Result<Option<Self>> {
        let mut checks = ColumnChecks::default();
        let mut tables = Vec::with_capacity(sources.len());
        for (reference, version) in sources {
            let Some(ReadSource::Base(table)) = catalog.lookup_source(reference, &mut checks)? else {
                return Ok(None);
            };
            if !ordinary(&table) || table.columns.id != version.oid || table.columns.version != version.revision {
                return Ok(None);
            }
            catalog.authorize_select(&table.handle)?;
            tables.push(table);
        }
        checks.enforce(&query)?;
        if query.locks_rows() { super::authorize_row_locks(catalog.resolver()?, &mut query, None)?; }
        Ok(Some(Self {
            query, write_input: None, stored_access: None, views: Default::default(),
            catalog, tables, parallel, index_scan: settings.index_scan,
            joins: settings.joins, collapse: settings.collapse, timeout_hint_us: None,
        }))
    }
}
