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

//! Bound object definitions and conditions for one catalog publication.

use sql_types::IntegerWidth;

pub const FIRST_USER_COLUMN_ID: u64 = 16;

#[derive(Clone, Copy)]
pub enum ColumnKind {
    Signed(IntegerWidth),
    Varbinary,
    Utf8mb4,
}

pub struct Column<'a> {
    pub id: u64,
    pub name: &'a [u8],
    pub kind: ColumnKind,
    pub length: u32,
    pub key: bool,
    pub nullable: bool,
}

/// The index owner can already exist or be created earlier in this same batch.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BaseRelation {
    Existing(u64),
    Created(usize),
}

pub struct RelationDefinition<'a> {
    pub database_id: u64,
    pub user_id: u64,
    pub name: &'a [u8],
    pub source_sql: &'a [u8],
    pub base: Option<BaseRelation>,
    pub columns: &'a [Column<'a>],
}

pub struct DatabaseDefinition<'a> {
    pub name: &'a [u8],
    pub source_sql: &'a [u8],
}

pub enum ObjectChange<'a> {
    CreateDatabase(DatabaseDefinition<'a>),
    CreateRelation(RelationDefinition<'a>),
}

pub enum Precondition {
    DatabaseVersion { id: u64, version: i64 },
    TableVersion { id: u64, version: i64 },
}

pub struct ChangeSet<'a> {
    pub case_sensitive: bool,
    pub preconditions: &'a [Precondition],
    pub objects: &'a [ObjectChange<'a>],
}
