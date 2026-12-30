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

use physical_plan::OperatorKind;
use physical_plan::{validate_projection_result, Projection, ProjectionItem};
use values::ScalarValue;
use physical_expr::{Error, EvalContext, ExpressionGroup, ExpressionWorkspace, PhysicalExprKind};

// Two diagnostic-producing stages must finish the first row before starting
// the second. In particular a later input error must not hide an earlier
// projection error, or emit warnings past that error.
pub(super) fn needs_row_order<T, I>(node: &physical_plan::Operator<T, I>) -> bool {
    check_stages(node, false, Consumer::Query, false)
}

/// A live cursor may already have sent a matching row when the next
/// correlated test fails. A retained cursor can still collect the batch.
pub(super) fn ordered_stream<T, I>(node: &physical_plan::Operator<T, I>) -> bool {
    check_stages(node, false, Consumer::Stream, false)
}

pub(super) fn ordered_transition<T, I>(
    input: &physical_plan::Operator<T, I>,
    expressions: &[physical_plan::AggregateExpr],
) -> bool {
    if expressions.iter().any(|expr| matches!(expr, physical_plan::AggregateExpr::User { .. })) {
        ordered_callback(input)
    } else {
        check_stages(input, true, Consumer::Aggregate, false)
    }
}

/// An immediate write is an additional consumer with effects. A single
/// streaming source expression can therefore constrain delivery.
pub(super) fn ordered_consumer<T, I>(node: &physical_plan::Operator<T, I>) -> bool {
    check_stages(node, true, Consumer::Write, true)
}

/// A procedural callback can keep a successful row when it catches
/// the next error, or exit before that next row should be evaluated.
pub(super) fn ordered_callback<T, I>(node: &physical_plan::Operator<T, I>) -> bool {
    check_stages(node, true, Consumer::Query, true)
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
        IsNull(value) | IsNotNull(value) | Truth(value) | Not(value) => independent_projection(value),
        SessionCall { function: SessionFunction::Wasm { independent: true, .. }, arguments, .. } =>
            arguments.iter().all(|arg| independent_projection(arg)),
        Call { volatility: Volatility::Immutable, arguments, .. } =>
            arguments.iter().all(|arg| independent_projection(arg)),
        _ => false,
    }
}

