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

//! An aggregate belongs to the nearest level supplying any of its inputs,
//! including FILTER and correlated references inside scalar arguments.
use query::{ColumnScope, Expr, Query, RangeTableEntry, SubqueryKind};

// Removing the intervening SELECT must not change how many rows the scalar
// subquery returns or discard any expression with observable effects.
fn singleton(block: &Query<'_>) -> bool {
    if block.projection.len() != 1
        // Grouping a single row by its columns still returns one row.
        // Expressions may have effects, and sets may produce multiple rows.
        || block.grouping.as_ref().is_some_and(|group| {
            group.rollup || !group.sets.is_empty()
                || group.keys.iter().any(|key| !matches!(key.expression, Expr::Column(_)))
        })
        || !block.having.is_empty()
        || !block.filter.is_empty()
        || !block.order.is_empty()
        || block.limit.is_some()
        || block.set.is_some()
        || !block.common_tables.is_empty()
        || block.lock.is_some()
    {
        return false;
    }
    let literal = |e: &Expr| {
        matches!(
            e,
            Expr::Null
                | Expr::Boolean(_)
                | Expr::SignedInteger { .. }
                | Expr::UnsignedInteger { .. }
                | Expr::Literal(_)
        )
    };
    match block.relations.as_slice() {
        [] => true,
        [RangeTableEntry::Values {
            column_types,
            cells,
            ..
        }] => column_types.len() == cells.len() && cells.iter().all(literal),
        [RangeTableEntry::Derived {
            query,
            lateral: false,
            ..
        }] if query.limit.is_none()
            && query.filter.is_empty()
            && query.having.is_empty()
            && query.order.is_empty()
            && query.grouping.is_none()
            && query.common_tables.is_empty()
            && query.subqueries.is_empty()
            && query.relations.is_empty() =>
        {
            match query.set.as_deref().map(|set| &set.input) {
                Some(query::SetInput::Values { rows, .. }) => {
                    rows.len() == query.projection.len() && rows.iter().all(literal)
                }
                None => query.projection.iter().all(|t| literal(&t.expression)),
                _ => false,
            }
        }
        _ => false,
    }
}

#[derive(Default)]
struct References {
    parent: bool,
    local: bool,
}

impl References {
    fn inspect(&mut self, expr: &Expr, depth: usize) {
        match expr {
            Expr::Column(_) if depth == 0 => self.local = true,
            Expr::OuterColumn { levels, .. } => {
                self.local |= *levels == depth;
                self.parent |= *levels == depth + 1;
            }
            Expr::OuterOutput { .. }
            | Expr::OutputRef { .. }
            | Expr::Window(_)
            | Expr::Call {
                function: query::Function::WholeRow(..),
                ..
            } => self.local = true,
            _ => expr.for_each_child(|child| self.inspect(child, depth)),
        }
    }
}

fn adjust(expr: &mut Expr, depth: usize, base: usize) {
    match expr {
        Expr::OuterColumn { levels, value } if *levels > depth => {
            *levels -= 1;
            if *levels == 0 {
                *expr = Expr::Column(value.clone());
            }
        }
        Expr::Subquery { index, .. } if depth == 0 => *index += base,
        _ => expr.for_each_child_mut(|child| adjust(child, depth, base)),
    }
}

pub(super) fn promote(expr: Expr, children: &mut Vec<Query<'_>>) -> Expr {
    let Expr::Subquery {
        index,
        kind: SubqueryKind::Scalar,
        ..
    } = &expr
    else {
        return expr;
    };
    let base = *index;
    if base + 1 != children.len() {
        return expr;
    }
    let Some(block) = children.last() else {
        return expr;
    };
    if !singleton(block) || !matches!(block.projection[0].expression, Expr::Aggregate(_)) {
        return expr;
    }
    let mut refs = References::default();
    refs.inspect(&block.projection[0].expression, 0);
    // A scalar argument's own table columns are local to that argument.
    // Only its references across the intermediate scope count here.
    for probe in &block.subqueries {
        if !matches!(probe.relations.as_slice(), [] | [RangeTableEntry::Table(_)])
            || !probe.subqueries.is_empty()
            || !probe.common_tables.is_empty()
            || probe.grouping.is_some()
            || !probe.having.is_empty()
            || !probe.order.is_empty()
            || probe.limit.is_some()
            || probe.set.is_some()
            || probe.lock.is_some()
        {
            return expr;
        }
        for item in &probe.projection {
            refs.inspect(&item.expression, 1);
        }
        for p in &probe.filter {
            p.for_each_child(|e| refs.inspect(e, 1));
        }
    }
    // A GROUPING call may cross several singleton SELECTs. Leave any
    // remaining outer references intact until it reaches its owner.
    let target = &block.projection[0].expression;
    let outer_grouping = matches!(target, Expr::Aggregate(a) if a.function.is_none())
        && target.references_outer();
    if refs.local || (!refs.parent && !outer_grouping) {
        return expr;
    }
    let mut block = children.pop().unwrap();
    let mut result = block.projection.pop().unwrap().expression;
    adjust(&mut result, 0, base);
    for probe in &mut block.subqueries {
        for item in &mut probe.projection {
            adjust(&mut item.expression, 1, base);
        }
        for p in &mut probe.filter {
            p.for_each_child_mut(|e| adjust(e, 1, base));
        }
    }
    children.extend(block.subqueries);
    result
}

