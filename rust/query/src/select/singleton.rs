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

//! Evaluate a subquery against its consumer's row when cardinality is known.
//! Returning None leaves the entire expression with the subquery planner.

use super::*;
use crate::{Comparison, ComparisonOperator, ComparisonType, Function, LogicalOperator, SubqueryKind};
use ::sql_types::{SqlType, postgres::routines::Volatility};

/// Read-only inputs for proving scalar expressions. The same expression
/// semantics apply to stored projections and logical Apply operands.
pub trait ScalarSource: Sized {
    fn targets(&self) -> &[TargetEntry<'_>];
    fn predicates(&self) -> &[Predicate];
    fn children(&self) -> &[Self];
    fn singleton_source(&self) -> bool;
    fn ungrouped(&self) -> bool;
    fn rows(&self) -> Option<ScalarRows<'_, Self>>;
}

pub enum ScalarRows<'a, S> {
    Values(&'a [Expr]),
    Union(Vec<&'a S>),
    Other,
}

impl ScalarSource for Query<'_> {
    fn targets(&self) -> &[TargetEntry<'_>] { &self.projection }
    fn predicates(&self) -> &[Predicate] { &self.filter }
    fn children(&self) -> &[Self] { &self.subqueries }
    fn singleton_source(&self) -> bool { self.singleton_source() }
    fn ungrouped(&self) -> bool {
        self.common_tables.is_empty() && self.having.is_empty() && self.order.is_empty()
            && self.grouping.is_none() && self.limit.is_none() && self.lock.is_none()
    }
    fn rows(&self) -> Option<ScalarRows<'_, Self>> {
        let set = self.set.as_ref()?;
        Some(match (&set.input, set.operator) {
            (SetInput::Values { rows, .. }, SetOperator::UnionAll | SetOperator::Union) => ScalarRows::Values(rows),
            (SetInput::Compound(arms), SetOperator::UnionAll | SetOperator::Union) =>
                ScalarRows::Union(arms.iter().map(|arm| &arm.query).collect()),
            _ => ScalarRows::Other,
        })
    }
}

impl Query<'_> {
    pub fn scalar_projection(&self, position: usize) -> Option<Expr> {
        ScalarProjection::project_scalar(self, position)
    }
}

impl<T: ScalarSource> ScalarProjection for T {}

pub trait ScalarProjection: ScalarSource {
    fn project_scalar(&self, position: usize) -> Option<Expr> {
        let mut expr = self.targets().get(position)?.expression.clone();
        self.inline(&mut expr)?;
        Some(expr)
    }

    fn simple_input(&self) -> bool {
        self.singleton_source() && self.ungrouped() && self.rows().is_none()
    }

    fn single_row(&self, width: usize) -> Option<Vec<Expr>> {
        if !self.simple_input() || !self.predicates().is_empty() || self.targets().len() != width {
            return None;
        }
        (0..width).map(|i| rebase(self.project_scalar(i)?)).collect()
    }

