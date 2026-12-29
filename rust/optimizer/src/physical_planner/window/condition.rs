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

//! A monotone upper bound can stop evaluating a window for the current
//! partition. Only the last window is allowed to discard rows.
use super::WindowStrategy;
use crate::{LogicalOperator, Statistics};
use query::{ColumnIdentity, ColumnRef, Comparison, Expr, Predicate};
use sql_types::postgres::builtins::procedure as proc;
use sql_types::query::{FrameBound, FrameExclusion, FrameUnit};

#[derive(Clone, Copy)]
pub struct Bound {
    pub call: usize,
    pub operator: Comparison,
    pub bound: i64,
    pub bound_first: bool,
}

#[derive(Clone, Copy)]
enum Direction {
    Increasing,
    Decreasing,
    Constant,
}

fn unsafe_argument(expr: &Expr) -> bool {
    matches!(expr, Expr::Subquery { .. } | Expr::Quantified { .. })
        || expr.any_child(unsafe_argument)
}

fn direction(window: &query::Window, support: sql_types::Oid) -> Option<Direction> {
    use Direction::*;
    if window
        .arguments
        .iter()
        .any(|arg| arg.is_volatile() || unsafe_argument(arg))
    {
        return None;
    }
    match window.function.oid {
        proc::ROW_NUMBER | proc::RANK | proc::DENSE_RANK | proc::NTILE => Some(Increasing),
        _ if support == proc::INT8INC_SUPPORT => {
            let frame = &window.frame;
            // Removing a row with a nullable or filtered argument can
            // decrease a count, even when the upper endpoint grows.
            if frame.exclusion != FrameExclusion::NoOthers
                && (frame.exclusion != FrameExclusion::CurrentRow || !window.arguments.is_empty())
            {
                return None;
            }
            let all_peers = frame.unit != FrameUnit::Rows && window.specification.order.is_empty();
            let fixed_start = frame.start == FrameBound::UnboundedPreceding
                || all_peers && frame.start == FrameBound::CurrentRow;
            let fixed_end = frame.end == FrameBound::UnboundedFollowing
                || all_peers && frame.end == FrameBound::CurrentRow;
            match (fixed_start, fixed_end) {
                (true, true) => Some(Constant),
                (true, false) => Some(Increasing),
                (false, true) => Some(Decreasing),
                _ => None,
            }
        }
        _ => None,
    }
}

fn condition(
    predicate: &Predicate,
    directions: &[Option<(Direction, usize)>],
) -> Option<(Bound, bool)> {
    use Comparison::*;
    let Predicate::Compare {
        left,
        right,
        operator: op,
        ..
    } = predicate
    else {
        return None;
    };
    let (column, bound, bound_first) = match (left, right) {
        (Expr::Column(ColumnRef::Column(c)), Expr::SignedInteger { value, .. }) => {
            (c, *value, false)
        }
        (Expr::SignedInteger { value, .. }, Expr::Column(ColumnRef::Column(c))) => {
            (c, *value, true)
        }
        _ => return None,
    };
    let ColumnIdentity::Output(index) = column.identity else {
        return None;
    };
    if column.relation.0 != 0 {
        return None;
    }
    let (direction, call) = directions.get(index.0).copied().flatten()?;
    let mut operator = crate::access::key_comparison(*op)?;
    let mut exact = true;
    if !matches!(direction, Direction::Constant) {
        let upper = matches!(direction, Direction::Increasing) != bound_first;
        if operator == Eq {
            // Stop beyond the requested value but keep equality above the
            // window, since the prefix may still contain smaller values.
            operator = if upper { Le } else { Ge };
            exact = false;
        } else if !matches!((upper, operator), (true, Lt | Le) | (false, Gt | Ge)) {
            return None;
        }
    }
    Some((
        Bound {
            call,
            operator,
            bound,
            bound_first,
        },
        exact,
    ))
}

pub(crate) fn select<C: Statistics>(
    catalog: &C,
    node: &LogicalOperator<'_>,
    filters: &[Predicate],
    strategy: &mut WindowStrategy,
) -> Result<(), C::Error> {
    let LogicalOperator::Window { columns, .. } = node else {
        return Ok(());
    };
    if filters.is_empty()
        || strategy.groups.is_empty()
        || columns.iter().any(|column| {
            let expr = &column.expression;
            expr.contains_set_returning_call()
                || !matches!(expr, Expr::Window(_)) && expr.contains_window()
        })
    {
        return Ok(());
    }
    let mut count = 0;
    let mut directions = Vec::with_capacity(columns.len());
    for column in columns {
        let supported = if let Expr::Window(w) = &column.expression {
            let call = count;
            count += 1;
            direction(w, catalog.routine_support(w.function.oid)?).map(|dir| (dir, call))
        } else {
            None
        };
        directions.push(supported);
    }
    let last = strategy.groups.len() - 1;
    for (index, predicate) in filters.iter().enumerate() {
        let Some((bound, exact)) = condition(predicate, &directions) else {
            continue;
        };
        let Some(group) = strategy.groups.iter().position(|group| {
            group.rows.contains(&bound.call) || group.aggregates.contains(&bound.call)
        }) else {
            return Err(crate::Unsupported.into());
        };
        let source = &mut strategy.groups[group];
        // Only row windows can pass through to another frame. An ordinary
        // aggregate preceding a row window cannot stop in the middle.
        let row = source.framed || source.rows.contains(&bound.call);
        if !row && (group != last || !source.rows.is_empty()) {
            continue;
        }
        source.stop.push(bound);
        if group != last {
            strategy.groups[last].recheck.push(bound);
        }
        if exact {
            strategy.consumed.push(index);
        }
    }
    Ok(())
}

// Remove only the exact qualifications from the Filter that supplied them.
// An equality provides a stopping point but must still reject smaller ranks.
pub(crate) fn residual(input: &mut LogicalOperator<'_>, predicates: &mut Vec<Predicate>) {
    let LogicalOperator::Inline {
        input,
        lateral: false,
        ..
    } = input
    else {
        return;
    };
    let LogicalOperator::Window {
        strategy: Some(strategy),
        ..
    } = input.as_mut()
    else {
        return;
    };
    if strategy.consumed.is_empty() {
        return;
    }
    for index in strategy.consumed.drain(..).rev() {
        predicates.remove(index);
    }
}