// A catalog comparison of direct integer operands needs no conversion.
// It can share a batch with a pure projection when no row is being sent.
fn batch_filter(expr: &physical_expr::PhysicalExpr) -> bool {
    use PhysicalExprKind::*;
    use sql_types::postgres::routines::Volatility;
    match expr.kind() {
        Call { function, arguments, volatility: Volatility::Immutable, .. } =>
            arguments.len() == 2 && function.is_comparison() && arguments.iter().all(|arg|
                matches!(arg.kind(), Input(_) | Constant(_)) && arg.result_type().is_integer()),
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
    Aggregate,
}

/// A probe can require one outer row at a time while still delivering many
/// matches per pull. Compute this once at open, outside the plan traversal.
pub(super) fn ordered_probe<T, I>(
    outer: &physical_plan::Operator<T, I>,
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
    effects || fallible && check_stages(outer, true, Consumer::Aggregate, false)
}

fn check_stages<T, I>(mut node: &physical_plan::Operator<T, I>, mut earlier: bool, mut consumer: Consumer, mut observable: bool) -> bool {
    use physical_plan::Inner;
    let mut combines_groups = false;
    loop {
        let mut input = node.unary_input();
        let may_report = match node {
            physical_plan::Operator { kind: OperatorKind::Projection {
                expressions: physical_plan::Projection::Expressions { items, .. },
                ..
            }, .. } => {
                observable |= items.iter().any(|item| matches!(item,
                    ProjectionItem::Compute { expr, .. } if !expr.independent()));
                items.iter().any(|item| matches!(item, ProjectionItem::Compute { expr, .. }
                    if !silent_conversion(expr) && match consumer {
                        Consumer::Write => !independent_projection(expr),
                        Consumer::Aggregate => !expr.independent(),
                        Consumer::Query | Consumer::Stream => true,
                    }))
            }
            physical_plan::Operator { kind: OperatorKind::Filter { predicates, .. }, .. } => {
                // Even a direct comparison can decode composite fields
                // with different type modifiers and fail mid-batch.
                let effects = predicates.iter().any(|expr| !expr.independent());
                observable |= effects;
                let simple = if consumer == Consumer::Query && !observable {
                    batch_filter
                } else {
                    simple_predicate
                };
                effects || (consumer != Consumer::Aggregate && predicates.iter().any(|expr| !simple(expr)))
            }
            // Each lock attempt may reject a row or abort the statement.
            // Do not run later effects below it, or across a set expansion.
            physical_plan::Operator { kind: OperatorKind::LockRows { .. }, .. } => true,
            physical_plan::Operator { kind: OperatorKind::ProjectSet { targets, .. }, .. } => {
                combines_groups = true;
                targets.iter().any(|expr| !expr.independent())
            }
            physical_plan::Operator { kind: OperatorKind::Values { rows }, .. } => {
                return earlier
                    && rows
                        .iter()
                        .flatten()
                        .any(|expr| !matches!(expr.kind(), PhysicalExprKind::Constant(_)))
            }
            physical_plan::Operator { kind: OperatorKind::Append { children }, .. } | physical_plan::Operator { kind: OperatorKind::ValueRows { children }, .. } => {
                return earlier && children.iter().any(|child| check_stages(child, true, consumer, observable));
            }
            physical_plan::Operator { kind: OperatorKind::ScalarApply { outer, probes }, .. } => {
                // A seemingly pure input slot can force a lazy subquery.
                if matches!(consumer, Consumer::Write | Consumer::Aggregate) && !probes.is_empty() { return true; }
                input = Some(outer);
                !probes.is_empty()
            }
            physical_plan::Operator { kind: OperatorKind::Join { outer, inner: Inner::Query(plan), condition, .. }, .. } if condition.lateral => {
                combines_groups = true;
                if needs_row_order(outer) { return true; }
                input = Some(&plan.root);
                condition.predicates.iter().any(|expr| !simple_predicate(expr))
            }
            physical_plan::Operator { kind: OperatorKind::IndexNestedLoopJoin(join), .. } => {
                combines_groups = true;
                input = Some(&join.outer);
                !join.condition.on_probes.is_empty()
                    || join.condition.predicates.iter().any(|expr| !expr.independent())
            }
            physical_plan::Operator { kind: OperatorKind::Join { outer, inner, condition, .. }, .. } => {
                combines_groups = true;
                input = Some(outer);
                let effects = !condition.on_probes.is_empty()
                    || condition.predicates.iter().any(|expr| !expr.independent());
                if observable && condition.predicates.iter().any(|expr| !simple_predicate(expr)) {
                    return true;
                }
                // A parameterized function is opened per outer row. Its
                // second step can fail before the first ON condition runs.
                if (effects || observable) && matches!(inner, Inner::Query(plan)
                    if plan.root.parameterized_function().is_some_and(|(functions, _)| has_fallible_step(functions)))
                {
                    return true;
                }
                effects
            }
            physical_plan::Operator { kind: OperatorKind::WindowRows { outputs, frame, .. }, .. } => {
                // A deferred argument (including a lag/lead default)
                // runs at delivery time, after the blocking sort.
                use physical_plan::{WindowInput::Deferred, WindowValue::*};
                let deferred = |input: &physical_plan::WindowInput| matches!(input,
                    Deferred { expression, .. } if !matches!(expression.kind(),
                        PhysicalExprKind::Constant(_) | PhysicalExprKind::Input(_) |
                        PhysicalExprKind::OuterInput(_) | PhysicalExprKind::Parameter { .. })
                        && !silent_conversion(expression));
                // Frame transitions can fail at delivery just like a
                // positional argument. Order these checks with observable
                // work, but allow independent computations to stay batched.
                frame.as_ref().is_some_and(|frame| frame.expressions.iter().any(|expression| {
                    observable || matches!(expression, physical_plan::AggregateExpr::User { .. })
                }))
                || outputs.iter().any(|(_, value)| match value {
                    Offset { value, default, .. } => deferred(value) || default.as_ref().is_some_and(deferred),
                    First(value) | Last(value) => deferred(value),
                    // The position is checked at delivery, including for
                    // plain column arguments and constant LAG defaults.
                    Nth(value, _) => observable || deferred(value),
                    Ntile(_) => observable,
                    _ => false,
                })
            }
            physical_plan::Operator { kind: OperatorKind::WindowAggregates { expressions, partition, peers, .. }, .. } => {
                // WindowStream sequences its input. An intervening expansion
                // can combine several peer groups in one pull, so finish
                // observable work before the next user transition.
                // A live cursor must also deliver a successful peer before
                // a later projection fails, even within one completed group.
                let ordered = consumer == Consumer::Stream
                    || combines_groups && (!partition.is_empty() || !peers.is_empty());
                return earlier && ordered && expressions.iter().any(|expr| matches!(expr,
                    physical_plan::AggregateExpr::User { .. }));
            }
            // Global ordered aggregates that sort their own inputs do
            // not run transitions until after the last input row.
            physical_plan::Operator { kind: OperatorKind::Aggregate { input, keys, sets, expressions, .. }, .. } => {
                // Finalizing a group can change the state observed by its
                // consumer. Do not finish later groups before that callback.
                if earlier && observable && (!keys.is_empty() || !sets.is_empty())
                    && expressions.iter().any(|expr| matches!(expr,
                        physical_plan::AggregateExpr::User { .. }
                        | physical_plan::AggregateExpr::SharedFinal { .. }))
                {
                    return true;
                }
                earlier = false;
                observable = expressions.iter().any(|expr| matches!(expr,
                    physical_plan::AggregateExpr::User { order, presorted, .. }
                        if order.is_empty() || *presorted || !keys.is_empty() || !sets.is_empty()));
                // An immediate built-in transition can still reject a row
                // (for example, a NULL JSON key). Let pure arguments batch,
                // but do not run a later sequence call ahead of that check.
                if !observable {
                    return check_stages(input, true, Consumer::Aggregate, false);
                }
                // This transition runs before the next argument, even
                // under a second aggregate that consumes only its result.
                consumer = Consumer::Query;
                true
            }
            // The recursive term runs between delivered rows, including
            // predicates on candidates that never reach its parent.
            physical_plan::Operator { kind: OperatorKind::Recursive { predicates, expressions, .. }, .. } => {
                observable || predicates.iter().chain(expressions).any(|expr| !expr.independent())
            }
            // Advancing a timestamp series can fail after it
            // has already yielded rows. Finish effects for those rows first.
            physical_plan::Operator { kind: OperatorKind::FunctionScan { functions, .. }, .. } => {
                observable && has_fallible_step(functions)
            }
            physical_plan::Operator { kind: OperatorKind::SubqueryFilter { outer, predicates, test, .. }, .. } => {
                // Only live delivery has to surface earlier matches before
                // the next probe. The other paths sequence at the input.
                if earlier { return true; }
                return if consumer == Consumer::Stream {
                    ordered_probe(outer, predicates, test) || ordered_stream(outer)
                } else {
                    needs_row_order(outer)
                };
            }
            physical_plan::Operator { kind: OperatorKind::Projection { .. }, .. } | physical_plan::Operator { kind: OperatorKind::BindOuter { .. }, .. } | physical_plan::Operator { kind: OperatorKind::Limit { .. }, .. } | physical_plan::Operator { kind: OperatorKind::Page { .. }, .. } => false,
            _ => {
                earlier = false;
                observable = false;
                false
            }
        };
        if earlier && may_report {
            return true;
        }
        if may_report && !matches!(&node.kind, OperatorKind::Projection { .. } | OperatorKind::Filter { .. }) {
            // A forwarded slot can trigger a lazy probe or lock attempt.
            observable = true;
        }
        earlier |= may_report;
        let Some(child) = input else {
            return false;
        };
        node = child;
    }
}

pub(super) use physical_plan::scan_slots;
use physical_plan::simple_predicate;

pub(crate) trait ProjectionExt {
    fn workspace(&self) -> ExpressionWorkspace;

    fn project(
        &self, rows: Vec<Vec<ScalarValue>>, params: &[ScalarValue], eval: EvalContext<'_>,
        workspace: &ExpressionWorkspace,
    ) -> Result<Vec<Vec<ScalarValue>>, Error>;
}

impl ProjectionExt for Projection {
    fn workspace(&self) -> ExpressionWorkspace {
        match self {
            Self::Prefix(_) => ExpressionWorkspace::default(),
            Self::Expressions { layout, memo_slots, .. } => layout.workspace(*memo_slots),
        }
    }

    fn project(
        &self, mut rows: Vec<Vec<ScalarValue>>, params: &[ScalarValue], eval: EvalContext<'_>,
        workspace: &ExpressionWorkspace,
    ) -> Result<Vec<Vec<ScalarValue>>, Error> {
        let prefix = self.prefix_width();
        for (index, row) in rows.iter_mut().enumerate() {
            eval.check_iteration(index)?;
            if let Some(width) = prefix {
                if width > row.len() {
                    return Err(Error::InvalidRow);
                }
                row.truncate(width);
            } else {
                *row = project_slots(self, |slot| row.get(slot).ok_or(Error::MissingInput), params, eval, workspace)?;
            }
        }
        Ok(rows)
    }
}

pub(super) fn project_slots<'v>(
    projection: &Projection,
    get: impl Fn(usize) -> Result<&'v ScalarValue, Error>,
    params: &[ScalarValue],
    eval: EvalContext<'_>,
    workspace: &ExpressionWorkspace,
) -> Result<Vec<ScalarValue>, Error> {
    let items = match projection {
        Projection::Prefix(width) => return (0..*width).map(|i| get(i).cloned()).collect(),
        Projection::Expressions { items, .. } => items,
    };
    let mut result = Vec::with_capacity(items.len());
    for item in items {
        result.push(match item {
            ProjectionItem::Forward(slot) => get(slot.0)?.clone(),
            ProjectionItem::Constant(value, _) => value.clone(),
            ProjectionItem::Compute { .. } => ScalarValue::NULL,
        });
    }
    workspace.evaluate_projection_with_values_into(
        items.iter().filter_map(|item| match item {
            ProjectionItem::Compute { expr, .. } => Some(expr.as_ref()),
            _ => None,
        }),
        |slot| get(slot.0),
        params,
        eval,
        |slot, value| {
            let Some(ProjectionItem::Compute { expr, result_type }) = items.get(slot) else {
                return Err(Error::InvalidProgram);
            };
            validate_projection_result(&value, expr.result_type(), result_type)?;
            result[slot] = value;
            Ok(())
        },
    )?;
    Ok(result)
}

pub(super) fn filter(
    mut rows: Vec<Vec<ScalarValue>>,
    predicates: &ExpressionGroup,
    params: &[ScalarValue],
    eval: EvalContext<'_>,
    workspace: &ExpressionWorkspace,
    mut rejected: impl FnMut(usize),
) -> Result<Vec<Vec<ScalarValue>>, Error> {
    let mut selected = 0;
    for index in 0..rows.len() {
        eval.check_iteration(index)?;
        if predicates.matches_observed(&rows[index], params, eval, workspace, &mut rejected)? {
            rows.swap(selected, index);
            selected += 1;
        }
    }
    rows.truncate(selected);
    Ok(rows)
}