// Only the target reads the completed parent group. Keep filters and
// constant paging bounds on the inner scan so they still determine how
// many rows reach the scalar subquery's cardinality check.
fn local_scan(block: &Query<'_>) -> bool {
    block.grouping.is_none() && block.having.is_empty() && block.set.is_none()
        && block.order.is_empty() && block.subqueries.is_empty() && block.common_tables.is_empty()
        && !block.locks_rows() && !block.options.distinct && block.named_window_columns.is_empty()
        && !block.filter.iter().any(|predicate| predicate.any_child(Expr::references_outer))
        && block.limit.as_ref().is_none_or(|limit| {
            !limit.with_ties && limit.count.iter().chain(&limit.offset).all(|bound| {
                matches!(bound.expression, Expr::SignedInteger { value: 0.., .. } | Expr::UnsignedInteger { .. })
            })
        })
}

/// Pass the aggregate down as a parameter computed by the enclosing group.
pub(super) fn grouped_parameter(targets: &[query::TargetEntry<'_>], children: &[Query<'_>]) -> bool {
    let ([target], [child]) = (targets, children) else { return false };
    let [output] = child.projection.as_slice() else { return false };
    let supported_source = match child.relations.as_slice() {
        [RangeTableEntry::Table(_)] => true,
        [RangeTableEntry::Derived { query, lateral: false, snapshot: None, hybrid_search: false, .. }] => {
            matches!(query.relations.as_slice(), [RangeTableEntry::Table(table)] if table.sampling.is_none())
                && local_scan(query)
                && query.projection.iter().all(|item| matches!(item.expression, Expr::Column(_)))
        }
        _ => false,
    };
    matches!(target.expression, Expr::Subquery { index: 0, kind: SubqueryKind::Scalar, .. })
        && supported_source && local_scan(child)
        && matches!(output.expression, Expr::Aggregate(_)) && output.expression.references_outer()
        && !output.expression.references_local_input() && !output.expression.references_beyond(1)
}

// If the scalar SELECT can emit multiple rows or has clauses we cannot
// relocate, evaluating a parent aggregate once per inner scan is incorrect.
pub(super) fn unresolved(block: &Query<'_>) -> bool {
    fn external(expr: &Expr) -> bool {
        match expr {
            // GROUPING over an enclosing block's keys can be supplied by
            // its completed group without removing the scalar scan.
            Expr::Aggregate(a) => a.function.is_some()
                && expr.references_outer() && !expr.references_local_input(),
            _ => expr.any_child(external),
        }
    }
    block.projection.iter().any(|target| external(&target.expression))
        || block.subqueries.iter().any(unresolved)
}

/// A scalar argument's own Vars do not establish the aggregate's level.
/// WITH references are counted separately: their binder indexes advance
/// only when a SELECT introduces another nonempty WITH list.
#[derive(Default)]
struct ArgumentScope {
    level: Option<usize>,
    cte: Option<(usize, String)>,
}

