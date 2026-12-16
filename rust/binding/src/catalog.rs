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

pub use catalog_types::{Column, ColumnType, ColumnVisibility, RelationLookup, Table, TableName, View};

use sql_types::postgres::{Builtin, routines::{CallName, Coercion, Routine}};

/// Snapshot-scoped metadata. The binding layer owns candidate selection.
pub trait Builtins {
    fn infer_parameter(&self, slot: usize, ty: Builtin) -> error::Result<()>;
    fn builtin_namespace(&self, schema: Option<&str>) -> error::Result<bool>;
    fn composite_fields(&self, oid: sql_types::postgres::Oid) -> error::Result<Vec<(String, sql_types::postgres::TypeRef)>>;
    fn regclass_input(&self, text: &str) -> error::Result<sql_types::postgres::Oid>;
    fn array_type_oid(&self, element: sql_types::postgres::Oid) -> error::Result<Option<sql_types::postgres::Oid>>;
    fn is_enum(&self, _oid: sql_types::postgres::Oid) -> error::Result<bool> { Ok(false) }
    fn type_oid(&self, schema: Option<&str>, name: &str) -> error::Result<Option<sql_types::postgres::Oid>>;
    fn procedure_by_signature(&self, schema: Option<&str>, name: &str, args: &[sql_types::postgres::Oid])
        -> error::Result<Option<sql_types::postgres::Oid>>;
    fn procedure_oids(&self, schema: Option<&str>, name: &str) -> error::Result<Vec<sql_types::postgres::Oid>>;
    fn lookup_type(&self, name: &str) -> error::Result<Option<Builtin>>;
    fn cast(&self, from: Builtin, to: Builtin) -> error::Result<Option<Coercion>>;
    fn preference(&self, ty: Builtin) -> error::Result<(u8, bool)>;
    fn operator_function(&self, schema: Option<&str>, symbol: &str,
        left: sql_types::postgres::Oid, right: sql_types::postgres::Oid,
    ) -> error::Result<Option<std::sync::Arc<query::SqlFunction>>>;
    fn function_candidates(&self, schema: Option<&str>, name: &str, args: &[Option<Builtin>]) -> error::Result<Vec<query::Candidate>>;
    fn candidates(&self, name: CallName<'_>, args: &[Option<Builtin>]) -> error::Result<Vec<Routine>>;
}

pub trait CatalogSnapshot {
    fn builtins(&self) -> Option<&dyn Builtins> { None }

    /// Return the operation selected by the implementing procedure.
    fn resolve_comparison(
        &self, operator: crate::Comparison, operands: [sql_types::postgres::Builtin; 2],
    ) -> error::Result<crate::Comparison>;

    /// Returns one lookup in source order for each name.
    /// Every batch in the binding request uses the same snapshot.
    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<error::Result<RelationLookup>>;

    /// Resolves names in a stored definition using only persistent catalog objects.
    fn read_view_tables(
        &self, names: &[TableName<'_>], _include_hidden_rowid: bool,
    ) -> Vec<error::Result<RelationLookup>> {
        names.iter().map(|_| Ok(RelationLookup::Unsupported)).collect()
    }

    /// Reads the base relations referenced by generated hybrid search SQL, including its heap rowid.
    fn read_hybrid_tables(&self, names: &[TableName<'_>]) -> Vec<error::Result<RelationLookup>> {
        self.read_tables(names)
    }

    /// Translates the source request against this snapshot. Unsupported inputs can use the host resolver.
    fn generate_hybrid_query(&self, _source: &parser::Node) -> Option<Vec<u8>> {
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
    fn read_partition_ids(&self, _table: catalog_types::Oid, _name: &[u8]) -> Option<Vec<u64>> {
        None
    }

    /// Checks the persistent function namespace after column lookup has failed.
    fn has_stored_function(&self, _schema: &[u8], _name: &[u8]) -> bool {
        false
    }
}
