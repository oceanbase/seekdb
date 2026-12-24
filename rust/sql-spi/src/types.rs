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

use error::Result;
use sql_types::{Oid, SqlType};

pub type Slot = Option<(String, SqlType)>;

#[derive(serde::Serialize, serde::Deserialize)]
pub enum ColumnType {
    MissingTable,
    MissingColumn,
    System(Oid),
    User(SqlType),
}

/// Catalog lookups are scoped to the active search path and snapshot.
/// Value operations also need the catalog that describes their types.
pub trait Types: TypeCatalog {
    fn input(&self, text: String, ty: Oid, typmod: i32) -> Result<values::ScalarValue>;
    fn output(&self, value: &values::ScalarValue, ty: Oid) -> Result<String>;
    fn diagnostic_value(&self, value: &values::ScalarValue, ty: Oid) -> Result<String>;
    fn record(
        &self,
        values: Vec<values::ScalarValue>,
        types: &[SqlType],
    ) -> Result<values::ScalarValue>;
}

pub trait TypeCatalog {
    fn declared_type(&self, spelling: &str) -> Result<SqlType>;
    fn type_oid(&self, schema: Option<&str>, name: &str) -> Result<Option<Oid>>;
    fn namespace_oid(&self, name: &str) -> Result<Option<Oid>>;
    fn is_composite(&self, oid: Oid) -> Result<bool>;
    fn column_type(&self, schema: &str, table: &str, column: &str) -> Result<ColumnType>;
    fn composite_fields(&self, oid: Oid) -> Result<Vec<(String, SqlType)>>;
    fn composite_slots(&self, oid: Oid) -> Result<Vec<Slot>>;
    fn function_type(&self, oid: Oid) -> Result<SqlType>;
    fn resolve_type(&self, oid: Oid, typmod: i32, collation: Oid) -> Result<SqlType>;
    fn format_type(&self, oid: Oid, typmod: Option<i32>) -> Result<String>;
    fn range_subtype(&self, oid: Oid) -> Result<Option<Oid>>;
    fn array_type(&self, oid: Oid) -> Result<Option<SqlType>>;
    fn array_type_oid(&self, oid: Oid) -> Result<Option<Oid>>;
    fn domain_type(&self, oid: Oid) -> Result<Option<SqlType>>;
    fn assignment_cast(&self, from: Oid, to: Oid) -> Result<bool>;
}
