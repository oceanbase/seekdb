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

use super::super::{functions::Calls, Access, ReadExecution};
use physical_expr::{ExpressionGroup, PhysicalExpr, PhysicalExprKind as Kind};
use physical_plan::Operator;
use sql_types::postgres::routines::SessionFunction;
use std::sync::Arc;

fn comparison(expr: &PhysicalExpr) -> Option<(&Arc<PhysicalExpr>, &Arc<PhysicalExpr>)> {
    match expr.kind() {
        Kind::NativeCompare(sql_types::postgres::Comparison::Eq, _, lhs, rhs) => Some((lhs, rhs)),
        Kind::Call {
            function,
            arguments,
            ..
        } if function.comparison() == Some(sql_types::postgres::Comparison::Eq) => {
            let [lhs, rhs] = arguments.as_ref() else {
                return None;
            };
            Some((lhs, rhs))
        }
        _ => None,
    }
}

fn parameter_cast(expr: &PhysicalExpr) -> bool {
    match expr.kind() {
        Kind::BinaryCast { input } => parameter_cast(input),
        Kind::SessionCall {
            function: SessionFunction::DomainInput(..) | SessionFunction::RecordInput(_),
            arguments,
            ..
        } => {
            matches!(arguments.as_slice(), [input] if matches!(input.kind(), Kind::Parameter { .. }))
        }
        _ => false,
    }
}

pub(in crate::session) fn initialize(
    execution: &mut ReadExecution,
    access: &Access<'_>,
    calls: &Calls<'_>,
) -> error::Result<()> {
    let (plan, params) = match execution {
        ReadExecution::Ordinary(plan, params) => (plan, params),
        // Generic reads never retain a plan that needs a transaction. Only
        // an execution-owned plan can embed the current argument values.
        ReadExecution::Prepared(plan, params, _) if plan.requires_transaction => {
            (Arc::get_mut(plan).ok_or_else(sql_error::invalid_row)?, params)
        }
        ReadExecution::Prepared(..) | ReadExecution::Point(..) => return Ok(()),
    };
    if params.is_empty() || !plan.requires_transaction {
        return Ok(());
    }
    let mut node = plan.root_mut();
    while let Operator::Projection { input, .. } = node {
        node = input;
    }
    let Operator::Filter { predicates, input } = node else {
        return Ok(());
    };
    let Operator::Scan { table, .. } = &**input else {
        return Ok(());
    };
    if table.is_virtual()
        || !predicates
            .iter()
            .any(|expr| comparison(expr).is_some_and(|(_, rhs)| parameter_cast(rhs)))
    {
        return Ok(());
    }
    let relation = access.resolve(table)?;
    for index in relation.indexes().iter().filter(|idx| !idx.partial) {
        let key = relation.index_target(index.oid)?;
        let mut matches = Vec::new();
        for part in &key.parts {
            let row_store::KeyPart::Column(slot, _) = part else {
                break;
            };
            let Some(i) = predicates.iter().position(|expr| {
                comparison(expr).is_some_and(|(lhs, rhs)| {
                    lhs.input_slot() == Some(physical_expr::InputSlot(*slot)) && parameter_cast(rhs)
                })
            }) else {
                break;
            };
            matches.push(i);
        }
        if matches.len() < 2 {
            continue;
        }
        return calls.evaluate(|eval| {
            let mut expressions = std::mem::take(predicates).into_expressions();
            for i in matches {
                let expr = &expressions[i];
                let kind = expr.try_map_children(|arg| -> error::Result<_> {
                    if !parameter_cast(&arg) {
                        return Ok(arg);
                    }
                    let value = arg.evaluate_without_row(params, eval)?;
                    Ok(PhysicalExpr::constant(value, arg.result_type().clone()))
                })?;
                expressions[i] = PhysicalExpr::try_new(kind, expr.result_type().clone())?;
            }
            *predicates = ExpressionGroup::predicates(expressions);
            Ok(())
        });
    }
    Ok(())
}
