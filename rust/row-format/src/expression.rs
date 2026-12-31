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

use values::ScalarValue;

/// Borrowed for one evaluation. A cached expression never owns session state.
pub type RowCall<'a> = dyn Fn(sql_types::postgres::routines::SessionFunction, &[ScalarValue])
    -> error::Result<ScalarValue> + 'a;

/// An executable scalar bound to the column slots of one physical layout.
pub struct RowExpression {
    owner: Option<std::sync::Arc<str>>,
    evaluate:
        Box<dyn Fn(&[ScalarValue], Option<&dyn Fn(String)>, Option<(sql_types::Oid, &str)>, Option<&RowCall<'_>>, Option<&str>) -> error::Result<ScalarValue> + Send + Sync>,
    heap_bytes: usize,
    privileged: bool,
    denial: Option<Box<dyn Fn() -> error::Error + Send + Sync>>,
}

impl RowExpression {
    pub fn new(
        heap_bytes: usize,
        evaluate: impl Fn(&[ScalarValue], Option<&dyn Fn(String)>, Option<(sql_types::Oid, &str)>, Option<&RowCall<'_>>, Option<&str>) -> error::Result<ScalarValue>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        Self {
            owner: None,
            privileged: false,
            denial: None,
            heap_bytes: heap_bytes + size_of_val(&evaluate),
            evaluate: Box::new(evaluate),
        }
    }

    pub fn with_owner(mut self, owner: Option<&str>) -> Self {
        self.owner = owner.map(Into::into);
        self
    }

    /// The result needs privileges that the catalog can change without a new
    /// revision of the table. Do not keep it beyond the current snapshot.
    pub fn with_privileges(mut self, denial: Option<impl Fn() -> error::Error + Send + Sync + 'static>) -> Self {
        self.privileged = true;
        self.denial = denial.map(|error| Box::new(error) as _);
        self
    }

    pub fn privileged(&self) -> bool { self.privileged }

    pub fn authorize(&self) -> error::Result<()> {
        self.denial.as_ref().map_or(Ok(()), |error| Err(error()))
    }

    pub fn evaluate(&self, values: &[ScalarValue]) -> error::Result<ScalarValue> {
        self.evaluate_with_notice(values, None)
    }

    pub fn evaluate_as(&self, values: &[ScalarValue], notice: Option<&dyn Fn(String)>, actor: Option<&str>) -> error::Result<ScalarValue> {
        self.authorize()?;
        self.recompute(values, notice, actor)
    }

    /// Find where a stored row was placed while the expression was allowed.
    /// Otherwise DELETE could not remove the row or its index entries. Use
    /// the value only to locate them.
    pub fn recompute(&self, values: &[ScalarValue], notice: Option<&dyn Fn(String)>, actor: Option<&str>) -> error::Result<ScalarValue> {
        (self.evaluate)(values, notice, None, None, actor.or(self.owner.as_deref()))
    }

    pub fn evaluate_with_notice(
        &self,
        values: &[ScalarValue],
        notice: Option<&dyn Fn(String)>,
    ) -> error::Result<ScalarValue> {
        self.evaluate_for_relation(values, notice, None)
    }

    pub fn evaluate_for_relation(
        &self,
        values: &[ScalarValue],
        notice: Option<&dyn Fn(String)>,
        relation: Option<(sql_types::Oid, &str)>,
    ) -> error::Result<ScalarValue> {
        self.evaluate_with_calls(values, notice, relation, None)
    }

    pub fn evaluate_with_calls(
        &self,
        values: &[ScalarValue],
        notice: Option<&dyn Fn(String)>,
        relation: Option<(sql_types::Oid, &str)>,
        calls: Option<&RowCall<'_>>,
    ) -> error::Result<ScalarValue> {
        self.authorize()?;
        (self.evaluate)(values, notice, relation, calls, self.owner.as_deref())
    }

    pub fn heap_bytes(&self) -> usize {
        self.heap_bytes + self.owner.as_deref().map_or(0, str::len)
    }
}

/// An ALTER expression borrows the executing statement's evaluation
/// services. It must never outlive the plan or enter a cached descriptor.
pub type RowTransform<'a> = Box<dyn Fn(&[ScalarValue]) -> error::Result<ScalarValue> + 'a>;
