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

//! Flatten a projection of table-free scalar subqueries. A volatile
//! subquery must stay below its consumers so one row has one value.
use crate::{LogicalOperator, RowProbe, ScalarProbe};
use query::{Expr, SubqueryKind};

pub(super) fn pull_up(plan: &mut LogicalOperator<'_>) {
    let LogicalOperator::Project { input, columns, .. } = plan else {
        return;
    };
    let LogicalOperator::Inline {
        lateral: false,
        input: child,
        ..
    } = input.as_mut()
    else {
        return;
    };
    let LogicalOperator::Project {
        input: apply,
        columns: projected,
        ..
    } = child.as_mut()
    else {
        return;
    };
    let LogicalOperator::ScalarApply { outer, probes, .. } = apply.as_mut() else {
        return;
    };
    if !matches!(**outer, LogicalOperator::Inline { lateral: false, .. }) {
        return;
    }
    let mut targets = Vec::with_capacity(columns.len());
    let mut expanded = Vec::with_capacity(columns.len());
    for (id, column) in columns.iter().enumerate() {
        let Expr::Column(query::ColumnRef::Column(var)) = &column.expression else {
            return;
        };
        let query::ColumnIdentity::Output(ordinal) = var.identity else {
            return;
        };
        let Some(target) = projected.get(ordinal.0) else {
            return;
        };
        let mut expr = target.expression.clone();
        let Expr::Subquery {
            index,
            kind: SubqueryKind::Scalar,
            ..
        } = &mut expr
        else {
            return;
        };
        let Some((_, ScalarProbe::Rows(row))) = probes.iter().find(|(i, _)| i == index) else {
            return;
        };
        if !matches!(row.input, LogicalOperator::OneRow)
            || !row.children.is_empty()
            || row.target.expression.is_volatile()
            || row.target.expression.contains_set_returning_call()
            || row.target.expression.contains_aggregate()
            || row.predicates.iter().any(|p| !p.is_immutable())
            || !row.order.is_empty()
            || row.distinct
            || row.limit.count.is_some()
            || row.limit.offset != 0
        {
            return;
        }
        *index = id;
        targets.push(expr);
        expanded.push((
            id,
            ScalarProbe::Rows(Box::new(RowProbe {
            strategy:None,
                kind: row.kind,
                independent: row.independent,
                distinct: false,
                limit: row.limit,
                input: LogicalOperator::OneRow,
                predicates: row.predicates.clone(),
                children: vec![],
                target: row.target.clone(),
                order: vec![],
            })),
        ));
    }
    // Never drop an unreferenced probe (including its bound table handles).
    if projected.len() != 1 || probes.len() != 1 || targets.is_empty() {
        return;
    }
    for (column, expr) in columns.iter_mut().zip(targets) {
        column.expression = expr;
    }
    *probes = expanded;
    *input = std::mem::replace(apply, Box::new(LogicalOperator::OneRow));
}
