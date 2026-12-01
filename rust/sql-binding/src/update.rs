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
    bind_relations, ordinary_column_path, BindError, BoundTable, CatalogSnapshot, ColumnRef,
    ColumnScope, Conditions, Expression, Namespace, OperandInput, ParameterFacts, Predicate,
    QueryContext, ValueRef,
};

pub struct BoundUpdate<'sql, E> {
    pub relation: BoundTable<'sql>,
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

pub(crate) fn bind_update<'sql, C: CatalogSnapshot + ParameterFacts>(
    syntax: &'sql Node,
    context: QueryContext<'_>,
    catalog: &mut C,
) -> Result<Option<BoundUpdate<'sql, C::Error>>, BindError<C::Error>> {
    let Some(update) = syntax.simple_update() else {
        return Ok(None);
    };
    let Some(inputs) = update
        .assignments()
        .map(|(target, value)| {
            Some((
                ordinary_column_path(target)?,
                if value.kind() == NodeKind::Default {
                    None
                } else {
                    Some(OperandInput::read(value, context)?)
                },
            ))
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let Some(mut tables) = bind_relations([update.target], context, catalog)? else {
        return Ok(None);
    };
    if tables[0].has_triggers {
        return Ok(None);
    }
    let scope = Namespace::from_tables(&tables);
    let mut assignments = Vec::with_capacity(inputs.len());
    for (target, value) in inputs {
        let ValueRef::Column(target) =
            bind_column(target, &scope, context, ColumnScope::FieldList)?
        else {
            unreachable!("single named update table");
        };
        let value = if let Some(value) = value {
            let Some(expression) = value.bind(&scope, context, ColumnScope::FieldList, catalog)?
            else {
                return Ok(None);
            };
            AssignmentValue::Scalar(expression)
        } else {
            AssignmentValue::Default
        };
        assignments.push(BoundAssignment { target, value });
    }
    let filter = match Conditions::read(update.filter(), context) {
        Some(filter) => filter.bind(&scope, context, ColumnScope::Where, catalog),
        None => Ok(None),
    };
    let tail = match TailInput::read(update.order(), update.limit(), context, TailScope::Write) {
        Some(tail) => tail.bind(&scope, context, catalog),
        None => Ok(None),
    };
    let relation = tables.pop().expect("one update table").into_write_target();
    Ok(Some(BoundUpdate {
        relation,
        assignments,
        filter,
        tail,
    }))
}
