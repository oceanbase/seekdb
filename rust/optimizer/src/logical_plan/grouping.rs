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

//! Grouping transformations on already checked queries.

use query::{ColumnRef, Expr, Query, RangeTableEntry, RelationRef, SortKey};

// Repeated references to a grouping key share its probe after binding.
// Keep every child through authorization, then release the unused ranges and
// compact the query-local probe IDs before planning the remaining children.
pub(super) fn prune_subqueries<'sql>(query: &mut Query<'sql>, unused: &mut Vec<RelationRef<'sql>>) {
    let Some(grouping) = &query.grouping else { return };
    if query.subqueries.len() < 2 || query.set.is_some() || !grouping.keys.iter().any(|key| {
        let expr = match &key.expression {
            Expr::OutputRef { index, .. } => query.projection.get(index.0).map(|item| &item.expression),
            expression => Some(expression),
        };
        matches!(expr, Some(Expr::Subquery { kind: query::SubqueryKind::Scalar, .. }))
    }) {
        return;
    }

    fn visit(expression: &mut Expr, f: &mut impl FnMut(&mut usize)) {
        match expression {
            Expr::Subquery { index, .. } => f(index),
            _ => expression.for_each_child_mut(|child| visit(child, f)),
        }
    }
    fn slots(query: &mut Query<'_>, mut f: impl FnMut(&mut usize)) {
        let mut root = |expr: &mut Expr| visit(expr, &mut f);
        for item in &mut query.projection { root(&mut item.expression); }
        for key in query.order.iter_mut().chain(query.grouping.iter_mut().flat_map(|g| &mut g.keys)) {
            root(&mut key.expression);
        }
        for predicate in query.filter.iter_mut().chain(&mut query.having) {
            predicate.for_each_child_mut(&mut root);
        }
        for (_, source) in &mut query.sources.nodes {
            if let query::Source::Join { conditions, .. } = source {
                for predicate in conditions { predicate.for_each_child_mut(&mut root); }
            }
        }
        for source in &mut query.relations {
            match source {
                RangeTableEntry::Generator { argument, .. } => root(argument),
                RangeTableEntry::Values { cells, .. } => cells.iter_mut().for_each(&mut root),
                RangeTableEntry::JsonTable(table) => root(&mut table.document),
                RangeTableEntry::Table(table) | RangeTableEntry::View { table, .. } => {
                    if let Some(snapshot) = &mut table.snapshot { root(snapshot); }
                    if let Some(query::SampleClause::Table { percent, seed, .. }) = &mut table.sampling {
                        root(percent);
                        if let Some(seed) = seed { root(seed); }
                    }
                }
                RangeTableEntry::Derived { snapshot, .. } => snapshot.iter_mut().for_each(|expr| root(expr)),
                _ => {}
            }
        }
        if let Some(limit) = &mut query.limit {
            for bound in limit.count.iter_mut().chain(&mut limit.offset) {
                root(&mut bound.expression);
            }
        }
    }
    let mut ids = vec![None; query.subqueries.len()];
    let mut valid = true;
    slots(query, |index| match ids.get_mut(*index) {
        Some(slot) => *slot = Some(0),
        None => valid = false,
    });
    if !valid || ids.iter().all(Option::is_some) { return; }
    for (slot, child) in ids.iter_mut().zip(std::mem::take(&mut query.subqueries)) {
        if slot.is_some() {
            *slot = Some(query.subqueries.len());
            query.subqueries.push(child);
        } else {
            super::cte::collect_unused(child, unused);
        }
    }
    slots(query, |index| {
        if let Some(Some(new)) = ids.get(*index) { *index = *new; }
    });
}

// A HAVING clause with no grouping keys or aggregate inputs represents
// a single candidate row, even when WHERE would produce no source rows.
fn independent_having(query: &Query<'_>) -> bool {
    fn needs_row(expr: &Expr) -> bool {
        matches!(
            expr,
            Expr::Column(_) | Expr::Aggregate(_) | Expr::Window(_) | Expr::Subquery { .. }
        ) || expr.any_child(needs_row)
    }
    !query.having.is_empty()
        && query.grouping.is_none()
        && query.subqueries.is_empty()
        && query.common_tables.is_empty()
        && query.lock.is_none()
        && !query
            .projection
            .iter()
            .any(|item| needs_row(&item.expression))
        && !query.order.iter().any(|item| needs_row(&item.expression))
        && !query
            .having
            .iter()
            .any(|predicate| predicate.any_child(needs_row))
}

