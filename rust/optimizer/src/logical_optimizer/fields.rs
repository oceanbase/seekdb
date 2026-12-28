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

use query::Expr;

// A column of a null-extended base tuple is itself null-extended. Project
// the column directly before the whole-row presence marker is introduced.
// Do not discard other fields of arbitrary ROW expressions.
fn selected_field(expr: &Expr) -> Option<Expr> {
    use query::{ColumnRef, Function};
    let inlined;
    let field = if let Expr::Call {
        sql: Some(def),
        operands,
        ..
    } = expr
    {
        if def.language.is_procedural()
            || !matches!(
                operands.as_ref(),
                [Expr::Call {
                    function: Function::WholeRow(_, 0),
                    ..
                }]
            )
        {
            return None;
        }
        inlined = def.inline(operands)?;
        &inlined
    } else {
        expr
    };
    let Expr::Call {
        function: Function::Field(slot),
        operands,
        return_type,
        ..
    } = field
    else {
        return None;
    };
    let [Expr::Call {
        function: Function::WholeRow(id, 0),
        operands: columns,
        ..
    }] = operands.as_ref()
    else {
        return None;
    };
    let value = columns.get(*slot)?;
    if !columns
        .iter()
        .all(|v| matches!(v, Expr::Column(ColumnRef::Column(c)) if c.relation == *id))
        || value.try_return_type()? != return_type
        || expr.try_return_type()? != return_type
    {
        return None;
    }
    Some(value.clone())
}

pub(super) fn project(expr: &mut Expr) {
    if let Some(column) = selected_field(expr) {
        *expr = column;
    } else {
        expr.for_each_child_mut(project);
    }
}

// In a single range there is no outer-join presence guard. Projecting
// a field can wait for the operator rule and keep the initial tree intact.
pub(super) fn project_inputs(node: &mut crate::LogicalOperator<'_>) {
    use crate::LogicalOperator::*;
    match node {
        Project { columns, .. } | Window { columns, .. } | Aggregate { columns, .. } => {
            for item in columns {
                project(&mut item.expression);
            }
        }
        _ => {}
    }
    match node {
        Filter { predicates, .. } => {
            for filter in predicates {
                filter.for_each_child_mut(project);
            }
        }
        Aggregate { keys, having, .. } => {
            for key in keys {
                project(&mut key.expression);
            }
            for predicate in having {
                predicate.for_each_child_mut(project);
            }
        }
        Order { keys, .. } => {
            for key in keys {
                project(&mut key.expression);
            }
        }
        _ => {}
    }
}
