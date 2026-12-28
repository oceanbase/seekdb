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

use crate::{LogicalOperator, Statistics};
use query::Expr;

/// A non-null constant or a local NOT NULL column contributes exactly
/// one row. Don't discard computations, outer references, join-nullable
/// columns, DISTINCT inputs or ordering requirements.
pub(super) fn simplify_count<C: Statistics>(
    resolver: &C,
    node: &mut LogicalOperator<'_>,
    supported: &mut Option<bool>,
) -> Result<(), C::Error> {
    use sql_types::postgres::builtins::procedure as proc;

    let LogicalOperator::Aggregate { input, columns, .. } = node else {
        return Ok(());
    };
    let source = match input.as_ref() {
        LogicalOperator::Filter { input, .. } => input.as_ref(),
        source => source,
    };
    let plain = matches!(source, LogicalOperator::Scan { .. });
    for target in columns {
        let Expr::Aggregate(call) = &mut target.expression else {
            continue;
        };
        let Some(function) = &mut call.function else {
            continue;
        };
        if function.oid != proc::COUNT_ANY || call.distinct || !call.order.is_empty() {
            continue;
        }
        let [arg] = call.arguments.as_slice() else {
            continue;
        };
        if !matches!(
            arg,
            Expr::Literal(_)
                | Expr::Boolean(_)
                | Expr::SignedInteger { .. }
                | Expr::UnsignedInteger { .. }
        ) && !(plain && matches!(arg, Expr::Column(_)) && !arg.nullable())
        {
            continue;
        }
        if supported.is_none() {
            *supported = Some(resolver.count_star_equivalent()?);
        }
        if *supported == Some(true) {
            function.oid = proc::COUNT_STAR;
            call.arguments.clear();
        }
    }
    Ok(())
}
