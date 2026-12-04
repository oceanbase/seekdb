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

#[derive(Clone, Copy)]
pub struct TableName<'a> {
    pub database: &'a [u8],
    pub name: &'a [u8],
}

pub enum RelationLookup {
    Table(Table),
    View(View),
    Missing,
    Unsupported,
}

pub trait CatalogSnapshot {
    type Error;

    /// Returns one lookup in source order for each name.
    /// Every batch in the binding request uses the same snapshot.
    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<Result<RelationLookup, Self::Error>>;

    /// Resolves names in a stored definition using only persistent catalog objects.
    fn read_view_tables(
        &self, names: &[TableName<'_>], _include_hidden_rowid: bool,
    ) -> Vec<Result<RelationLookup, Self::Error>> {
        names.iter().map(|_| Ok(RelationLookup::Unsupported)).collect()
    }

    /// Reads the base relations referenced by generated hybrid search SQL, including its heap rowid.
    fn read_hybrid_tables(&self, names: &[TableName<'_>]) -> Vec<Result<RelationLookup, Self::Error>> {
        self.read_tables(names)
    }

    /// Translates the source request against this snapshot. Unsupported inputs can use the host resolver.
    fn generate_hybrid_query(&self, _source: &sql_parser::Node) -> Option<Vec<u8>> {
        None
    }

    fn identifier_names_equal(&self, left: &[u8], right: &[u8]) -> bool {
        left.eq_ignore_ascii_case(right)
    }

    fn charset_collation(&self, _name: &[u8]) -> Option<u16> {
        None
    }

    fn explicit_collation(&self, _name: &[u8], _source_collation: u16) -> Option<u16> {
        None
    }

    fn fold_partition_name(&self, name: &[u8]) -> Vec<u8> {
        name.to_ascii_lowercase()
    }

    /// Resolves the named partition to physical leaf IDs from this catalog snapshot.
    fn read_partition_ids(&self, _table: u64, _name: &[u8]) -> Option<Vec<u64>> {
        None
    }

    /// Checks the persistent function namespace after column lookup has failed.
    fn has_stored_function(&self, _database: &[u8], _name: &[u8]) -> bool {
        false
    }
}

pub struct Table {
    pub id: u64,
    pub version: i64,
    pub has_triggers: bool,
    pub columns: Vec<Column>,
}

pub struct View {
    pub id: u64,
    pub version: i64,
    pub definition: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ColumnVisibility {
    Visible,
    Invisible,
    Hidden,
}

#[derive(Clone)]
pub struct Column {
    pub id: u64,
    pub name: Vec<u8>,
    pub visibility: ColumnVisibility,
    pub not_null_for_read: bool,
    pub auto_increment: bool,
    pub generated: bool,
    pub ty: ColumnType,
}

pub use crate::types::ColumnType;
