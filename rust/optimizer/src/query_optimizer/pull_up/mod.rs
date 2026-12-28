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

//! Transform related query blocks while range and output identities are in scope.

use query::{Expr, Predicate, Query, RangeTableEntry};

mod exists;
mod lateral;
mod derived;
mod product;

/// An inline view retains its physical output width. Do not evaluate an
/// invalidated attribute just to fill a slot the consumer never reads.
fn discard_unused_attributes(block: &mut Query<'_>) {
    use query::{ColumnIdentity, ColumnRef};
    let stale = |e: &Expr| matches!(e, Expr::Column(ColumnRef::Column(v))
        if matches!(v.identity, ColumnIdentity::Stale { .. }));
    if !block.relations.iter().any(|r| matches!(r, RangeTableEntry::View { query, .. }
        if query.projection.iter().any(|c| stale(&c.expression)))) { return; }
    let mut needed = std::collections::BTreeSet::new();
    if block.visit_selected_columns(|_, oid, id| {
        if let Some(i) = id { needed.insert((oid, i)); }
        false
    }) { return; }
    for entry in &mut block.relations {
        let RangeTableEntry::View { table, query } = entry else { continue };
        if !query.order.is_empty() || query.grouping.is_some() || query.options.distinct { continue; }
        for (i, target) in query.projection.iter_mut().enumerate() {
            if stale(&target.expression) && !needed.contains(&(table.id, i as u64 + 1)) {
                let Some(ty) = target.sql_type.clone() else { continue };
                target.expression = Expr::Call {
                    function: query::Function::Cast, sql: None, operands: Box::new([Expr::Null]),
                    return_type: ty, nullable: true,
                };
            }
        }
    }
}

pub(super) fn rewrite(block: &mut Query<'_>) {
    discard_unused_attributes(block);
    for child in block.block_mut().nested_queries() {
        rewrite(child);
    }
    for relation in &mut block.relations {
        if let RangeTableEntry::Derived { query, .. } | RangeTableEntry::View { query, .. } = relation {
            rewrite(query);
        }
    }
    exists::lift(block);
    lateral::pull_up(block);
    derived::push_filters(block);
    product::lift(block);
    // Simple integer equalities supply fixed grouping keys. As in the
    // planner's equivalence-class pass, append these implied restrictions
    // after the ordinary filters. Never move a call with observable effects.
    if block.options.distinct && block.filter.len() > 1 && block.filter.iter().all(|p| {
        let Predicate::Compare { left, right, operator, .. } = p else { return false };
        operator.operation().is_some() && [left, right].iter().all(|e|
            matches!(e, Expr::Column(_) | Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. })
                && e.sql_type().is_some_and(|t| t.is_signed_integer()))
    }) {
        block.filter.sort_by_key(|p| matches!(p, Predicate::Compare { operator, .. }
            if operator.operation() == Some(query::Comparison::Eq)));
    }
}
