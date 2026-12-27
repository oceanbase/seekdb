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

/// Optional qualified name supplied when creating an identity sequence.
pub struct IdentitySequenceName {
    pub schema: Option<String>,
    pub name: String,
}

/// Explicit sequence names keyed by the target column in a single DDL statement.
pub type IdentityNames = std::collections::BTreeMap<Vec<u8>, IdentitySequenceName>;

/// A constraint name supplied with a CREATE TABLE or ADD COLUMN declaration.
/// The name is persisted exclusively in pg_constraint.
pub struct NotNullName {
    pub validated: bool,
    pub no_inherit: bool,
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

/// A validated scalar assignment, or a RESET when the value is absent.
#[derive(Clone, Copy)]
pub struct RelationOption<'a> {
    pub name: &'a str,
    pub value: Option<&'a str>,
}

/// A column referenced by an inline declaration may be added by this
/// very statement. Resolve its storage ID only against the final layout.
#[derive(Clone)]
pub struct InlineIndex {
    pub timing: ConstraintTiming,
    pub include: Vec<Vec<u8>>,
    pub only: bool,
    pub columns: Vec<Vec<u8>>,
    pub primary: bool,
    pub name: Vec<u8>,
    pub generated: bool,
    pub unique: bool,
    pub nulls_not_distinct: bool,
}

/// Names are scoped to this definition, never to the transaction.
pub struct TableDefinition<'a> {
    pub options: &'a [RelationOption<'a>],
    pub unlogged: bool,
    pub schema: &'a VersionedColumns,
    pub primary_name: Option<&'a str>,
    pub primary_include: &'a [Vec<u8>],
    pub indexes: &'a [InlineIndex],
    pub not_null: &'a [NotNullName],
}

impl<'a> From<&'a VersionedColumns> for TableDefinition<'a> {
    fn from(schema: &'a VersionedColumns) -> Self {
        Self {
            schema,
            options: &[],
            unlogged: false,
            primary_name: None,
            primary_include: &[],
            indexes: &[],
            not_null: &[],
        }
    }
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub enum ConstraintTiming {
    #[default]
    Immediate,
    Deferrable,
    Deferred,
}

impl ConstraintTiming {
    pub fn flags(self) -> (i64, i64) {
        ((self != Self::Immediate).into(), (self == Self::Deferred).into())
    }
}
