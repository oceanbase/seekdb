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

use super::{full, prune};
use crate::physical_planner::PlanBuildError;
use query::{ColumnRef, Expr};
use values::ScalarValue;

/// Simplify execution-time limits and validate reachable constant expressions.
pub fn plan_conditionals(
    bound: &mut query::Query<'_>,
    eval: physical_expr::EvalContext<'_>,
    params: &[ScalarValue],
) -> Result<(), PlanBuildError> {
    ConditionalPlanner::fold_limits(bound, eval, params);
    let planner = ConditionalPlanner {
        params,
        scope: bound,
        eval,
    };
    if bound.relations.is_empty()
        && bound.filter.is_empty()
        && bound.having.is_empty()
        && bound.limit.is_none()
        && bound.grouping.is_none()
        && bound.order.is_empty()
        && bound.set.is_none()
    {
        bound
            .projection
            .iter()
            .try_for_each(|target| planner.unconditional(&target.expression))
    } else {
        planner.query()
    }
}

// Keep the result of simplification, including the nullability of a
// surviving nonconstant expression. A strict call alone proves no such fact.
enum Folded {
    Constant(ScalarValue),
    NonNull,
    Unknown,
}

impl Folded {
    fn value(self) -> Option<ScalarValue> {
        if let Self::Constant(value) = self {
            Some(value)
        } else {
            None
        }
    }

    fn non_null(&self) -> bool {
        match self {
            Self::Constant(v) => !v.is_null(),
            Self::NonNull => true,
            Self::Unknown => false,
        }
    }

    fn truth(&self) -> Option<values::Truth> {
        if let Self::Constant(value) = self {
            value.truth().ok()
        } else {
            None
        }
    }

    fn runtime(non_null: bool) -> Self {
        if non_null {
            Self::NonNull
        } else {
            Self::Unknown
        }
    }
}

// Planning may evaluate immutable expressions even for an empty scan. Walk
// conditional branches in SQL order before applying any filter pruning.
struct ConditionalPlanner<'a> {
    eval: physical_expr::EvalContext<'a>,
    params: &'a [ScalarValue],
    scope: &'a query::Query<'a>,
}

