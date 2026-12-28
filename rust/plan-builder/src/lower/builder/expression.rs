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

//! Bind probes after their physical child layouts have been chosen.

use expression_builder::{resolved_type, PhysicalExprBuilder, PlanBuildError};
use physical_expr::{PhysicalExpr, PhysicalExprKind};
use query::{ComparisonType, Expr, Predicate};
use sql_types::Oid;
use std::sync::Arc;

pub(crate) fn subquery<'a>(
    builder: &mut PhysicalExprBuilder<'a>,
    columns: &'a [u64],
    predicates: &[Predicate],
    test: &optimizer::SubqueryTest,
) -> Result<(Vec<Arc<PhysicalExpr>>, physical_plan::SubqueryTest), PlanBuildError> {
    use physical_plan::SubqueryTest;
    let left = match test {
        optimizer::SubqueryTest::Quantified {
            left: Expr::Row(fields),
            ..
        } => fields
            .iter()
            .map(|field| builder.expression(field))
            .collect::<Result<Vec<_>, _>>()?,
        optimizer::SubqueryTest::Quantified { left, .. } => vec![builder.expression(left)?],
        _ => Vec::new(),
    };
    builder.with_inner(columns, |builder, outer_width| {
        let membership = builder.integer_correlation(predicates, outer_width);
        let local = predicates
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                (p.is_immutable() && !p.any_child(Expr::references_outer)).then_some(i)
            })
            .collect();
        let predicates = predicates
            .iter()
            .map(|p| builder.predicate(p))
            .collect::<Result<Vec<_>, _>>()?;
        let test = match test {
            optimizer::SubqueryTest::Exists { negated } => SubqueryTest::Exists {
                negated: *negated,
                membership,
                local,
                outer_width,
            },
            optimizer::SubqueryTest::Quantified {
                operator,
                right: Expr::Row(fields),
                any,
                ..
            } => {
                // The binder verifies a common routine or native field comparisons.
                // Combine nullable booleans before ANY/ALL examines each inner row.
                if fields.len() != left.len() {
                    return Err(PlanBuildError::Unsupported);
                }
                use query::Comparison::{Eq, Ge, Gt, Le, Lt, Ne};
                let mut pair = None;
                let comparison = match operator.operation() {
                    Some(op @ (Eq | Ne)) => {
                        let mut pairs = Vec::with_capacity(fields.len());
                        let mut slots = Vec::new();
                        let hashable = fields.len() == 2
                            && predicates.is_empty()
                            && optimizer::access::key_comparison(*operator)
                                == Some(if *any { Eq } else { Ne });
                        for (lhs, field) in left.into_iter().zip(fields) {
                            let rhs = builder.expression(field)?;
                            if hashable
                                && lhs.result_type().is_signed_integer()
                                && rhs.result_type().is_signed_integer()
                            {
                                if let Some((l, r)) = lhs.input_slot().zip(rhs.input_slot()) {
                                    if l.0 < outer_width && r.0 >= outer_width {
                                        slots
                                            .push((l, physical_expr::InputSlot(r.0 - outer_width)));
                                    }
                                }
                            }
                            let cmp =
                                builder.compare(*operator, ComparisonType::Value, lhs, rhs)?;
                            pairs.push(PhysicalExprBuilder::build(cmp, Oid::BOOL.sql_type())?);
                        }
                        pair = slots.try_into().ok();
                        let kind = if op == Eq {
                            PhysicalExprKind::And(pairs)
                        } else {
                            PhysicalExprKind::Or(pairs)
                        };
                        PhysicalExprBuilder::build(kind, Oid::BOOL.sql_type())?
                    }
                    Some(op @ (Lt | Le | Gt | Ge))
                        if optimizer::access::key_comparison(*operator) == Some(op) =>
                    {
                        // Only equal, non-null leading fields pass control
                        // to the next field. In particular, NULL in a later
                        // column cannot change an already decided ordering.
                        let mut tail = None;
                        for (lhs, field) in left.into_iter().zip(fields).rev() {
                            let rhs = builder.expression(field)?;
                            for term in [&lhs, &rhs] {
                                if term.input_slot().is_none()
                                    || !term.result_type().is_signed_integer()
                                {
                                    return Err(PlanBuildError::Unsupported);
                                }
                            }
                            let compare = |test| {
                                PhysicalExprBuilder::build(
                                    PhysicalExprKind::NativeCompare(
                                        test,
                                        None,
                                        lhs.clone(),
                                        rhs.clone(),
                                    ),
                                    Oid::BOOL.sql_type(),
                                )
                            };
                            let current = compare(op)?;
                            tail = Some(match tail {
                                None => current,
                                Some(next) => PhysicalExprBuilder::build(
                                    PhysicalExprKind::Case {
                                        selector: None,
                                        arms: vec![(compare(Eq)?, next)],
                                        otherwise: Some(current),
                                        text_type: None,
                                    },
                                    Oid::BOOL.sql_type(),
                                )?,
                            });
                        }
                        tail.ok_or(PlanBuildError::Unsupported)?
                    }
                    _ => return Err(PlanBuildError::Unsupported),
                };
                SubqueryTest::Quantified {
                    comparison,
                    any: *any,
                    text: None,
                    floating: None,
                    pair,
                    membership: None,
                }
            }
            optimizer::SubqueryTest::Quantified {
                operator,
                right,
                left: lhs,
                any,
            } => {
                let integer = |expr: &Expr| {
                    matches!(
                        expr.sql_type().and_then(|t| t.builtin()),
                        Some(Oid::INT2 | Oid::INT4 | Oid::INT8)
                    )
                };
                let independent = predicates.is_empty()
                    && optimizer::access::key_comparison(*operator)
                        == Some(if *any {
                            sql_types::postgres::Comparison::Eq
                        } else {
                            sql_types::postgres::Comparison::Ne
                        })
                    && integer(lhs)
                    && integer(right);
                let right = match right {
                    Expr::OutputRef { index, .. } if index.0 < columns.len() => {
                        PhysicalExprBuilder::build(
                            PhysicalExprKind::Input(physical_expr::InputSlot(
                                outer_width + index.0,
                            )),
                            resolved_type(right)?,
                        )?
                    }
                    _ => builder.expression(right)?,
                };
                let [left] = left.try_into().map_err(|_| PlanBuildError::Unsupported)?;
                let membership = if independent {
                    let width = outer_width;
                    left.input_slot()
                        .zip(right.input_slot())
                        .and_then(|(l, r)| {
                            (l.0 < width && r.0 >= width)
                                .then(|| (l, physical_expr::InputSlot(r.0 - width)))
                        })
                } else {
                    None
                };
                let comparison = PhysicalExprBuilder::build(
                    builder.compare(*operator, ComparisonType::Value, left, right)?,
                    Oid::BOOL.sql_type(),
                )?;
                SubqueryTest::Quantified {
                    comparison,
                    any: *any,
                    text: None,
                    floating: None,
                    pair: None,
                    membership,
                }
            }
        };
        Ok((predicates, test))
    })
}

