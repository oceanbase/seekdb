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

use super::*;
use error::Result;
impl Types for Session {
    fn input(&self, text: String, ty: Oid, typmod: i32) -> Result<ScalarValue> {
        rpc(Request::Input(text, ty, typmod))
    }
    fn output(&self, v: &ScalarValue, ty: Oid) -> Result<String> {
        rpc(Request::Output(v.clone(), ty))
    }
    fn diagnostic_value(&self, v: &ScalarValue, ty: Oid) -> Result<String> {
        rpc(Request::DiagnosticValue(v.clone(), ty))
    }
    fn record(&self, values: Row, types: &[SqlType]) -> Result<ScalarValue> {
        rpc(Request::Record(values, types.into()))
    }
}
impl TypeCatalog for Session {
    fn declared_type(&self, s: &str) -> Result<SqlType> {
        rpc(Request::DeclaredType(s.into()))
    }
    fn type_oid(&self, s: Option<&str>, n: &str) -> Result<Option<Oid>> {
        rpc(Request::TypeOid(s.map(Into::into), n.into()))
    }
    fn namespace_oid(&self, n: &str) -> Result<Option<Oid>> {
        rpc(Request::NamespaceOid(n.into()))
    }
    fn is_composite(&self, o: Oid) -> Result<bool> {
        rpc(Request::IsComposite(o))
    }
    fn column_type(&self, s: &str, t: &str, c: &str) -> Result<ColumnType> {
        rpc(Request::ColumnType(s.into(), t.into(), c.into()))
    }
    fn composite_fields(&self, o: Oid) -> Result<Vec<(String, SqlType)>> {
        rpc(Request::CompositeFields(o))
    }
    fn composite_slots(&self, o: Oid) -> Result<Vec<Slot>> {
        rpc(Request::CompositeSlots(o))
    }
    fn function_type(&self, o: Oid) -> Result<SqlType> {
        // Built-ins have a fixed signature type, including unbound RECORD
        // which cannot be decoded as a stored row layout.
        match o.as_builtin() {
            Some(ty) => Ok(ty.sql_type()),
            None => rpc(Request::FunctionType(o)),
        }
    }
    fn resolve_type(&self, o: Oid, m: i32, c: Oid) -> Result<SqlType> {
        rpc(Request::ResolveType(o, m, c))
    }
    fn format_type(&self, o: Oid, m: Option<i32>) -> Result<String> {
        rpc(Request::FormatType(o, m))
    }
    fn range_subtype(&self, o: Oid) -> Result<Option<Oid>> {
        rpc(Request::RangeSubtype(o))
    }
    fn array_type(&self, o: Oid) -> Result<Option<SqlType>> {
        rpc(Request::ArrayType(o))
    }
    fn array_type_oid(&self, o: Oid) -> Result<Option<Oid>> {
        rpc(Request::ArrayTypeOid(o))
    }
    fn domain_type(&self, o: Oid) -> Result<Option<SqlType>> {
        rpc(Request::DomainType(o))
    }
    fn assignment_cast(&self, a: Oid, b: Oid) -> Result<bool> {
        rpc(Request::AssignmentCast(a, b))
    }
}
