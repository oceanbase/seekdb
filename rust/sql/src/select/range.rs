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

//! Plan constant range predicates after binding, never while saving a view.
//! See PostgreSQL rangetypes.c: find_simplified_clause and build_bound_expr.
use query::{
    ComparisonOperator, ComparisonType, Expr, Function, Literal, LiteralForm, LogicalOperator,
    Predicate,
};
use sql_types::{
    postgres::{
        builtins::procedure as proc,
        range::{parse_range, Range},
        routines::routine,
        Comparison,
    },
    Oid,
};
use std::ops::Bound::{self, Excluded, Included, Unbounded};
use values::ScalarValue;
use variables::SessionSettings;

pub(super) fn simplify(
    resolver: catalog::Resolver<'_, '_>,
    session: Option<(&SessionSettings, i64)>,
    query: &mut query::Query<'_>,
) {
    let context = Support { resolver, session };
    for pred in query.filter.iter_mut().chain(&mut query.having) {
        pred.for_each_child_mut(|e| context.rewrite(e));
    }
    for item in &mut query.projection {
        context.rewrite(&mut item.expression);
    }
}

struct Support<'s, 'p, 'a> {
    resolver: catalog::Resolver<'s, 'p>,
    session: Option<(&'a SessionSettings, i64)>,
}

impl Support<'_, '_, '_> {
    fn rewrite(&self, e: &mut Expr) {
        let Expr::Call {
            function: Function::Procedure(proc),
            operands,
            ..
        } = e
        else {
            return;
        };
        let [left, right] = &mut operands[..] else {
            return;
        };
        let (span, item) = match proc.oid {
            proc::ELEM_CONTAINED_BY_RANGE => (right, left),
            proc::RANGE_CONTAINS_ELEM => (left, right),
            _ => {
                // Canonical constants also make the index operand available to access planning.
                if proc::signature(proc.oid).is_some_and(|s| {
                    s.args().contains(&Oid::ANY_RANGE) || s.args().contains(&Oid::ANY_MULTIRANGE)
                }) {
                    self.fold(left);
                    self.fold(right);
                }
                return;
            }
        };
        let Some(raw) = self.fold(span) else { return };
        let oid = span.return_type().oid();
        let Some(subtype) = span.return_type().range_subtype() else {
            return;
        };
        let Ok(r) = parse_range(&raw) else { return };
        let pattern = subtype == Oid::TEXT
            && self.resolver.range_opclass(oid).ok().flatten() == Some(catalog::TEXT_PATTERN_OPS);
        if !pattern && !oid.is_range() {
            return;
        }
        if let Some(simpler) = simplify_bounds(item, r, subtype, pattern) {
            *e = simpler;
        }
    }

    // Only fold literal constructors. A nonconstant input, a failed conversion
    // or a NULL range must keep its original evaluation and diagnostics.
    fn fold(&self, expr: &mut Expr) -> Option<String> {
        let ty = expr.try_return_type()?.clone();
        let family = ty.oid().range_family();
        let subtype = family.map(|f| f.subtype).or_else(|| ty.range_subtype())?;
        if !subtype.is_builtin() {
            return None;
        }
        let datum = match &*expr {
            Expr::Call {
                function, operands, ..
            } if matches!(function, Function::RangeConstructor(_))
                || matches!(function,Function::Procedure(p) if proc::signature(p.oid).is_some_and(|def|def.result.is_range())) =>
            {
                let args = operands
                    .iter()
                    .map(|v| self.constant(v))
                    .collect::<Option<Vec<_>>>()?;
                sql_function::construct_range(ty.oid(), subtype, &args).ok()?
            }
            _ if family.is_some() => self.constant(expr)?,
            _ => return None,
        };
        let raw = std::str::from_utf8(datum.as_bytes().ok()??)
            .ok()?
            .to_owned();
        if family.is_some() {
            *expr = Expr::Literal(Box::new(Literal {
                bytes: raw.as_bytes().into(),
                return_type: ty,
                form: LiteralForm::Text,
            }));
        }
        Some(raw)
    }

    // Range casts and constructor bounds must use the same DateStyle and
    // TimeZone as execution. Leave other calendar expressions for the executor.
    fn constant(&self, expr: &Expr) -> Option<ScalarValue> {
        let ty = expr.try_return_type()?;
        if !ty.oid().is_calendar_range()
            && !matches!(ty.oid(), Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ)
        {
            return super::constant_value(expr);
        }
        match expr {
            Expr::Literal(_) | Expr::Null => super::constant_value(expr),
            Expr::Call { function: Function::Cast, operands, .. } => match &operands[..] {
                [Expr::Null] => Some(ScalarValue::NULL),
                [Expr::Literal(lit)] if matches!(lit.form, LiteralForm::Text) => {
                    let (settings, transaction) = self.session?;
                    let text = std::str::from_utf8(&lit.bytes).ok()?;
                    crate::temporal::Input::new(settings, transaction).parse(text, ty).ok()
                }
                _ => None,
            },
            _ => None,
        }
    }
}

