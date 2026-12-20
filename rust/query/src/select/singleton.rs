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

impl Query<'_> {
    pub fn scalar_projection(&self, position: usize) -> Option<Expr> {
        let mut expr = self.projection.get(position)?.expression.clone();
        self.inline(&mut expr)?;
        Some(expr)
    }

    /// A correlated scalar SELECT without a FROM or a row filter can
    /// be evaluated directly against each candidate row in the frame.
    /// Uncorrelated SELECTs must retain their once-per-query evaluation.
    pub fn inline_window_subqueries(&mut self) {
        if self.subqueries.is_empty() { return; }
        let mut replaced = Vec::new();
        for (index, target) in self.projection.iter_mut().enumerate() {
            let Expr::Window(window) = &mut target.expression else { continue };
            for (position, arg) in window.arguments.iter_mut().enumerate() {
                let Expr::Subquery { index: child, kind: SubqueryKind::Scalar, width: 1, .. } = arg
                    else { continue };
                let Some(query) = self.subqueries.get(*child) else { continue };
                if !query.projection.first().is_some_and(|p| p.expression.references_outer()) {
                    continue;
                }
                if let Some(value) = query.single_row(1).and_then(|mut values| values.pop()) {
                    replaced.push((index, position, std::mem::replace(arg, value)));
                }
            }
        }
        if replaced.is_empty() { return; }
        // Probe numbers are local to the block. Avoid renumbering probes
        // belonging to other expressions when only part can be inlined.
        fn has_probe(expr: &Expr) -> bool {
            matches!(expr, Expr::Subquery { .. }) || expr.any_child(has_probe)
        }
        if self.any_local(&mut has_probe) {
            for (index, position, original) in replaced {
                if let Expr::Window(window) = &mut self.projection[index].expression {
                    window.arguments[position] = original;
                }
            }
        } else {
            self.subqueries.clear();
        }
    }

    fn simple_input(&self) -> bool {
        self.singleton_source() && self.common_tables.is_empty() && self.having.is_empty()
            && self.order.is_empty() && self.grouping.is_none() && self.limit.is_none()
            && self.lock.is_none() && self.set.is_none()
    }

    fn single_row(&self, width: usize) -> Option<Vec<Expr>> {
        if !self.simple_input() || !self.filter.is_empty() || self.projection.len() != width {
            return None;
        }
        (0..width).map(|i| rebase(self.scalar_projection(i)?)).collect()
    }

    fn inline(&self, expr: &mut Expr) -> Option<()> {
        match expr {
            Expr::Subquery { index, kind: SubqueryKind::Scalar, width: 1, .. } => {
                *expr = self.subqueries.get(*index)?.single_row(1)?.pop()?;
            }
            Expr::Subquery { .. } | Expr::Quantified { .. } => return None,
            Expr::Predicate(p) => match p.as_mut() {
                Predicate::Compare { left, operator, comparison_type, right: Expr::Quantified { query, any } } => {
                    self.inline(left)?;
                    let Expr::Subquery { index, width, kind: SubqueryKind::Set, .. } = query.as_ref() else { return None };
                    let child = self.subqueries.get(*index)?;
                    let subject = std::mem::replace(left, Expr::Null);
                    if let Some(set) = child.set.as_deref() {
                        if !matches!(set.operator, SetOperator::UnionAll | SetOperator::Union)
                            || *width != 1 || child.limit.is_some() || !child.order.is_empty()
                            || !child.common_tables.is_empty() || !child.filter.is_empty()
                            || child.grouping.is_some() || !child.having.is_empty() || child.lock.is_some()
                        {
                            return None;
                        }
                        // Membership evaluates the subject once. Preserve the comparison
                        // selected by the binder, including inequality for ALL.
                        let values = match &set.input {
                            SetInput::Values { rows, .. } if child.subqueries.is_empty() =>
                                rows.iter().cloned().map(rebase).collect::<Option<Vec<_>>>()?,
                            SetInput::Compound(branches) => branches.iter().map(|branch|
                                branch.query.single_row(1)?.pop()).collect::<Option<Vec<_>>>()?,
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
                    let child = self.subqueries.get(*index)?;
                    if !child.simple_input() || child.projection.iter().any(|item| {
                        let e = &item.expression;
                        e.contains_set_returning_call() || e.contains_aggregate() || e.contains_window()
                    }) { return None; }
                    let operands = child.filter.iter().map(|test| {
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
