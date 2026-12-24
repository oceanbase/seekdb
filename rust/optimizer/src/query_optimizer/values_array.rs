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

//! Evaluate an immutable one-column VALUES input once. Keep its resolved
//! comparison procedure, including cross-type operators and SQL NULLs.
use query::{ComparisonOperator, Expr, Function, Literal, LiteralForm, Predicate, Query, SetInput};
use sql_types::Oid;
use values::ScalarValue;

fn evaluate(expr: &Expr, params: &[ScalarValue]) -> Option<ScalarValue> {
    if !expr.uses_parameter() {
        return super::constant_value(expr);
    }
    if params.is_empty() || expr.depends_on_row() || !expr.is_immutable() {
        return None;
    }
    let program = crate::physical_planner::build_row_expression(expr, &[]).ok()?;
    physical_plan::expression::with_standalone_context(|eval| program.evaluate_with_values(&[], params, eval)).ok()
}

// A strict function with a constant NULL argument returns NULL even
// when its other arguments depend on the current row.
fn null_subject(expr: &Expr, params: &[ScalarValue]) -> bool {
    if !expr.depends_on_row() {
        return evaluate(expr, params).is_some_and(|v| v.is_null());
    }
    matches!(expr, Expr::Call {function: Function::Procedure(p), operands, ..}
        if p.null_behavior.is_strict() && operands.iter().any(|e| null_subject(e, params)))
}

fn bind_text(expr: &mut Expr, params: &[ScalarValue]) {
    if let Expr::Parameter(
        query::BoundParameter::Value {
            index,
            parameter_type: ty,
        }
        | query::BoundParameter::Prepare {
            index,
            sql_type: Some(ty),
        },
    ) = expr
    {
        if ty.builtin() == Some(Oid::TEXT) {
            if let Some(raw) = params.get(*index).and_then(|v| v.as_bytes().ok().flatten()) {
                *expr = Expr::Literal(Box::new(Literal {
                    form: LiteralForm::Text,
                    bytes: raw.into(),
                    return_type: ty.clone(),
                }));
            }
        }
    } else {
        expr.for_each_child_mut(|e| bind_text(e, params));
    }
}

fn cells(child: &Query<'_>) -> Option<Vec<Expr>> {
    if !child.options.values_list
        || child.projection.len() != 1
        || child.limit.is_some()
        || !child.order.is_empty()
        || !child.common_tables.is_empty()
        || !child.subqueries.is_empty()
        || !child.filter.is_empty()
        || child.lock.is_some()
        || !child.relations.is_empty()
    {
        return None;
    }
    match &child.set.as_ref()?.input {
        SetInput::Values { rows, .. } => Some(rows.clone()),
        SetInput::Compound(branches) => branches
            .iter()
            .map(|b| {
                let q = &b.query;
                if !q.relations.is_empty()
                    || !q.subqueries.is_empty()
                    || q.set.is_some()
                    || !q.filter.is_empty()
                    || q.grouping.is_some()
                    || q.limit.is_some()
                    || !q.order.is_empty()
                    || !q.common_tables.is_empty()
                {
                    return None;
                }
                let [value] = q.projection.as_slice() else {
                    return None;
                };
                Some(value.expression.clone())
            })
            .collect(),
        _ => None,
    }
}

// Preserve the outer VALUES boundary: even an inner constant subquery
// may not be evaluated while constructing the containing array.
pub(super) fn plan(q: &mut Query<'_>) {
    fold(q, &[]);
    for child in &mut q.subqueries {
        plan(child);
    }
    if let Some(SetInput::Compound(branches)) = q.set.as_deref_mut().map(|s| &mut s.input) {
        for branch in branches {
            plan(&mut branch.query);
        }
    }
}

