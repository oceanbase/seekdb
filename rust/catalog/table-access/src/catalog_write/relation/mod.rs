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

//! System table layout and object writes for tables and indexes.

mod create;
mod remove;

pub use create::StagedRelation;
pub(crate) use create::stage as create;
pub(crate) use remove::stage as remove;

use crate::CatalogTable::{self, *};

const LIVE_RELATIONS: &[CatalogTable] = &[
    TableDefinitions,
    TablesByDataTable,
    TablesByDatabaseAndName,
    TablesByName,
];
const RELATION_HISTORY: &[CatalogTable] = &[TableHistory, TableHistoryByDataTable];
const LIVE_COLUMNS: &[CatalogTable] = &[ColumnDefinitions, ColumnsByTableAndName, ColumnsByName];
const COLUMN_REVISIONS: &[CatalogTable] = &[ColumnHistory];
const ORIGINAL_VERSION: &[CatalogTable] = &[OriginalTableVersion];
