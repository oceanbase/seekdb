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

//! Definitions used to create catalog objects.

use crate::{native_table::VersionedColumns, Oid};
use std::num::NonZeroU64;

pub const FIRST_USER_COLUMN_ID: i64 = 16;

/// A constraint name supplied with a CREATE TABLE or ADD COLUMN declaration.
/// The name is persisted exclusively in pg_constraint.
pub struct NotNullName {
    pub column: Vec<u8>,
    pub constraint: String,
}

#[derive(Clone, Copy)]
pub struct TableName<'a> {
    pub schema: &'a str,
    pub table: &'a str,
}
impl<'a> From<&'a str> for TableName<'a> {
    fn from(table: &'a str) -> Self {
        Self {
            schema: "public",
            table,
        }
    }
}

/// A plan may only use this version within the database that bound it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelationVersion {
    pub oid: Oid,
    pub revision: NonZeroU64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DropBehavior {
    Restrict,
    Cascade,
}

pub struct InlineIndex {
    pub generated: bool,
    pub name: Vec<u8>,
    /// Zero-based position among the declared columns, excluding hidden keys.
    pub slot: usize,
    pub unique: bool,
}

/// Names are scoped to this definition, never to the transaction.
pub struct TableDefinition<'a> {
    pub schema: &'a VersionedColumns,
    pub primary_name: Option<&'a str>,
    pub indexes: &'a [InlineIndex],
    pub not_null: &'a [NotNullName],
}

impl<'a> From<&'a VersionedColumns> for TableDefinition<'a> {
    fn from(schema: &'a VersionedColumns) -> Self {
        Self {
            schema,
            primary_name: None,
            indexes: &[],
            not_null: &[],
        }
    }
}
