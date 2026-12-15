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

//! Transactional writes and publication of catalog objects.

mod publication;
mod write;

pub use publication::{reserve_tablets, CatalogEdit, CatalogWriter, DATABASE_EXISTS};
pub use write::relation::StagedRelation;

// The legacy writer uses local object IDs, independent of PostgreSQL catalog OIDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectId(pub u64);

pub struct RelationDefinition {
    pub collation: charset::TextCollation,
    pub database_id: u64,
    pub user_id: u64,
    pub name: Vec<u8>,
    pub source_sql: Vec<u8>,
    pub base: Option<ObjectId>,
    pub columns: Vec<catalog_types::column_history::ColumnDefinition>,
}

/// Resolved identity and persisted locator of an existing relation.
pub struct RelationRemoval {
    pub id: ObjectId,
    pub database: u64,
    pub base: Option<ObjectId>,
    pub name: Vec<u8>,
    pub tablet: u64,
}

pub struct DatabaseDefinition<'a> {
    pub collation: charset::TextCollation,
    pub name: &'a [u8],
    pub source_sql: &'a [u8],
}
