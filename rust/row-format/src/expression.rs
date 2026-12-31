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
/// The first argument names the role that maintains a stored value, if any.
pub type RowCall<'a> = dyn Fn(Option<&str>, sql_types::postgres::routines::SessionFunction, &[ScalarValue])
    -> error::Result<ScalarValue> + 'a;

/// What a statement lends to the index expressions it maintains. An index
/// without session routines can be computed from the default value.
#[derive(Clone, Copy, Default)]
pub struct RowContext<'a> {
    pub notice: Option<&'a dyn Fn(String)>,
    /// The table owner evaluates the expression when this is absent.
    pub actor: Option<&'a str>,
    pub calls: Option<&'a RowCall<'a>>,
}

/// An executable scalar bound to the column slots of one physical layout.
pub struct RowExpression {
    owner: Option<std::sync::Arc<str>>,
    evaluate:
        Box<dyn Fn(&[ScalarValue], Option<&dyn Fn(String)>, Option<(sql_types::Oid, &str)>, Option<&RowCall<'_>>, Option<&str>) -> error::Result<ScalarValue> + Send + Sync>,
    heap_bytes: usize,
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
            heap_bytes: heap_bytes + size_of_val(&evaluate),
            evaluate: Box::new(evaluate),
        }
    }

    pub fn with_owner(mut self, owner: Option<&str>) -> Self {
        self.owner = owner.map(Into::into);
        self
    }

    pub fn evaluate(&self, values: &[ScalarValue]) -> error::Result<ScalarValue> {
        self.evaluate_with_notice(values, None)
    }

    pub fn evaluate_in(&self, values: &[ScalarValue], context: RowContext<'_>) -> error::Result<ScalarValue> {
        (self.evaluate)(values, context.notice, None, context.calls, context.actor.or(self.owner.as_deref()))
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
        (self.evaluate)(values, notice, relation, calls, self.owner.as_deref())
    }

    pub fn heap_bytes(&self) -> usize {
        self.heap_bytes + self.owner.as_deref().map_or(0, str::len)
    }
}

/// An ALTER expression borrows the executing statement's evaluation
/// services. It must never outlive the plan or enter a cached descriptor.
pub type RowTransform<'a> = Box<dyn Fn(&[ScalarValue]) -> error::Result<ScalarValue> + 'a>;
