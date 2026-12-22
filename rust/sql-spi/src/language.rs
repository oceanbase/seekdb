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

use crate::{Host, Row, Types};
use error::Result;
use sql_error::Diagnostic;
use sql_types::{
    postgres::routines::{FunctionNotice, OutputBinding, RoutineLanguage},
    Oid, SqlType,
};
use values::ScalarValue;

pub struct Definition<'a> {
    pub name: &'a str,
    pub source: &'a [u8],
    pub names: &'a [String],
    pub args: &'a [SqlType],
    pub result: &'a SqlType,
    pub returns_set: bool,
    pub outputs: &'a [(String, Oid)],
    pub bindings: &'a [OutputBinding],
}

/// A single local composite, initialized by independent field assignments.
pub struct RecordBody {
    pub schema: Option<String>,
    pub ty: String,
    pub fields: Vec<(String, parser::Node)>,
}

pub enum Validated {
    Body,
    Expression(Vec<u8>, Vec<FunctionNotice>),
    Record(RecordBody),
}

pub struct Set<'a> {
    pub fields: &'a [(String, Oid)],
    pub reserve: &'a mut dyn FnMut(usize) -> bool,
}

pub struct Call<'a> {
    pub oid: Oid,
    pub signature: &'a str,
    pub definition: Definition<'a>,
    pub arguments: &'a [ScalarValue],
    pub types: &'a dyn Types,
}

/// Rows contain only visible table columns. The writer preserves hidden fields.
pub struct Trigger<'a> {
    pub oid: Oid,
    pub function: &'a str,
    pub source: &'a [u8],
    pub name: &'a str,
    pub schema: &'a str,
    pub table: &'a str,
    pub table_oid: Oid,
    pub row_type: SqlType,
    pub columns: &'a [SqlType],
    pub operation: &'static str,
    pub before: bool,
    pub arguments: &'a [String],
    pub old: Option<Row>,
    pub new: Option<Row>,
    pub types: &'a dyn Types,
}

/// Statically linked language entry points. Per-call state lives in the caller
/// and the language frame, never in the shared handler.
pub trait Language: Sync {
    fn language(&self) -> RoutineLanguage;
    fn context(&self, signature: &str, line: usize, label: &str) -> String;
    fn validate(
        &self,
        types: &dyn crate::TypeCatalog,
        definition: Definition<'_>,
        span: sql_types::query::Span,
        setting: &dyn Fn(&str) -> Option<crate::Setting>,
        notice: &mut dyn FnMut(Diagnostic),
    ) -> Result<Validated>;
    fn validate_trigger(&self, source: &[u8]) -> Result<()>;
    fn unresolved_argument(&self, name: &str, ty: Oid) -> error::Error;
    fn inline(&self, host: &dyn Host, source: &[u8]) -> Result<()>;
    fn call(
        &self,
        host: &dyn Host,
        call: Call<'_>,
        set: Option<(Set<'_>, &mut Vec<Row>)>,
    ) -> Result<ScalarValue>;
    fn trigger(&self, host: &dyn Host, trigger: Trigger<'_>) -> Result<Option<Row>>;
}