    fn inline(&self, expr: &mut Expr) -> Option<()> {
        match expr {
            Expr::Subquery { index, kind: SubqueryKind::Scalar, width: 1, .. } => {
                *expr = self.children().get(*index)?.single_row(1)?.pop()?;
            }
            Expr::Subquery { .. } | Expr::Quantified { .. } => return None,
            Expr::Predicate(p) => match p.as_mut() {
                Predicate::Compare { left, operator, comparison_type, right: Expr::Quantified { query, any } } => {
                    self.inline(left)?;
                    let Expr::Subquery { index, width, kind: SubqueryKind::Set, .. } = query.as_ref() else { return None };
                    let child = self.children().get(*index)?;
                    let subject = std::mem::replace(left, Expr::Null);
                    if let Some(rows) = child.rows() {
                        if *width != 1 || !child.ungrouped() || !child.predicates().is_empty() {
                            return None;
                        }
                        // Membership evaluates the subject once. Preserve the comparison
                        // selected by the binder, including inequality for ALL.
                        let values = match rows {
                            ScalarRows::Values(rows) if child.children().is_empty() =>
                                rows.iter().cloned().map(rebase).collect::<Option<Vec<_>>>()?,
                            ScalarRows::Union(branches) => branches.iter().map(|branch|
                                branch.single_row(1)?.pop()).collect::<Option<Vec<_>>>()?,
                            _ => return None,
                        };
                        if values.is_empty() || values.iter().any(|value| value.sql_type() != query.sql_type()
                            || value.references_outer() || value.exceeds_volatility(Volatility::Stable))
                        {
                            return None;
                        }
                        **p = Predicate::Membership { subject, values, comparison_type: *comparison_type,
                            operator: *operator, negated: !*any };
                    } else {
                        let mut fields = child.single_row(*width)?;
                        if fields.iter().any(|e| e.exceeds_volatility(Volatility::Stable)) { return None; }
                        let (left, right) = match subject {
                            Expr::Row(lhs) if lhs.len() == fields.len() => (record(lhs)?, record(fields)?),
                            other if fields.len() == 1 => (other, fields.pop()?),
                            _ => return None,
                        };
                        **p = Predicate::Compare { left, right, operator: *operator, comparison_type: *comparison_type };
                    }
                }
                Predicate::Exists { query: Expr::Subquery { index, .. }, negated } => {
                    let child = self.children().get(*index)?;
                    if !child.simple_input() || child.targets().iter().any(|item| {
                        let e = &item.expression;
                        e.contains_set_returning_call() || e.contains_aggregate() || e.contains_window()
                    }) { return None; }
                    let operands = child.predicates().iter().map(|test| {
                        let mut e = Expr::Predicate(Box::new(test.clone()));
                        child.inline(&mut e)?;
                        rebase(e)
                    }).collect::<Option<Vec<_>>>()?;
                    let test = if operands.is_empty() { Expr::Boolean(true) }
                        else { Expr::Predicate(Box::new(Predicate::Logical { operator: LogicalOperator::And, operands })) };
                    // WHERE rejects UNKNOWN. EXISTS itself is never NULL.
                    let exists = Predicate::Compare {
                        left: test, right: Expr::Boolean(true), comparison_type: ComparisonType::Value,
                        operator: ComparisonOperator::Native(Comparison::NullSafeEq),
                    };
                    **p = if *negated { Predicate::Not(Expr::Predicate(Box::new(exists))) } else { exists };
                }
                _ => p.try_for_each_child_mut(|arg| self.inline(arg).ok_or(())).ok()?,
            },
            _ => expr.try_for_each_child_mut(|arg| self.inline(arg).ok_or(())).ok()?,
        }
        Some(())
    }
}

fn record(fields: Vec<Expr>) -> Option<Expr> {
    let layout = fields.iter().enumerate()
        .map(|(i, field)| (format!("f{}", i + 1), field.sql_type().unwrap_or(SqlType::NULL))).collect();
    Some(Expr::Call {
        function: Function::Record, operands: fields.into(), return_type: SqlType::anonymous_record(layout)?,
        sql: None, nullable: false,
    })
}

fn rebase(mut expr: Expr) -> Option<Expr> {
    if expr.contains_aggregate() || expr.contains_window() || expr.contains_set_returning_call() {
        return None;
    }
    // The composite itself carries a scope, independently of
    // its field references (even a zero-column row has one).
    fn rebase_records(expr: &mut Expr, local: &mut bool) {
        if let Expr::Call { function: Function::WholeRow(_, levels), .. } = expr {
            if *levels == 0 { *local = true; } else { *levels -= 1; }
        }
        expr.for_each_child_mut(|child| rebase_records(child, local));
    }
    let mut local = false;
    rebase_records(&mut expr, &mut local);
    expr.substitute_columns(&mut |var, levels| {
        local |= levels == 0;
        let value = ColumnRef::Column(var);
        Some(if levels == 1 { Expr::Column(value) }
            else { Expr::OuterColumn { value, levels: levels.checked_sub(1)? } })
    });
    if local { return None; }
    Some(expr)
}
