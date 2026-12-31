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

//! Decide where advancing a second input could overtake visible work.
//! Operator variants describe their local effects here. Delivery policy
//! depends on who consumes the rows, including writes and live portals.

use physical_expr::{ExpressionGroup, PhysicalExprKind};
use physical_plan::{Inner, Operator, OperatorKind, Projection, ProjectionItem, simple_predicate};

pub(super) fn needs_row_order<T, I>(node: &Operator<T, I>) -> bool {
    Consumer::Query.ordered(node, Effect::None)
}

/// A live cursor may already have sent a matching row when the next
/// correlated test fails. A retained cursor can still collect the batch.
pub(super) fn ordered_stream<T, I>(node: &Operator<T, I>) -> bool {
    Consumer::Stream.ordered(node, Effect::None)
}

pub(super) fn ordered_transition<T, I>(
    input: &Operator<T, I>,
    expressions: &[physical_plan::AggregateExpr],
) -> bool {
    if expressions
        .iter()
        .any(|expr| matches!(expr, physical_plan::AggregateExpr::User { .. }))
    {
        ordered_callback(input)
    } else {
        Consumer::Aggregate.ordered(input, Effect::Fallible)
    }
}

/// An immediate write is an additional consumer with effects. A single
/// streaming source expression can therefore constrain delivery.
pub(super) fn ordered_consumer<T, I>(node: &Operator<T, I>) -> bool {
    Consumer::Write.ordered(node, Effect::Observable)
}

/// A blocking sort separates row delivery, but effects below it still
/// have to run before the other side of a join can observe them.
pub(super) fn ordered_join_input<T, I>(node: &Operator<T, I>) -> bool {
    Consumer::Join.ordered(node, Effect::Observable)
}

/// A procedural callback can keep a successful row when it catches
/// the next error, or exit before that next row should be evaluated.
pub(super) fn ordered_callback<T, I>(node: &Operator<T, I>) -> bool {
    Consumer::Query.ordered(node, Effect::Observable)
}

// A cast of a NULL literal cannot report a conversion diagnostic. Keep the
// plan expression intact: optimizers may elide the input of a constant group.
fn silent_conversion(expr: &physical_expr::PhysicalExpr) -> bool {
    matches!(expr.kind(), PhysicalExprKind::Convert { input }
        if !expr.result_type().is_domain() && expr.result_type().record_fields().is_none()
            && matches!(input.kind(), PhysicalExprKind::Constant(value) if value.is_null()))
}

// An additional write consumer does not constrain pure projections.
fn independent_projection(expr: &physical_expr::PhysicalExpr) -> bool {
    use PhysicalExprKind::*;
    use sql_types::postgres::routines::{SessionFunction, Volatility};
    match expr.kind() {
        Input(_) | Parameter { .. } | Constant(_) => true,
        IsNull(value) | IsNotNull(value) | Truth(value) | Not(value) => {
            independent_projection(value)
        }
        SessionCall {
            function: SessionFunction::Wasm {
                independent: true, ..
            },
            arguments,
            ..
        } => arguments.iter().all(|arg| independent_projection(arg)),
        Call {
            volatility: Volatility::Immutable,
            arguments,
            ..
        } => arguments.iter().all(|arg| independent_projection(arg)),
        _ => false,
    }
}

// A catalog comparison of direct integer operands needs no conversion.
// It can share a batch with a pure projection when no row is being sent.
fn batch_filter(expr: &physical_expr::PhysicalExpr) -> bool {
    use PhysicalExprKind::*;
    use sql_types::postgres::routines::Volatility;
    match expr.kind() {
        Call {
            function,
            arguments,
            volatility: Volatility::Immutable,
            ..
        } => {
            arguments.len() == 2
                && function.is_comparison()
                && arguments.iter().all(|arg| {
                    matches!(arg.kind(), Input(_) | Constant(_)) && arg.result_type().is_integer()
                })
        }
        Truth(input) | Not(input) => batch_filter(input),
        And(inputs) | Or(inputs) => inputs.iter().all(|input| batch_filter(input)),
        _ => simple_predicate(expr),
    }
}