fn simplify_bounds(item: &Expr, r: Range<String>, ty: Oid, pattern: bool) -> Option<Expr> {
    // A constant result discards the element entirely. Even an immutable
    // expression can throw, and a strict containment operator must see NULL.
    let clock = matches!(item, Expr::StatementTimestamp { .. } | Expr::Call {
        function: Function::Procedure(query::ProcedureRef { oid: proc::CURRENT_DATE, .. }),
        ..
    });
    let (lower, upper) = match r {
        Range::Empty => return clock.then_some(Expr::Boolean(false)),
        Range::Span { lower: Unbounded, upper: Unbounded } => {
            return clock.then_some(Expr::Boolean(true));
        }
        Range::Span { lower, upper } => (lower, upper),
    };
    // Two comparisons would evaluate the element twice.
    if lower != Unbounded && upper != Unbounded && !clock
        && !matches!(item, Expr::Column(_) | Expr::Parameter(_) | Expr::Literal(_))
    {
        return None;
    }
    let mut tests = Vec::new();
    for (is_lower, b) in [(true, lower), (false, upper)] {
        let op = match (is_lower, &b) {
            (_, Bound::Unbounded) => continue,
            (true, Included(_)) => Comparison::Ge,
            (true, Excluded(_)) => Comparison::Gt,
            (false, Included(_)) => Comparison::Le,
            (false, Excluded(_)) => Comparison::Lt,
        };
        let (Included(raw) | Excluded(raw)) = b else {
            continue;
        };
        let bound = if pattern {
            Expr::Literal(Box::new(Literal {
                bytes: raw.into_bytes().into(),
                form: LiteralForm::Text,
                return_type: ty.sql_type(),
            }))
        } else if matches!(ty, Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ) {
            let n = physical_expr::postgres_input(raw, ty, -1).ok()?.as_i64().ok()??;
            Expr::Literal(Box::new(Literal {
                bytes: n.to_le_bytes().into(),
                form: LiteralForm::Temporal,
                return_type: ty.sql_type(),
            }))
        } else {
            return None;
        };
        let operator = if pattern {
            let oid = match op {
                Comparison::Ge => proc::TEXT_PATTERN_GE,
                Comparison::Gt => proc::TEXT_PATTERN_GT,
                Comparison::Le => proc::TEXT_PATTERN_LE,
                Comparison::Lt => proc::TEXT_PATTERN_LT,
                _ => return None,
            };
            ComparisonOperator::Catalog(routine(oid)?.into())
        } else {
            ComparisonOperator::Native(op)
        };
        tests.push(Expr::Predicate(Box::new(Predicate::Compare {
            operator,
            comparison_type: ComparisonType::Value,
            left: item.clone(),
            right: bound,
        })));
    }
    if tests.len() == 1 {
        tests.pop()
    } else {
        Some(Expr::Predicate(Box::new(Predicate::Logical {
            operator: LogicalOperator::And,
            operands: tests,
        })))
    }
}
