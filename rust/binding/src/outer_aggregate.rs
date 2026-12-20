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
use query::{ColumnRef, Expr, Query, RangeTableEntry, SubqueryKind};

// Removing the intervening SELECT must not change how many rows the scalar
// subquery returns or discard any expression with observable effects.
fn singleton(block: &Query<'_>) -> bool {
    if block.projection.len() != 1
        || block.grouping.is_some()
        || !block.having.is_empty()
        || !block.filter.is_empty()
        || !block.order.is_empty()
        || block.limit.is_some()
        || block.set.is_some()
        || !block.common_tables.is_empty()
        || block.lock.is_some()
        || block.output_target.is_some()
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
            Expr::OuterColumn {
                levels,
                value: ColumnRef::Column(_),
            } => {
                self.local |= *levels == depth;
                self.parent |= *levels == depth + 1;
            }
            Expr::OuterColumn { .. }
            | Expr::OuterOutput { .. }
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
    if !refs.parent || refs.local {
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

// If the scalar SELECT can emit multiple rows or has clauses we cannot
// relocate, evaluating a parent aggregate once per inner scan is incorrect.
pub(super) fn unresolved(block: &Query<'_>) -> bool {
    fn external(expr: &Expr) -> bool {
        match expr {
            Expr::Aggregate(_) => expr.references_outer() && !expr.references_local_input(),
            _ => expr.any_child(external),
        }
    }
    block.projection.iter().any(|target| external(&target.expression))
        || block.subqueries.iter().any(unresolved)
}

/// A nested SELECT does not necessarily introduce a new aggregate level.
/// Record calls at the closest scope supplying their arguments, ORDER BY
/// or FILTER. Only calls bound inside this argument list can be nested.
pub(super) fn register(
    mut frame: crate::namespace::QueryScope<'_, '_>,
    aggregate: &Expr,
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
    if !aggregate.references_outer() || aggregate.references_local_input() {
        return Ok(());
    }
    fn inspect(e: &Expr, nearest: &mut usize) {
        match e {
            Expr::OuterColumn { levels, .. } | Expr::OuterOutput { levels, .. } => {
                *nearest = (*nearest).min(*levels);
            }
            _ => e.for_each_child(|child| inspect(child, nearest)),
        }
    }
    let mut nearest = usize::MAX;
    inspect(aggregate, &mut nearest);
    for _ in 0..nearest {
        let Some(parent) = frame.parent.and_then(|p| p.namespace.query) else {
            return Ok(());
        };
        frame = parent;
    }
    frame.state.correlated_aggregates.borrow_mut().push(offset);
    Ok(())
}