fn has_fallible_step(functions: &[physical_plan::RangeFunction]) -> bool {
    use sql_types::postgres::routines::SessionFunction;
    functions.iter().any(|item| {
        let function = match item.expression.kind() {
            PhysicalExprKind::Call { function, .. } => function.row_function(),
            PhysicalExprKind::SessionCall { function, .. } => Some(*function),
            _ => None,
        };
        matches!(function, Some(SessionFunction::TimestampSeries { .. }))
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Consumer {
    Query,
    Stream,
    Write,
    Join,
    Aggregate,
}

/// A probe can require one outer row at a time while still delivering many
/// matches per pull. Compute this once at open, outside the plan traversal.
pub(super) fn ordered_probe<T, I>(
    outer: &Operator<T, I>,
    predicates: &ExpressionGroup,
    test: &physical_plan::SubqueryTest,
) -> bool {
    let comparison = match test {
        physical_plan::SubqueryTest::Quantified { comparison, .. } => Some(comparison),
        _ => None,
    };
    let effects = predicates.iter().any(|expr| !expr.independent())
        || comparison.is_some_and(|expr| !expr.independent());
    let fallible = predicates.iter().any(|expr| !simple_predicate(expr))
        || comparison.is_some_and(|expr| !simple_predicate(expr));
    effects || fallible && Consumer::Aggregate.ordered(outer, Effect::Fallible)
}

/// A projection over a direct scan may deliver its first computation
/// early. Keep guest calls on their original batch domain.
pub(super) fn stream_first<T, I>(root: &Operator<T, I>) -> bool {
    let OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    } = &root.kind
    else {
        return false;
    };
    let scan = matches!(input.kind, OperatorKind::Scan { .. });
    (scan || matches!(input.kind, OperatorKind::FunctionScan { input: None,.. }))
        && items.iter().any(|item| matches!(item,ProjectionItem::Compute { .. }))
        && !items.iter().any(|item| matches!(item,ProjectionItem::Compute {expr,..} if expr.calls_wasm() || (scan && !expr.independent())))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Effect {
    None,
    Fallible,
    Observable,
}

fn join_effect<T, I>(
    condition: &physical_plan::JoinCondition<T, I>,
    inner: Option<&Inner<T, I>>,
    observable: bool,
) -> bool {
    let effects = !condition.on_probes.is_empty()
        || condition.predicates.iter().any(|expr| !expr.independent());
    // An immutable residual can still fail before the parent consumes
    // the first match. This applies to every probe of a nonunique key.
    effects
        || (observable
            && condition
                .predicates
                .iter()
                .any(|expr| !simple_predicate(expr) && expr.integer_slot_comparison().is_none()))
        || (observable
            && matches!(inner, Some(Inner::Query(plan))
            if plan.root.parameterized_function().is_some_and(|(functions,_)| has_fallible_step(functions))))
}

fn window_effect(
    outputs: &[(physical_expr::InputSlot, physical_plan::WindowValue)],
    frame: Option<&physical_plan::WindowFrame>,
    observable: bool,
) -> bool {
    // A deferred argument (including a lag/lead default)
    // runs at delivery time, after the blocking sort.
    use physical_plan::{WindowInput::Deferred, WindowValue::*};
    let deferred = |input: &physical_plan::WindowInput| {
        matches!(input,
                    Deferred { expression, .. } if !matches!(expression.kind(),
                        PhysicalExprKind::Constant(_) | PhysicalExprKind::Input(_) |
                        PhysicalExprKind::OuterInput(_) | PhysicalExprKind::Parameter { .. })
                        && !silent_conversion(expression))
    };
    // Frame transitions can fail at delivery just like a
    // positional argument. Order these checks with observable
    // work, but allow independent computations to stay batched.
    frame.is_some_and(|frame| {
        frame.expressions.iter().any(|expression| {
            observable || matches!(expression, physical_plan::AggregateExpr::User { .. })
        })
    }) || outputs.iter().any(|(_, value)| match value {
        Offset { value, default, .. } => deferred(value) || default.as_ref().is_some_and(deferred),
        First(value) | Last(value) => deferred(value),
        // The position is checked at delivery, including for
        // plain column arguments and constant LAG defaults.
        Nth(value, _) => observable || deferred(value),
        Ntile(_) => observable,
        _ => false,
    })
}

impl Consumer {
    fn projection(self, items: &[ProjectionItem]) -> Effect {
        items
            .iter()
            .filter_map(|item| {
                let ProjectionItem::Compute { expr, .. } = item else {
                    return None;
                };
                if silent_conversion(expr) {
                    return None;
                }
                Some(if !expr.independent() {
                    Effect::Observable
                } else {
                    match self {
                        Self::Aggregate | Self::Join => Effect::None,
                        Self::Write if independent_projection(expr) => Effect::None,
                        _ => Effect::Fallible,
                    }
                })
            })
            .max()
            .unwrap_or(Effect::None)
    }

    fn filter(self, predicates: &ExpressionGroup, observable: bool) -> Effect {
        if predicates.iter().any(|expr| !expr.independent()) {
            return Effect::Observable;
        }
        let simple = if self == Self::Query && !observable {
            batch_filter
        } else {
            simple_predicate
        };
        if self != Self::Aggregate && predicates.iter().any(|expr| !simple(expr)) {
            Effect::Fallible
        } else {
            Effect::None
        }
    }

    fn ordered<T, I>(mut self, mut node: &Operator<T, I>, mut downstream: Effect) -> bool {
        use OperatorKind as Kind;
        let mut combines_groups = false;
        loop {
            let mut input = node.unary_input();
            let earlier = downstream != Effect::None;
            let observable = downstream == Effect::Observable;
            let effect = match &node.kind {
                Kind::Projection {
                    expressions: Projection::Expressions { items, .. },
                    ..
                } => self.projection(items),
                Kind::Filter { predicates, .. } => self.filter(predicates, observable),
                Kind::LockRows { .. } => Effect::Observable,
                Kind::ProjectSet { targets, .. } => {
                    combines_groups = true;
                    // Opening the next set can fail before a downstream
                    // sequence operation has seen this set's last row.
                    Effect::observable_if(observable || targets.iter().any(|expr| !expr.independent()))
                }
                Kind::Values { rows } => {
                    return earlier
                        && rows
                            .iter()
                            .flatten()
                            .any(|expr| !matches!(expr.kind(), PhysicalExprKind::Constant(_)));
                }
                Kind::Append { children } | Kind::ValueRows { children } => {
                    return earlier && children.iter().any(|child| self.ordered(child, downstream));
                }
                Kind::ScalarApply { outer, probes } => {
                    if matches!(self, Self::Write | Self::Join | Self::Aggregate)
                        && !probes.is_empty()
                    {
                        return true;
                    }
                    input = Some(outer);
                    Effect::observable_if(!probes.is_empty())
                }
                Kind::Join {
                    outer,
                    inner: Inner::Query(plan),
                    condition,
                    ..
                } if condition.lateral => {
                    combines_groups = true;
                    if needs_row_order(outer) {
                        return true;
                    }
                    input = Some(&plan.root);
                    Effect::observable_if(
                        condition
                            .predicates
                            .iter()
                            .any(|expr| !simple_predicate(expr)),
                    )
                }
                Kind::Join {
                    outer,
                    inner,
                    condition,
                    ..
                } => {
                    combines_groups = true;
                    input = Some(outer);
                    Effect::observable_if(join_effect(condition, Some(inner), observable))
                }
                Kind::IndexNestedLoopJoin(join) => {
                    combines_groups = true;
                    input = Some(&join.outer);
                    Effect::observable_if(join_effect(&join.condition, None, observable))
                }
                Kind::WindowRows { outputs, frame, .. } => {
                    Effect::observable_if(window_effect(outputs, frame.as_deref(), observable))
                }
                Kind::WindowAggregates {
                    expressions,
                    partition,
                    peers,
                    ..
                } => {
                    // WindowStream sequences its input. An intervening expansion
                    // can combine several peer groups in one pull, so finish
                    // observable work before the next user transition.
                    // A live cursor must also deliver a successful peer before
                    // a later projection fails, even within one completed group.
                    let ordered = self == Consumer::Stream
                        || combines_groups && (!partition.is_empty() || !peers.is_empty());
                    return earlier
                        && ordered
                        && expressions
                            .iter()
                            .any(|expr| matches!(expr, physical_plan::AggregateExpr::User { .. }));
                }
                Kind::Aggregate {
                    input,
                    keys,
                    sets,
                    expressions,
                    ..
                } => {
                    // A probe can stop after the first group. Computing the
                    // following group may fail, even for a built-in SUM.
                    if self == Self::Query && observable && (!keys.is_empty() || !sets.is_empty()) {
                        return true;
                    }
                    // Finalizing a group can change the state observed by its
                    // consumer. Do not finish later groups before that callback.
                    if earlier
                        && observable
                        && (!keys.is_empty() || !sets.is_empty())
                        && expressions.iter().any(|expr| {
                            matches!(
                                expr,
                                physical_plan::AggregateExpr::User { .. }
                                    | physical_plan::AggregateExpr::SharedFinal { .. }
                            )
                        })
                    {
                        return true;
                    }
                    // Unsorted user transitions observe each argument as it arrives.
                    let immediate=expressions.iter().any(|expr| matches!(expr,physical_plan::AggregateExpr::User{order,presorted,..} if order.is_empty() || *presorted || !keys.is_empty() || !sets.is_empty()));
                    (self, downstream) = if immediate {
                        (Self::Query, Effect::Observable)
                    } else {
                        (Self::Aggregate, Effect::Fallible)
                    };
                    node = input;
                    continue;
                }
                Kind::Recursive {
                    predicates,
                    expressions,
                    ..
                } => Effect::observable_if(
                    observable
                        || predicates
                            .iter()
                            .chain(expressions)
                            .any(|expr| !expr.independent()),
                ),
                Kind::FunctionScan { functions, .. } => {
                    Effect::observable_if(observable && has_fallible_step(functions))
                }
                Kind::SubqueryFilter {
                    outer,
                    predicates,
                    test,
                    ..
                } => {
                    return earlier
                        || if self == Self::Stream {
                            ordered_probe(outer, predicates, test) || ordered_stream(outer)
                        } else {
                            needs_row_order(outer)
                        };
                }
                Kind::Projection { .. }
                | Kind::BindOuter { .. }
                | Kind::Distinct { .. }
                | Kind::Limit { .. }
                | Kind::Page { .. } => Effect::None,
                Kind::Sort { .. } if self == Self::Join => Effect::None,
                // Make each new operator classify its input boundary explicitly.
                Kind::Sort { .. }
                | Kind::Gather { .. }
                | Kind::Sample { .. }
                | Kind::SetOp { .. }
                | Kind::ScalarSubquery { .. }
                | Kind::MergeAppend { .. }
                | Kind::Scan { .. }
                | Kind::OneRow
                | Kind::Images { .. } => {
                    downstream = Effect::None;
                    Effect::None
                }
            };
            // Independent expressions may report either genuine error.
            // Only an observable action, or a live stream that publishes
            // a successful prefix, needs the two operators interleaved.
            if earlier && effect != Effect::None
                && (observable || effect == Effect::Observable || self == Self::Stream)
            {
                return true;
            }
            downstream = downstream.max(effect);
            let Some(child) = input else { return false };
            node = child;
        }
    }
}

impl Effect {
    fn observable_if(visible: bool) -> Self {
        if visible {
            Self::Observable
        } else {
            Self::None
        }
    }
}
