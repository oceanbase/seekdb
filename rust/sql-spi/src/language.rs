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
    postgres::routines::{FunctionNotice, OutputBinding},
    Oid, SqlType,
};
use std::any::Any;
use std::cell::RefCell;
use std::sync::{Arc, Weak};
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

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Assertion {
    pub condition: Vec<u8>,
    pub message: Option<Vec<u8>>,
}

/// A language may offer SQL projections for use without a live session
/// (for example, in index expressions). Fields are in result-column order.
#[derive(serde::Serialize, serde::Deserialize)]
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

/// Output of this invocation. Forwarding preserves row order and reports
/// the number of rows actually accepted by the caller.
pub trait RowReceiver {
    fn emit(&mut self, row: Row) -> Result<()>;
    fn append_plan(&mut self, plan: &dyn crate::Plan) -> Result<usize> {
        let mut count = 0;
        plan.stream(crate::StreamMode::Collect, &mut |row| {
            self.emit(row)?;
            count += 1;
            Ok(true)
        })?;
        Ok(count)
    }
}

impl<F: FnMut(Row) -> Result<()>> RowReceiver for F {
    fn emit(&mut self, row: Row) -> Result<()> { self(row) }
}

pub struct Set<'a> {
    pub fields: &'a [(String, Oid)],
    pub receiver: &'a mut dyn RowReceiver,
}

/// A statement's link to a language-owned, immutable program. Each language
/// chooses its own program type. Expiration or a different type is a miss.
/// Never put an invocation's arguments, variables or SQL services here.
#[derive(Default)]
pub struct ProgramSlot(RefCell<Option<Weak<dyn Any + Send + Sync>>>);

impl ProgramSlot {
    pub fn get<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.0.borrow().as_ref()?.upgrade()?.downcast().ok()
    }

    pub fn remember<T: Any + Send + Sync>(&self, program: &Arc<T>) {
        let weak = Arc::downgrade(program);
        self.0.replace(Some(weak));
    }
}

pub struct Call<'a> {
    /// Offer the same slot only while the definition, execution identity
    /// and type resolution environment are unchanged. Process-local only.
    pub program: Option<&'a ProgramSlot>,
    pub oid: Oid,
    pub signature: &'a str,
    pub definition: Definition<'a>,
    pub arguments: &'a [ScalarValue],
    pub types: &'a dyn Types,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[derive(serde::Serialize, serde::Deserialize)]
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
    pub operation: &'a str,
    pub timing: TriggerTiming,
    pub arguments: &'a [String],
    pub old: Option<Row>,
    pub new: Option<Row>,
    pub types: &'a dyn Types,
}

pub enum Invocation<'a, 'set> {
    Function(Call<'a>, Option<Set<'set>>),
    Trigger(Trigger<'a>),
}

#[derive(serde::Serialize, serde::Deserialize)]
pub enum Returned {
    Value(ScalarValue),
    Trigger(Option<Row>),
}

/// Stateless entry points. The caller owns the invocation and all its resources.
pub trait Language: Sync {
    fn validate(&self, input: Validation<'_>) -> Result<()>;
    fn inline(&self, host: &dyn Host, source: &[u8]) -> Result<()>;
    fn call(&self, host: &dyn Host, input: Invocation<'_, '_>) -> Result<Returned>;

    fn return_context(&self, _signature: &str, _source: &[u8]) -> Option<String> { None }
    fn context(&self, signature: &str, line: usize, label: &str) -> String {
        format!("function {signature} line {line} at {label}")
    }
    fn unresolved_argument(&self, _name: &str, _ty: Oid) -> error::Error {
        sql_error::unsupported()
    }
}

#[cfg(test)]
mod tests {
    use super::{Arc, ProgramSlot};

    #[test]
    fn statement_slot_borrows_only_live_programs_of_the_requested_type() {
        let slot = ProgramSlot::default();
        let program = Arc::new(String::from("first"));
        slot.remember(&program);
        assert!(slot.get::<Vec<u8>>().is_none());
        let active = slot.get::<String>().unwrap();
        drop(program);
        assert_eq!(active.as_str(), "first");
        drop(active);
        assert!(slot.get::<String>().is_none());

        let next = Arc::new(String::from("second"));
        slot.remember(&next);
        assert!(Arc::ptr_eq(&slot.get::<String>().unwrap(), &next));
    }
}
