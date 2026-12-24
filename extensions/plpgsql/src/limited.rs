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

//! Capabilities outside the integer SPI experiment fail explicitly.
use super::*;
use error::Result;
impl TypeCatalog for Session {
    fn declared_type(&self, _: &str) -> Result<SqlType> {
        Err(sql_error::unsupported())
    }
    fn type_oid(&self, _: Option<&str>, _: &str) -> Result<Option<Oid>> {
        Err(sql_error::unsupported())
    }
    fn namespace_oid(&self, _: &str) -> Result<Option<Oid>> {
        Err(sql_error::unsupported())
    }
    fn is_composite(&self, _: Oid) -> Result<bool> {
        Err(sql_error::unsupported())
    }
    fn column_type(&self, _: &str, _: &str, _: &str) -> Result<ColumnType> {
        Err(sql_error::unsupported())
    }
    fn composite_fields(&self, _: Oid) -> Result<Vec<(String, SqlType)>> {
        Err(sql_error::unsupported())
    }
    fn composite_slots(&self, _: Oid) -> Result<Vec<Slot>> {
        Err(sql_error::unsupported())
    }
    fn function_type(&self, oid: Oid) -> Result<SqlType> {
        if oid == Oid::INT4 {
            Ok(oid.sql_type())
        } else {
            Err(sql_error::unsupported())
        }
    }
    fn resolve_type(&self, _: Oid, _: i32, _: Oid) -> Result<SqlType> {
        Err(sql_error::unsupported())
    }
    fn format_type(&self, _: Oid, _: Option<i32>) -> Result<String> {
        Err(sql_error::unsupported())
    }
    fn range_subtype(&self, _: Oid) -> Result<Option<Oid>> {
        Err(sql_error::unsupported())
    }
    fn array_type(&self, _: Oid) -> Result<Option<SqlType>> {
        Err(sql_error::unsupported())
    }
    fn array_type_oid(&self, _: Oid) -> Result<Option<Oid>> {
        Err(sql_error::unsupported())
    }
    fn domain_type(&self, _: Oid) -> Result<Option<SqlType>> {
        Err(sql_error::unsupported())
    }
    fn assignment_cast(&self, _: Oid, _: Oid) -> Result<bool> {
        Err(sql_error::unsupported())
    }
}
impl Types for Session {
    fn input(&self, _: String, _: Oid, _: i32) -> Result<values::ScalarValue> {
        Err(sql_error::unsupported())
    }
    fn output(&self, _: &values::ScalarValue, _: Oid) -> Result<String> {
        Err(sql_error::unsupported())
    }
    fn diagnostic_value(&self, _: &values::ScalarValue, _: Oid) -> Result<String> {
        Err(sql_error::unsupported())
    }
    fn record(&self, _: Vec<values::ScalarValue>, _: &[SqlType]) -> Result<values::ScalarValue> {
        Err(sql_error::unsupported())
    }
}
impl Cursors for Session {
    fn available(&self, _: &str) -> Result<()> {
        Err(sql_error::unsupported())
    }
    fn generate(&self) -> String {
        String::new()
    }
    fn id(&self, _: &str) -> Result<u64> {
        Err(sql_error::unsupported())
    }
    fn fetch(
        &self,
        _: &str,
        _: u64,
        _: sql_types::query::CursorMotion,
        _: Option<&mut dyn FnMut(&[Column], Option<Row>, u64) -> Result<()>>,
    ) -> Result<u64> {
        Err(sql_error::unsupported())
    }
    fn close(&self, _: &str, _: bool) -> Result<()> {
        Err(sql_error::unsupported())
    }
}