pub(crate) fn integer_lookup(
    builder: &mut PhysicalExprBuilder<'_>,
    predicates: &[Predicate],
    target: &Expr,
    width: usize,
    first_only: bool,
) -> Option<physical_plan::ProbeKind> {
    use sql_types::postgres::routines::Volatility;
    let [Predicate::Compare {
        operator,
        left,
        right,
        ..
    }] = predicates
    else {
        return None;
    };
    if optimizer::access::key_comparison(*operator) != Some(sql_types::postgres::Comparison::Eq) {
        return None;
    }
    if ![left, right, target].iter().all(|expr| {
        matches!(
            expr.sql_type().and_then(|t| t.builtin()),
            Some(Oid::INT2 | Oid::INT4 | Oid::INT8)
        )
    }) {
        return None;
    }
    let (key, column) = if left.references_outer() {
        (left, right)
    } else {
        (right, left)
    };
    if !key.references_outer() || key.exceeds_volatility(Volatility::Immutable) {
        return None;
    }
    let local =
        |slot: physical_expr::InputSlot| slot.0.checked_sub(width).map(physical_expr::InputSlot);
    let inner = local(builder.expression(column).ok()?.input_slot()?)?;
    let output = local(builder.expression(target).ok()?.input_slot()?)?;
    let key = builder.expression(key).ok()?;
    let mut outside = true;
    key.visit_inputs(&mut |slot| outside &= slot.0 < width);
    outside.then_some(physical_plan::ProbeKind::IntegerLookup {
        key,
        inner,
        output,
        first_only,
    })
}
