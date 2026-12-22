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

//! Statement-local metadata and binding ownership. Search only borrows statistics.

use crate::{access::IndexColumn, Unsupported};
use query::RelationRef;

#[derive(Clone, Default)]
pub struct ColumnOrigin {
    pub schema: Vec<u8>,
    pub alias: Vec<u8>,
    pub table: Vec<u8>,
    pub primary_key: Option<u64>,
}

pub struct JoinStats {
    pub primary: u64,
    pub rows: Option<f64>,
    /// Column ID and whether a single-column equality is unique.
    pub indexes: Vec<(u64, bool)>,
}

/// Metadata needed to select a fulltext access path.
pub struct FulltextIndex {
    pub id: sql_types::Oid,
    pub version: std::num::NonZeroU64,
    pub name: Vec<u8>,
    pub column: u64,
}

pub struct ScanTable<T> {
    pub handle: T,
    pub slots: Vec<u64>,
    pub origin: ColumnOrigin,
    pub ordinary: bool,
    pub fulltext: bool,
}

/// Metadata for one usable single-column index. No storage cursor is opened.
pub struct IndexMeta<'a> {
    pub id: u64,
    pub name: &'a [u8],
    pub column: IndexColumn,
    /// The entire key is unique and excludes NULL even in preexisting rows.
    pub unique_non_null: bool,
}

pub trait PlanCatalog {
    type Table;
    type Index;
    type Error: From<Unsupported>;

    fn function_type(&self, oid: sql_types::Oid) -> Result<sql_types::SqlType, Self::Error>;
    fn scan_rows(&self, table: &Self::Table) -> Result<Option<f64>, Self::Error>;
    fn join_stats(&self, source: &RelationRef<'_>) -> Result<Option<JoinStats>, Self::Error>;
    fn take_table(&mut self, source: &RelationRef<'_>) -> Result<ScanTable<Self::Table>, Self::Error>;
    fn require_base(&mut self, table: &Self::Table) -> Result<(), Self::Error>;
    fn fulltext(&mut self, table: &Self::Table) -> Result<Vec<FulltextIndex>, Self::Error>;
    fn tuple_index(
        &mut self,
        table: &Self::Table,
        filter: &[query::Predicate],
    ) -> Result<Option<(Self::Index, crate::access::TupleSearch)>, Self::Error>;
    fn visit_indexes(
        &mut self,
        table: &Self::Table,
        visit: impl FnMut(Self::Index, IndexMeta<'_>),
    ) -> Result<(), Self::Error>;
}
