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

//! Catalog-owned rules for writing system table rows and their indexes.

pub(crate) mod database;
pub(crate) mod relation;

use crate::bridge::ffi::CatalogLayout;
use crate::tables::live_table_version;
use crate::{CatalogTable, FieldValue, Result, Statement};

/// All physical tables that store one logical row, with the base table first.
struct CatalogRows(Vec<CatalogLayout>);

impl CatalogRows {
    fn resolve(statement: &Statement<'_>, tables: &[CatalogTable]) -> Result<Self> {
        let reader = statement.reader();
        let layouts = tables.iter()
            .map(|&table| Ok(CatalogLayout {
                table: table as u64,
                version: live_table_version(&reader, table)?,
            }))
            .collect::<Result<_>>()?;
        Ok(Self(layouts))
    }

    fn insert(&self, statement: &mut Statement<'_>, fields: &[(&str, FieldValue<'_>)]) -> Result<()> {
        statement.insert_catalog_fields(&self.0, fields)
    }

    fn erase_prefix(&self, statement: &mut Statement<'_>, prefix: i64) -> Result<()> {
        statement.erase_catalog_prefix(&self.0, prefix)
    }
}