pub fn fold(q: &mut Query<'_>, params: &[ScalarValue]) -> Option<()> {
    let [child] = q.subqueries.as_slice() else {
        return None;
    };
    let [Predicate::Compare {
        left,
        operator: ComparisonOperator::Catalog(procedure),
        right: Expr::Quantified { query, any },
        ..
    }] = q.filter.as_slice()
    else {
        return None;
    };
    let Expr::Subquery {
        index: 0,
        width: 1,
        return_type: Some(ty),
        ..
    } = query.as_ref()
    else {
        return None;
    };
    let element = ty.builtin()?;
    if !matches!(
        element,
        Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::FLOAT4 | Oid::FLOAT8 | Oid::TEXT | Oid::NAME
    ) || left.is_volatile()
        || procedure.operator.is_none()
    {
        return None;
    }
    let items = cells(child)?;
    if items.is_empty()
        || items.iter().any(|e| {
            e.references_outer()
                || e.contains_set_returning_call()
                || e.contains_aggregate()
                || e.contains_window()
                || (params.is_empty() && e.uses_parameter())
                || e.depends_on_row()
        })
    {
        return None;
    }
    let literal = array_literal(element, items, params)?;
    if procedure.null_behavior.is_strict() && left.is_immutable() && null_subject(left, params) {
        q.filter[0] = Predicate::Truth(Expr::Boolean(false));
        q.subqueries.clear();
        return Some(());
    }
    let mut subject = left.clone();
    if !params.is_empty() {
        bind_text(&mut subject, params);
    }
    let test = Expr::Call {
        function: Function::ArrayComparison {
            procedure: *procedure,
            all: !*any,
        },
        operands: vec![subject, literal].into(),
        return_type: Oid::BOOL.sql_type(),
        nullable: true,
        sql: None,
    };
    // A constant qualification need not inspect the heap. Only TRUE
    // survives WHERE, including when a NULL element makes the test UNKNOWN.
    match evaluate(&test, params).and_then(|v| v.truth().ok()) {
        Some(values::Truth::True) => q.filter.clear(),
        Some(_) => q.filter[0] = Predicate::Truth(Expr::Boolean(false)),
        None => q.filter[0] = Predicate::Truth(test),
    }
    q.subqueries.clear();
    Some(())
}

fn array_literal(element: Oid, items: Vec<Expr>, params: &[ScalarValue]) -> Option<Expr> {
    let return_type = element.array_type()?.sql_type();
    let array = Expr::Call {
        function: Function::ArrayConstructor,
        operands: items.into(),
        return_type: return_type.clone(),
        nullable: false,
        sql: None,
    };
    let bytes = evaluate(&array, params)?.into_bytes().ok()?;
    let literal = Expr::Literal(Box::new(Literal {
        bytes: bytes.to_vec().into_boxed_slice(),
        return_type,
        form: LiteralForm::Text,
    }));
    Some(literal)
}

/// A list of integer constants compared with the same built-in equality
/// as a positive semi join can use the array comparison directly.
pub(super) fn points(
    p: &Predicate,
    operator: ComparisonOperator,
    subject: &Expr,
) -> Option<Predicate> {
    let Predicate::Membership {
        operator: op,
        subject: key,
        values,
        negated: false,
        ..
    } = p
    else {
        return None;
    };
    let ComparisonOperator::Catalog(procedure) = operator else {
        return None;
    };
    if *op != operator
        || crate::access::key_comparison(operator) != Some(query::Comparison::Eq)
        || !matches!((key,subject),(Expr::Column(query::ColumnRef::Column(x)),Expr::Column(query::ColumnRef::Column(y))) if x.identity==y.identity)
        || !values
            .iter()
            .all(|v| matches!(v, Expr::SignedInteger { .. }))
    {
        return None;
    }
    let element = key.sql_type()?.builtin()?;
    let literal = array_literal(element, values.clone(), &[])?;
    Some(Predicate::Truth(Expr::Call {
        function: Function::ArrayComparison {
            procedure,
            all: false,
        },
        operands: vec![subject.clone(), literal].into(),
        return_type: Oid::BOOL.sql_type(),
        nullable: true,
        sql: None,
    }))
}
