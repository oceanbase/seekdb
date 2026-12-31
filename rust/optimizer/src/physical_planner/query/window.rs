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

//! Convert a monotone output bound to an execution condition. A bound
//! reached within a partition says nothing about the next partition.
use physical_plan::OperatorKind;
use super::{Input, LogicalPlan, ProjectionSpec};
use physical_plan::{Inner, Operator as Node, Projection, WindowCondition};
use query::{ColumnIdentity, ColumnRef, Comparison, Expr, Predicate};
use physical_expr::InputSlot;
use sql_types::postgres::builtins::procedure as proc;
use sql_types::query::{FrameBound, FrameExclusion, FrameUnit};

#[derive(Clone, Copy)]
pub(super) enum Direction {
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

pub(super) fn monotonicity<C: super::PlanCatalog>(
    node: &LogicalPlan<'_>, catalog: &C,
) -> Result<Vec<Option<Direction>>, C::Error> {
    let LogicalPlan::Inline {
        input,
        lateral: false,
        ..
    } = node
    else {
        return Ok(vec![]);
    };
    // A LIMIT, DISTINCT, grouping step or set operation changes which
    // rows the enclosing filter is allowed to remove.
    let LogicalPlan::Window { columns, .. } = &**input else {
        return Ok(vec![]);
    };
    columns
        .iter()
        .map(|target| match &target.expression {
            Expr::Window(w) => Ok(direction(w, catalog.routine_support(w.function.oid)?)),
            _ => Ok(None),
        })
        .collect()
}

fn condition(
    predicate: &Predicate,
    directions: &[Option<Direction>],
) -> Option<(WindowCondition, bool)> {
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
    let direction = directions.get(index.0).copied().flatten()?;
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
        WindowCondition {
            slot: InputSlot(index.0),
            operator,
            bound,
            bound_first,
        },
        exact,
    ))
}

pub(super) fn push_conditions<T, I>(
    spec: &mut ProjectionSpec<'_>,
    input: &mut Input<T, I>,
    directions: &[Option<Direction>],
) {
    if directions.is_empty() || spec.filter.is_empty() {
        return;
    }
    let Inner::Query(plan) = &mut input.source else {
        return;
    };
    let mut node = &mut plan.root;
    while let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Prefix(_),
        ..
    }, .. } = node
    {
        node = input;
    }
    spec.filter.retain(|predicate| {
        let Some((condition, exact)) = condition(predicate, directions) else {
            return true;
        };
        let slot = condition.slot;
        let (own, input, conditions) = match node {
            Node { kind: OperatorKind::WindowRows {
                outputs,
                frame,
                input,
                conditions,
                ..
            }, .. } => (
                outputs.iter().any(|(out, _)| *out == slot)
                    || frame.as_ref().is_some_and(|f| f.outputs.contains(&slot)),
                input,
                conditions,
            ),
            Node { kind: OperatorKind::WindowAggregates {
                outputs,
                input,
                conditions,
                ..
            }, .. } => (outputs.contains(&slot), input, conditions),
            _ => return true,
        };
        if own {
            conditions.stop.push(condition);
        } else {
            // The next window can reorder rows and form different partitions.
            // Carry this bound as a row filter at the final window as well.
            let mut child = &mut **input;
            loop {
                match child {
                    Node { kind: OperatorKind::Sort {
                        input,
                        window_order: true,
                        ..
                    }, .. }
                    | Node { kind: OperatorKind::WindowAggregates { input, .. }, .. } => child = input,
                    Node { kind: OperatorKind::WindowRows {
                        outputs,
                        frame,
                        input,
                        conditions: lower,
                        ..
                    }, .. } => {
                        if outputs.iter().any(|(out, _)| *out == slot)
                            || frame.as_ref().is_some_and(|f| f.outputs.contains(&slot))
                        {
                            lower.pass_through = true;
                            lower.stop.push(condition);
                            conditions.recheck.push(condition);
                            break;
                        }
                        child = input;
                    }
                    _ => return true,
                }
            }
        }
        !exact
    });
}
