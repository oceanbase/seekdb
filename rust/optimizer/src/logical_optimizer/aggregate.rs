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

use super::scopes::Catalog;
use sql_types::Oid;
use crate::{LogicalOperator, Statistics};
use query::Expr;

/// A non-null constant or a local NOT NULL column contributes exactly
/// one row. Don't discard computations, outer references, join-nullable
/// columns or ordering requirements. COUNT ignores NULLs, so even a
/// nullable unique key needs no per-aggregate duplicate elimination.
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
    for target in columns {
        let Expr::Aggregate(call) = &mut target.expression else {
            continue;
        };
        let Some(function) = &mut call.function else {
            continue;
        };
        if function.oid != proc::COUNT_ANY || call.ordered_alias.is_some() || !call.order.is_empty() {
            continue;
        }
        let [arg] = call.arguments.as_slice() else {
            continue;
        };
        if call.distinct {
            let (LogicalOperator::Scan { table, .. }, Expr::Column(query::ColumnRef::Column(v))) =
                (source, arg) else { continue };
            let Some(id) = v.catalog_id() else { continue };
            if v.relation.0 != 0 || table.sampling.is_some() || table.snapshot.is_some()
                || !matches!(v.column_type.sql_type.builtin(), Some(Oid::INT2 | Oid::INT4 | Oid::INT8))
                || !resolver.strict_join_key(table, id.0)?
            {
                continue;
            }
            call.distinct = false;
        }
        match (source, arg) {
            (_, Expr::Literal(_) | Expr::Boolean(_) | Expr::SignedInteger { .. }
                | Expr::UnsignedInteger { .. }) => {}
            (LogicalOperator::Scan { table, .. }, Expr::Column(query::ColumnRef::Column(var)))
                if !arg.nullable() && var.relation.0 == 0 => {
                let Some(id) = var.catalog_id() else { continue };
                if !resolver.scan_metadata(table)?.columns.iter()
                    .any(|column| column.id == id.0 && column.not_null_for_read)
                {
                    continue;
                }
            }
            _ => continue,
        }
        if supported.is_none() {
            *supported = Some(resolver.scope_catalog().count_star_equivalent()?);
        }
        if *supported == Some(true) {
            function.oid = proc::COUNT_STAR;
            call.arguments.clear();
        }
    }
    Ok(())
}

// Without GROUP BY, HAVING tests one implicit group even for empty input.
// Only plain table sources can be discarded. Keep subplans, CTE readers,
// outer bindings and locks in their own scope.
pub(super) fn prune_source<'sql>(
    node: &mut LogicalOperator<'sql>,
    unused: &mut Vec<crate::ScanBinding<'sql>>,
) {
    use crate::logical_plan::needs_row;
    use LogicalOperator::*;
    fn plain(node: &LogicalOperator<'_>) -> bool {
        match node {
            Scan { lock: None, .. } | OneRow | Sample { .. } => true,
            Filter { input, .. } => plain(input),
            Join {
                lock: None,
                left,
                right,
                on_probes,
                ..
            } => on_probes.is_empty() && plain(left) && plain(right),
            _ => false,
        }
    }
    fn discard<'sql>(node: LogicalOperator<'sql>, unused: &mut Vec<crate::ScanBinding<'sql>>) {
        match node {
            Scan { table, .. } | Sample { table, .. } => unused.push(table),
            Filter { input, .. } => discard(*input, unused),
            Join { left, right, .. } => {
                discard(*left, unused);
                discard(*right, unused);
            }
            OneRow => {}
            _ => unreachable!("checked the complete source before pruning"),
        }
    }
    let Aggregate {
        implicit_group: true,
        order_uses_input: false,
        input,
        columns,
        having,
        ..
    } = node
    else {
        return;
    };
    if !having.is_empty()
        && !columns.iter().any(|item| needs_row(&item.expression))
        && !having
            .iter()
            .any(|predicate| predicate.any_child(needs_row))
        && plain(input)
    {
        discard(std::mem::replace(input.as_mut(), OneRow), unused);
    }
}
