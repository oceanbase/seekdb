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

pub struct Assertion {
    pub condition: Vec<u8>,
    pub message: Option<Vec<u8>>,
}

/// Embedded SQL statements extracted from a simple procedural scalar function
/// for expression-index immutability and purity validation.
pub struct IndexBody {
    /// Declared parameter and local variable types indexed by slot.
    /// `None` slots are synthetic CASE operands inferred when binding.
    pub types: Vec<Option<SqlType>>,
    pub statements: Vec<IndexStatement>,
}

/// Assignment/conversion target constraint on an extracted PL/pgSQL statement.
pub enum IndexTarget {
    /// No destination conversion (e.g. `PERFORM`, `RAISE`, bare `SELECT`).
    None,
    /// Single scalar expression assigned or coerced to this target type.
    Scalar(SqlType),
    /// `SELECT ... INTO` destination types; projection count must match exactly.
    Into(Vec<SqlType>),
}

pub struct IndexStatement {
    pub sql: Vec<u8>,
    /// Visible lexical bindings in scope order: `(optional_label, name, slot)`.
    pub bindings: Vec<(Option<String>, String, usize)>,
    /// Synthetic CASE-operand slot whose type is defined by this statement.
    pub defines_slot: Option<usize>,
    /// Destination type(s) receiving this statement's projection(s).
    pub target: IndexTarget,
}

/// A language may offer SQL projections for use without a live session
/// (for example, in index expressions). Fields are in result-column order.
pub enum Projection {
    Scalar {
        sql: Vec<u8>,
        assertions: Vec<Assertion>,
        notices: Vec<FunctionNotice>,
    },
    Row(Vec<Option<Vec<u8>>>),
}

pub enum Validation<'a> {
    Function {
        types: &'a dyn crate::TypeCatalog,
        definition: Definition<'a>,
        span: sql_types::query::Span,
        setting: &'a dyn Fn(&str) -> Option<crate::Setting>,
        notice: &'a mut dyn FnMut(Diagnostic),
        projection: &'a mut Option<Projection>,
    },
    Trigger(&'a [u8]),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerTiming {
    Before,
    After,
    InsteadOf,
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
    pub timing: TriggerTiming,
    pub arguments: &'a [String],
    pub old: Option<Row>,
    pub new: Option<Row>,
    pub types: &'a dyn Types,
}

pub enum Invocation<'a, 'set> {
    Function(Call<'a>, Option<(Set<'set>, &'a mut Vec<Row>)>),
    Trigger(Trigger<'a>),
}

pub enum Returned {
    Value(ScalarValue),
    Trigger(Option<Row>),
}

/// Stateless entry points. The caller owns the invocation and all its resources.
pub trait Language: Sync {
    fn language(&self) -> RoutineLanguage;
    fn validate(&self, input: Validation<'_>) -> Result<()>;
    fn inline(&self, host: &dyn Host, source: &[u8]) -> Result<()>;
    fn call(&self, host: &dyn Host, input: Invocation<'_, '_>) -> Result<Returned>;

    fn context(&self, signature: &str, line: usize, label: &str) -> String {
        format!("function {signature} line {line} at {label}")
    }
    fn unresolved_argument(&self, _name: &str, _ty: Oid) -> error::Error {
        sql_error::unsupported()
    }
    fn index_expressions(
        &self,
        _types: &dyn crate::TypeCatalog,
        _definition: Definition<'_>,
    ) -> Result<Option<IndexBody>> {
        Ok(None)
    }
}