pub(super) fn prune_source<'sql>(query: &mut Query<'sql>, unused: &mut Vec<RelationRef<'sql>>) {
    if !independent_having(query)
        || query.set.is_some()
        || !query
            .relations
            .iter()
            .all(|rel| matches!(rel, RangeTableEntry::Table(_)))
    {
        return;
    }
    for relation in query.relations.drain(..) {
        if let RangeTableEntry::Table(table) = relation {
            unused.push(table);
        }
    }
    query.sources.nodes.clear();
    query.sources.roots.clear();
    query.filter.clear();
}

// A dependent value is constant within a group. Carry it through the
// existing group-key slots after binding and view dependency collection,
// without changing the original key numbers used by GROUPING().
pub(super) fn add_dependent_keys(query: &mut Query<'_>) {
    let Some(group) = &mut query.grouping else {
        return;
    };
    if group.dependencies.is_empty() {
        return;
    }
    let keys = group
        .keys
        .iter()
        .map(|key| match &key.expression {
            Expr::OutputRef { index, .. } => &query.projection[index.0].expression,
            key => key,
        })
        .collect::<Vec<_>>();
    let mut extra = Vec::new();
    let mut collect = |expr: &Expr| {
        let Ok(()) = expr.try_for_each_ungrouped(&keys, &mut |var| {
            if group.dependencies.iter().any(|(id, _)| *id == var.relation) {
                let column = Expr::Column(ColumnRef::Column(var.clone()));
                if !extra.contains(&column) {
                    extra.push(column);
                }
            }
            Ok::<_, std::convert::Infallible>(())
        });
    };
    for item in &query.projection {
        collect(&item.expression);
    }
    for key in &query.order {
        collect(&key.expression);
    }
    for predicate in &query.having {
        predicate.for_each_child(&mut collect);
    }
    for expression in extra {
        for set in &mut group.sets {
            set.push(group.keys.len());
        }
        group.keys.push(SortKey {
            comparison: sql_types::query::SortComparison::Default,
            expression,
            descending: false,
            nulls_first: false,
        });
    }
}

/// HAVING sees a synthetic NULL for a column omitted by a grouping set.
/// Move a conjunct before aggregation only when all sets include its key.
/// Check the whole block while hidden ORDER BY aggregates are still visible.
pub(super) fn push_common_keys(query: &mut Query<'_>) {
    use query::Predicate;
    use sql_types::postgres::builtins::procedure;
    let Some(group) = &query.grouping else { return };
    if query.having.is_empty() || !query.filter.is_empty()
        || group.sets.is_empty() || group.sets.iter().any(Vec::is_empty)
    {
        return;
    }
    let column = |expr: &Expr| matches!(expr, Expr::Column(ColumnRef::Column(var))
        if var.column_type.sql_type.is_signed_integer() && var.catalog_id().is_some());
    // A discarded group must not suppress evaluation of a volatile or
    // throwing aggregate argument, transition or residual predicate.
    let safe = |expr: &Expr| match expr {
        Expr::SignedInteger { .. } => true,
        Expr::Aggregate(call) => call.filter.is_none() && call.order.is_empty()
            && !call.distinct && call.arguments.iter().all(column)
            && call.function.is_none_or(|f| matches!(f.oid, procedure::COUNT_STAR | procedure::COUNT_ANY)),
        _ => column(expr),
    };
    if !query.projection.iter().all(|target| safe(&target.expression))
        || !query.order.iter().all(|key| matches!(key.expression, Expr::OutputRef { .. }) || safe(&key.expression))
        || !query.having.iter().all(|test| test.is_immutable() && !test.any_child(|arg| !safe(arg))
            && match test {
                Predicate::Compare { operator, .. } => crate::access::key_comparison(*operator).is_some(),
                Predicate::NullTest { row_width: None, .. } => true,
                _ => false,
            })
    {
        return;
    }
    let mut keys = Vec::with_capacity(group.keys.len());
    for key in &group.keys {
        let expression = match &key.expression {
            Expr::OutputRef { index, .. } => &query.projection[index.0].expression,
            e => e,
        };
        if !column(expression) { return; }
        keys.push(expression);
    }
    query.filter.extend(query.having.extract_if(.., |test| {
        let key = match &*test {
            Predicate::Compare { left, right: Expr::SignedInteger { .. }, .. } => left,
            Predicate::Compare { left: Expr::SignedInteger { .. }, right, .. } => right,
            Predicate::NullTest { operand, .. } => operand,
            _ => return false,
        };
        // Equal expressions at distinct ordinals can be omitted separately.
        // Only move a test if every occurrence is present in every set.
        let mut matches = keys.iter().enumerate().filter(|(_, expr)| **expr == key).peekable();
        matches.peek().is_some() && matches.all(|(index, _)| {
            group.sets.iter().all(|set| set.contains(&index))
        })
    }));
}
