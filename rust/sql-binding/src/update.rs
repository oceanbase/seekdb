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

use sql_parser::{Node, NodeKind};

use crate::namespace::bind_column;
use crate::tail::{BoundTail, TailInput, TailScope};
use crate::{
    BindError, BoundRelation, CatalogSnapshot, ColumnRef, ColumnScope, Conditions, Expression,
    Namespace, OperandInput, ParameterFacts, Predicate, QueryContext, ValueRef, bind_write_target,
    ordinary_column_path,
};

pub struct BoundUpdate<'sql, E> {
    pub relation: BoundRelation<'sql>,
    pub assignments: Vec<BoundAssignment>,
    /// Conditions are consumed after checking assignments and write constraints.
    pub filter: Result<Option<Vec<Predicate>>, BindError<E>>,
    /// Ordering and limits are applied after resolving the WHERE condition.
    pub tail: Result<Option<BoundTail>, BindError<E>>,
}

pub struct BoundAssignment {
    pub target: ColumnRef,
    pub value: AssignmentValue,
}

impl BoundAssignment {
    pub fn rejects_generated_write(&self) -> bool {
        self.target.generated && !matches!(self.value, AssignmentValue::Default)
    }
}

pub enum AssignmentValue {
    Default,
    Scalar(Expression),
}

pub(crate) struct AssignmentInput<'sql> {
    target: &'sql [Node],
    pub(crate) value: Option<OperandInput<'sql>>,
}

impl<'sql> AssignmentInput<'sql> {
    pub(crate) fn read(
        target: &'sql Node,
        value: &'sql Node,
        context: QueryContext<'_>,
    ) -> Option<Self> {
        Some(Self {
            target: ordinary_column_path(target)?,
            value: if value.kind() == NodeKind::Default {
                None
            } else {
                Some(OperandInput::read(value, context)?)
            },
        })
    }

    pub(crate) fn bind<C: CatalogSnapshot + ParameterFacts>(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: QueryContext<'_>,
        catalog: &C,
    ) -> Result<Option<BoundAssignment>, BindError<C::Error>> {
        let ValueRef::Column(target) =
            bind_column(self.target, scope, context, ColumnScope::FieldList)?
        else {
            return Ok(None);
        };
        let value = if let Some(value) = &self.value {
            let Some(expression) = value.bind(scope, context, ColumnScope::FieldList, catalog)?
            else {
                return Ok(None);
            };
            AssignmentValue::Scalar(expression)
        } else {
            AssignmentValue::Default
        };
        Ok(Some(BoundAssignment { target, value }))
    }
}

pub(crate) fn bind_update<'sql, C: CatalogSnapshot + ParameterFacts>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: QueryContext<'sql>,
    catalog: &C,
) -> Result<Option<BoundUpdate<'sql, C::Error>>, BindError<C::Error>> {
    let Some(update) = syntax.simple_update() else {
        return Ok(None);
    };
    let Some(inputs) = update
        .assignments()
        .map(|(target, value)| AssignmentInput::read(target, value, context))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let Some(target) = bind_write_target(update.target, original_sql, context, catalog)? else {
        return Ok(None);
    };
    if target.has_triggers {
        return Ok(None);
    }
    let scope = Namespace::from_tables(std::slice::from_ref(&target));
    let mut assignments = Vec::with_capacity(inputs.len());
    for input in inputs {
        let Some(assignment) = input.bind(&scope, context, catalog)? else {
            return Ok(None);
        };
        assignments.push(assignment);
    }
    let filter = match Conditions::read(update.filter(), context) {
        Some(filter) => filter.bind(&scope, context, ColumnScope::Where, catalog),
        None => Ok(None),
    };
    let tail = match TailInput::read(update.order(), update.limit(), context, TailScope::Write) {
        Some(tail) => tail.bind(&scope, context, catalog),
        None => Ok(None),
    };
    Ok(Some(BoundUpdate {
        relation: target.relation,
        assignments,
        filter,
        tail,
    }))
}
