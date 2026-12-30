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

/// The SQL compiler and its caller share a compiled program. Storage keeps
/// it opaque and never retains the executing statement or its allocations.
pub trait CheckContext {
    fn evaluate(
        &self,
        program: &dyn std::any::Any,
        row: &[ScalarValue],
        notice: Option<&dyn Fn(String)>,
        relation: Option<(sql_types::Oid, &str)>,
    ) -> error::Result<ScalarValue>;

    fn array_input(&self, base: sql_types::Oid, modifier: i32, value: ScalarValue)
        -> error::Result<ScalarValue>;
}

/// An executable scalar bound to the column slots of one physical layout.
pub struct RowExpression {
    owner: Option<std::sync::Arc<str>>,
    evaluate:
        Box<dyn Fn(&[ScalarValue], Option<&dyn Fn(String)>, Option<(sql_types::Oid, &str)>, Option<&dyn CheckContext>, Option<&str>) -> error::Result<ScalarValue> + Send + Sync>,
    heap_bytes: usize,
    independent: bool,
}

impl RowExpression {
    pub fn new(
        heap_bytes: usize,
        independent: bool,
        evaluate: impl Fn(&[ScalarValue], Option<&dyn Fn(String)>, Option<(sql_types::Oid, &str)>, Option<&dyn CheckContext>, Option<&str>) -> error::Result<ScalarValue>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        Self {
            owner: None,
            independent,
            heap_bytes: heap_bytes + size_of_val(&evaluate),
            evaluate: Box::new(evaluate),
        }
    }

    pub fn independent(&self) -> bool {
        self.independent
    }

    pub fn with_owner(mut self, owner: Option<&str>) -> Self {
        self.owner = owner.map(Into::into);
        self
    }

    pub fn evaluate(&self, values: &[ScalarValue]) -> error::Result<ScalarValue> {
        self.evaluate_with_notice(values, None)
    }

    pub fn evaluate_as(&self, values: &[ScalarValue], notice: Option<&dyn Fn(String)>, actor: Option<&str>) -> error::Result<ScalarValue> {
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
        self.evaluate_check(values, notice, relation, None)
    }

    pub fn evaluate_check(
        &self,
        values: &[ScalarValue],
        notice: Option<&dyn Fn(String)>,
        relation: Option<(sql_types::Oid, &str)>,
        context: Option<&dyn CheckContext>,
    ) -> error::Result<ScalarValue> {
        (self.evaluate)(values, notice, relation, context, self.owner.as_deref())
    }

    pub fn heap_bytes(&self) -> usize {
        self.heap_bytes + self.owner.as_deref().map_or(0, str::len)
    }
}

/// An ALTER expression borrows the executing statement's evaluation
/// services. It must never outlive the plan or enter a cached descriptor.
pub type RowTransform<'a> = Box<dyn Fn(&[ScalarValue]) -> error::Result<ScalarValue> + 'a>;
