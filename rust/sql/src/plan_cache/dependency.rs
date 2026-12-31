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

//! Validate all source occurrences before installing physical scan bindings.
//! Name resolution follows SQL qualification, while bindings follow plan order.

use super::shape::Candidate;
use crate::{rows::Access, select::ReadPlan, TableReference};
use std::sync::Arc;

pub(super) struct NamedTable {
    schema: Option<Arc<str>>,
    table: String,
    version: catalog::RelationVersion,
}

impl NamedTable {
    pub(super) fn from_reference(r: &query::RelationRef<'_>) -> Option<Self> {
        let schema = if r.schema_explicit { Some(Arc::from(std::str::from_utf8(&r.schema).ok()?)) } else { None };
        Some(Self {
            schema, table: String::from_utf8(r.name.clone()).ok()?,
            version: catalog::RelationVersion { oid: r.id, revision: r.version },
        })
    }

    fn resolve(&self, access: &Access<'_>, locks_rows: bool) -> error::Result<Option<catalog::Relation>> {
        let table = access.cached_table(catalog::TableName {
            schema: self.schema.as_deref().unwrap_or(""), table: &self.table,
        }, locks_rows)?;
        Ok(table.filter(|t| t.version() == self.version && !t.has_descendants()))
    }
}

// A self join has several occurrences of the same relation. Keep the names
// as written, even when the optimizer has eliminated a scan or reordered it.
pub(super) enum ReadDependency {
    Single(NamedTable),
    Replan(Arc<[NamedTable]>),
    Block { names: Arc<[NamedTable]>, slots: Box<[usize]> },
}

impl ReadDependency {
    pub(super) fn direct(table: &catalog::Relation, qualified: bool) -> Self {
        Self::Single(NamedTable {
            schema: qualified.then(|| table.schema_name.clone()),
            table: table.name.clone(),
            version: table.version(),
        })
    }

    pub(super) fn sources(&self) -> impl ExactSizeIterator<Item = (TableReference<'_>, catalog::RelationVersion)> {
        let names: &[NamedTable] = match self {
            Self::Single(name) => std::slice::from_ref(name),
            Self::Replan(names) | Self::Block { names, .. } => names,
        };
        names.iter().map(|name| (TableReference {
            schema: name.schema.as_deref().map(str::as_bytes),
            name: name.table.as_bytes(),
        }, name.version))
    }

    pub(super) fn block(names: &Arc<[NamedTable]>, access: &Access<'_>) -> Option<Self> {
        let bindings = access.bindings.borrow();
        let slots = bindings.iter().map(|binding| {
            let table = &binding.table;
            if !reusable(table) { return None; }
            names.iter().position(|name| name.version == table.version())
        }).collect::<Option<Box<[_]>>>()?;
        Some(Self::Block { names: names.clone(), slots })
    }

    pub(super) fn candidate(&self) -> Candidate {
        match self {
            Self::Single(name) => Candidate::Direct { qualified: name.schema.is_some() },
            Self::Block { .. } => Candidate::Block,
            Self::Replan(_) => Candidate::Replan,
        }
    }

    pub(super) fn rebind(&self, access: &Access<'_>, locks_rows: bool) -> error::Result<bool> {
        match self {
            Self::Replan(_) => return Ok(false),
            Self::Single(name) => {
                let Some(table) = name.resolve(access, locks_rows)? else { return Ok(false) };
                access.bind(table);
            }
            Self::Block { names, slots } => {
                // A late miss must leave an empty Access for ordinary planning.
                let mut tables = Vec::with_capacity(names.len());
                for name in names.iter() {
                    let Some(table) = name.resolve(access, locks_rows)? else { return Ok(false) };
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

fn reusable(table: &catalog::Relation) -> bool {
    !table.is_partitioned() && !table.has_descendants() && !table.has_row_security()
        && !table.codec().has_virtual_columns()
}

pub(super) fn single_table(access: &Access<'_>) -> Option<catalog::Relation> {
    let bindings = access.bindings.borrow();
    let [binding] = bindings.as_slice() else { return None };
    reusable(&binding.table).then(|| binding.table.clone())
}

impl ReadPlan {
    pub(super) fn matches_table(&self, table: &catalog::Relation) -> bool {
        !self.columns().iter().any(|column| column.computed)
            && self.template_scan().is_some_and(|(id, _)| !id.is_virtual() && id.version == table.version())
    }
}