impl ConditionalPlanner<'_> {
    // Fold with one statement context, never with the defaults of a
    // standalone executor. Missing session inputs remain runtime values.
    fn fold(&self, program: &physical_expr::PhysicalExpr) -> Result<Option<ScalarValue>, PlanBuildError> {
        match program.evaluate_without_row(self.params, self.eval) {
            Ok(value) => Ok(Some(value)),
            Err(physical_expr::Error::MissingInput) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    // Normalize immutable count expressions once, before both conditional
    // planning and the optimizer decide whether EXISTS needs its targets.
    // Keep errors in place: the subplan may belong to a discarded CASE arm.
    fn fold_limits(
        query: &mut query::Query<'_>,
        eval: physical_expr::EvalContext<'_>,
        params: &[ScalarValue],
    ) {
        for child in &mut query.subqueries {
            Self::fold_limits(child, eval, params);
            let Some(count) = child.limit.as_mut().and_then(|limit| limit.count.as_mut()) else {
                continue;
            };
            let expr = &count.expression;
            if matches!(
                expr,
                Expr::Null | Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. }
            ) || expr.depends_on_row()
                || (params.is_empty() && expr.uses_parameter())
                || !expr.is_immutable()
            {
                continue;
            }
            let Ok(program) = crate::physical_planner::build_row_expression(expr, &[]) else {
                continue;
            };
            let Ok(value) = program.evaluate_without_row(params, eval) else {
                continue;
            };
            if value.is_null() {
                count.expression = Expr::Null;
            } else if let Ok(Some(value)) = value.as_i64() {
                let digits = value.unsigned_abs().checked_ilog10().unwrap_or(0) as i16 + 1;
                count.expression = Expr::SignedInteger {
                    value,
                    length: digits + i16::from(value < 0),
                    precision: digits,
                };
            }
        }
    }

    // As in pull_up_simple_values, a sole, nonvolatile, one-row source
    // supplies known values. Never substitute a null-extended join input.
    fn singleton<'q>(query: &'q query::Query<'q>) -> Option<&'q query::Query<'q>> {
        match query.relations.as_slice() {
            [query::RangeTableEntry::Derived {
                query: child,
                lateral: false,
                ..
            }] if child.subqueries.is_empty() && query.singleton_source() => Some(child),
            _ => None,
        }
    }

    fn query(&self) -> Result<(), PlanBuildError> {
        let query = self.scope;
        // Set operands are separate query blocks, not children of a target
        // expression. Only visit them once this subplan is reachable.
        if let Some(set) = &query.set {
            match &set.input {
                query::SetInput::Compound(branches) => {
                    for branch in branches {
                        Self { scope: &branch.query, ..*self }.query()?;
                    }
                }
                query::SetInput::Recursive(branches, _) => {
                    for branch in branches.iter() {
                        Self { scope: branch, ..*self }.query()?;
                    }
                }
                query::SetInput::Values { rows, .. } => {
                    for row in rows {
                        self.child(row)?;
                    }
                }
            }
        }
        let input = Self::singleton(query);
        // Sort and group expressions are hidden targets in PostgreSQL.
        let targets = query.projection.iter().map(|item| &item.expression);
        let keys = query
            .order
            .iter()
            .chain(query.grouping.iter().flat_map(|g| &g.keys));
        for expr in targets.chain(keys.map(|key| &key.expression)) {
            if let Some(source) = input {
                let mut projected = expr.clone();
                projected.substitute_columns(&mut |var, level| {
                    let query::ColumnIdentity::Output(slot) = var.identity else {
                        return None;
                    };
                    if level != 0 || var.relation.0 != 0 {
                        return None;
                    }
                    Some(source.projection.get(slot.0)?.expression.clone())
                });
                self.child(&projected)?;
            } else {
                self.child(expr)?;
            }
        }
        self.qualifiers(query, input)
    }

    // A bare projection runs once unconditionally. Leave its ordinary
    // calculations to the executor (including its error context); only
    // conditional expressions and subplans introduce further gates.
    fn unconditional(&self, expr: &Expr) -> Result<(), PlanBuildError> {
        match expr {
            Expr::Case(_) | Expr::Coalesce { .. } | Expr::Predicate(_) | Expr::Subquery { .. } => {
                self.check(expr).map(|_| ())
            }
            _ => expr.try_for_each_child(|child| self.unconditional(child)),
        }
    }

    fn qualifiers(
        &self,
        query: &query::Query<'_>,
        input: Option<&query::Query<'_>>,
    ) -> Result<(), PlanBuildError> {
        self.clauses(&query.filter, input)?;
        self.clauses(&query.having, input)?;
        for (_, source) in &query.sources.nodes {
            if let query::Source::Join { conditions, .. } = source {
                self.clauses(conditions, None)?;
            }
        }
        Ok(())
    }

    // Every list of qualifiers is an independent implicit AND.
    fn clauses(
        &self,
        clauses: &[query::Predicate],
        input: Option<&query::Query<'_>>,
    ) -> Result<(), PlanBuildError> {
        for predicate in clauses {
            let expanded = input.and_then(|source| prune::expand_filter(predicate, source, 0));
            if self
                .predicate(expanded.as_ref().unwrap_or(predicate))?
                .truth()
                == Some(values::Truth::False)
            {
                break;
            }
        }
        Ok(())
    }

    fn column(&self, var: &query::Var) -> Result<Folded, PlanBuildError> {
        let query::ColumnIdentity::Output(slot) = var.identity else {
            return Ok(Folded::runtime(
                var.catalog_id().is_some() && !var.column_type.nullable,
            ));
        };
        let Some(query::RangeTableEntry::Derived {
            query,
            lateral: false,
            ..
        }) = self.scope.relations.get(var.relation.0)
        else {
            return Ok(Folded::Unknown);
        };
        // An outer join can introduce NULL even for a constant projection.
        if full::nulls_relation(self.scope, var.relation)
            || query.limit.is_some()
            || !query.order.is_empty()
            || query.grouping.is_some()
            || !query.having.is_empty()
            || query.set.is_some()
            || query.lock.is_some()
            || query.options.distinct
            || !query.common_tables.is_empty()
            || query.projection.iter().any(|item| {
                let e = &item.expression;
                e.is_volatile()
                    || e.contains_aggregate()
                    || e.contains_window()
                    || e.contains_set_returning_call()
            })
        {
            return Ok(Folded::Unknown);
        }
        let Some(item) = query.projection.get(slot.0) else {
            return Ok(Folded::Unknown);
        };
        Self {
            scope: query,
            ..*self
        }
        .check(&item.expression)
    }

    fn check(&self, expr: &Expr) -> Result<Folded, PlanBuildError> {
        if matches!(
            expr,
            Expr::Case(_) | Expr::Coalesce { .. } | Expr::Predicate(_)
        ) {
            return self.simplify(expr);
        }
        if let Expr::Column(ColumnRef::Column(var)) = expr {
            return self.column(var);
        }
        if !expr.depends_on_row() && expr.is_immutable() {
            if let Ok(program) = crate::physical_planner::build_row_expression(expr, &[]) {
                if let Some(value) = self.fold(&program)? {
                    return Ok(Folded::Constant(value));
                }
            }
        }
        self.simplify(expr)
    }

    fn compare(
        &self,
        op: query::SubjectComparison,
        comparison: query::ComparisonType,
        left: (&Expr, Option<&ScalarValue>),
        right: (&Expr, Option<ScalarValue>),
    ) -> Result<Option<values::Truth>, PlanBuildError> {
        let (Some(subject), Some(value), Some(lhs), Some(rhs)) = (
            left.1,
            right.1,
            left.0.try_return_type(),
            right.0.try_return_type(),
        ) else {
            return Ok(None);
        };
        if !op.is_immutable() {
            return Ok(None);
        }
        let cmp = crate::physical_planner::prepare_subject_comparison(op, comparison, lhs, rhs)?;
        match cmp.test(subject, || Ok(value), lhs, rhs, self.eval) {
            Ok(truth) => Ok(Some(truth)),
            Err(physical_expr::Error::MissingInput) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn predicate(&self, p: &query::Predicate) -> Result<Folded, PlanBuildError> {
        use query::{LogicalOperator, Predicate};
        use values::Truth;
        match p {
            Predicate::Logical { operator, operands } if *operator != LogicalOperator::Xor => {
                let stop = if *operator == LogicalOperator::And {
                    Truth::False
                } else {
                    Truth::True
                };
                let mut remaining = None;
                let mut null = false;
                for input in operands {
                    let value = self.check(input)?;
                    match value.truth() {
                        Some(v) if v == stop => return Ok(value),
                        Some(Truth::Unknown) => null = true,
                        Some(_) => (),
                        None => {
                            remaining = Some(if remaining.is_none() {
                                value
                            } else {
                                Folded::Unknown
                            })
                        }
                    }
                }
                return Ok(match (remaining, null) {
                    (Some(_), true) => Folded::Unknown,
                    (Some(value), false) => value,
                    (None, true) => Folded::Constant(ScalarValue::NULL),
                    (None, false) => Folded::Constant(ScalarValue::boolean(stop == Truth::False)),
                });
            }
            Predicate::NullTest {
                operand,
                negated,
                row_width: None,
            } => {
                let input = self.check(operand)?;
                return Ok(if input.non_null() {
                    Folded::Constant(ScalarValue::boolean(*negated))
                } else if matches!(input, Folded::Constant(_)) {
                    Folded::Constant(ScalarValue::boolean(!*negated))
                } else {
                    Folded::NonNull
                });
            }
            // EXISTS can discard an ordinary SELECT list: only its row
            // count matters. Still plan the predicates of the child query.
            Predicate::Exists {
                query: Expr::Subquery { index, .. },
                ..
            } => {
                let query = self
                    .scope
                    .subqueries
                    .get(*index)
                    .ok_or(PlanBuildError::Unsupported)?;
                if query.can_simplify_exists() {
                    Self {
                        scope: query,
                        ..*self
                    }
                    .qualifiers(query, Self::singleton(query))?;
                    return Ok(Folded::Unknown);
                }
            }
            Predicate::Not(value) => {
                let input = self.check(value)?;
                return Ok(match input.truth() {
                    Some(Truth::True) => Folded::Constant(ScalarValue::boolean(false)),
                    Some(Truth::False) => Folded::Constant(ScalarValue::boolean(true)),
                    _ => input,
                });
            }
            Predicate::Truth(value) => return self.check(value),
            Predicate::Compare {
                left,
                right,
                operator,
                comparison_type,
            } if left.depends_on_row() || right.depends_on_row() => {
                // A derived column may reduce to a constant in its own scope.
                let lhs = self.check(left)?.value();
                let rhs = self.check(right)?.value();
                let truth = self.compare(
                    (*operator).into(),
                    *comparison_type,
                    (left, lhs.as_ref()),
                    (right, rhs),
                )?;
                return Ok(match truth {
                    Some(Truth::Unknown) => Folded::Constant(ScalarValue::NULL),
                    Some(v) => Folded::Constant(ScalarValue::boolean(v == Truth::True)),
                    None => {
                        Folded::runtime(matches!(operator, query::ComparisonOperator::BooleanTest))
                    }
                });
            }
            _ => (),
        }
        if !p.any_child(Expr::depends_on_row) && p.is_immutable() {
            if let Ok(program) = crate::physical_planner::PhysicalExprBuilder::standalone(&[]).predicate(p) {
                if let Some(value) = self.fold(&program)? {
                    return Ok(Folded::Constant(value));
                }
            }
        }
        p.try_for_each_child(|v| self.child(v))?;
        Ok(Folded::runtime(matches!(
            p,
            Predicate::NullTest { .. }
                | Predicate::Compare {
                    operator: query::ComparisonOperator::BooleanTest,
                    ..
                }
        )))
    }

    fn child(&self, expr: &Expr) -> Result<(), PlanBuildError> {
        match expr {
            Expr::Column(_)
            | Expr::Literal(_)
            | Expr::Null
            | Expr::Boolean(_)
            | Expr::SignedInteger { .. }
            | Expr::UnsignedInteger { .. }
            | Expr::Parameter(_) => Ok(()),
            _ => self.check(expr).map(|_| ()),
        }
    }

    // A selected constant can simplify its parent as well. Once any
    // earlier arm may win, the value is no longer known at plan time.
    fn simplify(&self, expr: &Expr) -> Result<Folded, PlanBuildError> {
        match expr {
            // Only plan subqueries reached by this expression. A discarded
            // CASE arm or COALESCE tail must not start another planning pass.
            Expr::Subquery { index, .. } => {
                let query = self
                    .scope
                    .subqueries
                    .get(*index)
                    .ok_or(PlanBuildError::Unsupported)?;
                Self {
                    scope: query,
                    ..*self
                }
                .query()?;
            }
            Expr::Case(case) => {
                let mut known = true;
                let mut non_null = true;
                let selector = case
                    .operand
                    .as_ref()
                    .map(|v| self.check(v))
                    .transpose()?
                    .and_then(Folded::value);
                for (index, [condition, result]) in case.arms.iter().enumerate() {
                    let truth = if let Some(input) = &case.operand {
                        let value = self.check(condition)?.value();
                        let op = *case
                            .comparisons
                            .get(index)
                            .ok_or(PlanBuildError::Unsupported)?;
                        self.compare(
                            op,
                            query::ComparisonType::Value,
                            (input, selector.as_ref()),
                            (condition, value),
                        )?
                    } else {
                        self.check(condition)?.truth()
                    };
                    match truth {
                        Some(values::Truth::True) => {
                            let value = self.check(result)?;
                            return Ok(if known {
                                value
                            } else {
                                Folded::runtime(non_null && value.non_null())
                            });
                        }
                        Some(_) => (),
                        None => {
                            known = false;
                            non_null &= self.check(result)?.non_null();
                        }
                    }
                }
                let value = self.check(&case.otherwise)?;
                return Ok(if known {
                    value
                } else {
                    Folded::runtime(non_null && value.non_null())
                });
            }
            Expr::Coalesce { operands, .. } => {
                let mut known = true;
                for operand in operands {
                    match self.check(operand)? {
                        Folded::Constant(v) if v.is_null() => (),
                        value if value.non_null() => {
                            return Ok(if known { value } else { Folded::NonNull })
                        }
                        _ => known = false,
                    }
                }
                return Ok(if known {
                    Folded::Constant(ScalarValue::NULL)
                } else {
                    Folded::Unknown
                });
            }
            Expr::Call {
                function: query::Function::NullIf(op),
                operands,
                ..
            } => {
                let [lhs, rhs] = operands.as_ref() else {
                    return Err(PlanBuildError::Unsupported);
                };
                let left = self.check(lhs)?;
                let right = self.check(rhs)?;
                let strict = match op {
                    query::ComparisonOperator::Catalog(proc) => proc.null_behavior.is_strict(),
                    query::ComparisonOperator::Native(query::Comparison::Eq) => true,
                    _ => false,
                };
                if strict && matches!(right, Folded::Constant(v) if v.is_null()) {
                    return Ok(left);
                }
            }
            Expr::Call {
                function: query::Function::MinMax { .. },
                operands,
                ..
            } => {
                let mut non_null = false;
                for arg in operands {
                    non_null |= self.check(arg)?.non_null();
                }
                return Ok(Folded::runtime(non_null));
            }
            Expr::Predicate(p) => return self.predicate(p),
            _ => expr.try_for_each_child(|child| self.child(child))?,
        }
        Ok(Folded::runtime(matches!(
            expr,
            Expr::Call {
                function: query::Function::ArrayConstructor,
                ..
            }
        )))
    }
}