impl ArgumentScope {
    fn inspect(&mut self, e: &Expr, children: &[Query<'_>], depth: usize, scopes: usize) {
        let level = match e {
            Expr::Column(_) if depth == 0 => Some(0),
            Expr::OuterColumn { levels, .. } | Expr::OuterOutput { levels, .. } =>
                levels.checked_sub(depth),
            Expr::Subquery { index, .. } => {
                let Some(child) = children.get(*index) else { return };
                let scopes = scopes + usize::from(!child.common_tables.is_empty());
                for entry in &child.relations {
                    if let RangeTableEntry::CommonTable { reference, .. } = entry {
                        if let Some(distance) = reference.levels.checked_sub(scopes) {
                            if self.cte.as_ref().is_none_or(|(prior, _)| *prior > distance) {
                                self.cte = Some((distance, String::from_utf8_lossy(entry.visible_name()).into_owned()));
                            }
                        }
                    }
                }
                let mut visit = |expr: &Expr| self.inspect(expr, &child.subqueries, depth + 1, scopes);
                for item in &child.projection { visit(&item.expression); }
                for predicate in child.filter.iter().chain(&child.having) { predicate.for_each_child(&mut visit); }
                for key in &child.order { visit(&key.expression); }
                None
            }
            _ => {
                e.for_each_child(|child| self.inspect(child, children, depth, scopes));
                None
            }
        };
        if let Some(level) = level { self.level = Some(level.min(self.level.unwrap_or(level))); }
    }

    fn check(self, mut frame: crate::namespace::QueryScope<'_, '_>, offset: Option<usize>) -> error::Result<()> {
        let (Some(level), Some((distance, name))) = (self.level, self.cte) else { return Ok(()) };
        let initial = frame.ctes.map_or(0, |c| c.definition_depth());
        for _ in 0..level {
            let Some(parent) = frame.parent.and_then(|p| p.namespace.query) else { return Ok(()) };
            frame = parent;
        }
        let owner = frame.ctes.map_or(0, |c| c.definition_depth());
        if distance < initial.saturating_sub(owner) {
            let mut report = sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                "outer-level aggregate cannot use a nested CTE");
            report.detail = Some(format!(r#"CTE "{name}" is below the aggregate's semantic level."#));
            return Err(crate::diagnostic::locate(report.into(), offset));
        }
        Ok(())
    }
}

/// A nested SELECT does not necessarily introduce a new aggregate level.
/// Record calls at the closest scope supplying their arguments, ORDER BY
/// or FILTER. Only calls bound inside this argument list can be nested.
pub(super) fn register(
    mut frame: crate::namespace::QueryScope<'_, '_>,
    aggregate: &Expr,
    mut location: ColumnScope,
    offset: Option<usize>,
    start: usize,
) -> error::Result<()> {
    if let Some(&inner) = frame.state.correlated_aggregates.borrow().get(start) {
        return Err(crate::diagnostic::locate(
            sql_error::Diagnostic::error(
                sql_error::SqlState::GROUPING_ERROR,
                "aggregate function calls cannot be nested",
            )
            .into(),
            inner,
        ));
    }
    if frame.ctes.is_some() && !frame.state.subqueries.borrow().is_empty() {
        let mut arguments = ArgumentScope::default();
        arguments.inspect(aggregate, &frame.state.subqueries.borrow(), 0, 0);
        arguments.check(frame, offset)?;
    }
    fn inspect(e: &Expr, nearest: &mut usize) {
        match e {
            Expr::OuterColumn { levels, .. } | Expr::OuterOutput { levels, .. } => {
                *nearest = (*nearest).min(*levels);
            }
            _ => e.for_each_child(|child| inspect(child, nearest)),
        }
    }
    let mut nearest = 0;
    if aggregate.references_outer() && !aggregate.references_local_input() {
        nearest = usize::MAX;
        inspect(aggregate, &mut nearest);
    }
    // Placement is determined by the clause containing the call at
    // its semantic level, even across multiple nested SELECT lists.
    for distance in 0..nearest {
        let Some(scope) = frame.parent else { return Ok(()) };
        location = scope.location;
        if distance + 1 == nearest && location == ColumnScope::From && scope.lateral {
            return Err(crate::diagnostic::locate(
                sql_error::Diagnostic::error(
                    sql_error::SqlState::GROUPING_ERROR,
                    "aggregate functions are not allowed in FROM clause of their own query level",
                ).into(),
                offset,
            ));
        }
        let Some(parent) = scope.namespace.query else {
            return Ok(());
        };
        frame = parent;
    }
    if nearest != 0 {
        frame.state.correlated_aggregates.borrow_mut().push(offset);
    }
    // The owner's GROUP BY may still be unbound while a subquery in
    // its SELECT list is binding. Check all arguments there, using the
    // same column levels as the owner's grouping keys.
    if let Expr::Aggregate(call) = aggregate {
        if call.function.is_none() {
            let forbidden = match location {
                ColumnScope::Where => Some("WHERE"),
                ColumnScope::On => Some("JOIN conditions"),
                ColumnScope::Group => Some("GROUP BY"),
                ColumnScope::Limit => Some("LIMIT"),
                ColumnScope::Offset => Some("OFFSET"),
                ColumnScope::From => Some("functions in FROM"),
                ColumnScope::FieldList | ColumnScope::Having | ColumnScope::HavingAggregate
                | ColumnScope::Order | ColumnScope::NamedWindow => None,
            };
            if let Some(clause) = forbidden {
                return Err(crate::diagnostic::locate(
                    sql_error::Diagnostic::error(
                        sql_error::SqlState::GROUPING_ERROR,
                        format!("grouping operations are not allowed in {clause}"),
                    ).into(),
                    offset,
                ));
            }
            let mut arguments = frame.state.grouping_arguments.borrow_mut();
            for mut argument in call.arguments.iter().cloned() {
                for _ in 0..nearest {
                    adjust(&mut argument, 0, 0);
                }
                arguments.push(argument);
            }
        }
    }
    Ok(())
}
