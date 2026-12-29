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
use crate::{ExpressionEvaluator, LogicalOperator, RowProbe, ScalarProbe, Statistics, SubqueryTest};
use query::{ComparisonOperator, Expr, Function, Literal, LiteralForm, Predicate};
use sql_types::Oid;
use values::ScalarValue;

fn evaluate(
    expr: &Expr,
    params: &[ScalarValue],
    evaluator: &dyn ExpressionEvaluator,
) -> Option<ScalarValue> {
    if !expr.uses_parameter() {
        return evaluator.constant_value(expr);
    }
    if params.is_empty() || expr.depends_on_row() || !expr.is_immutable() {
        return None;
    }
    evaluator.try_evaluate(expr, params)
}

// A strict function with a constant NULL argument returns NULL even
// when its other arguments depend on the current row.
fn null_subject(expr: &Expr, params: &[ScalarValue], evaluator: &dyn ExpressionEvaluator) -> bool {
    if !expr.depends_on_row() {
        return evaluate(expr, params, evaluator).is_some_and(|v| v.is_null());
    }
    matches!(expr, Expr::Call {function: Function::Procedure(p), operands, ..}
        if p.null_behavior.is_strict() && operands.iter().any(|e| null_subject(e, params, evaluator)))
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

fn cells(child: &LogicalOperator<'_>) -> Option<Vec<Expr>> {
    use LogicalOperator::*;
    let Inline { input, lateral: false, common_table: false, view: None, .. } = child else {
        return None;
    };
    projected_values(input)
}

fn projected_values(input: &LogicalOperator<'_>) -> Option<Vec<Expr>> {
    use LogicalOperator::*;
    let Project { input, columns, .. } = input else {
        return None;
    };
    if columns.len() != 1 {
        return None;
    }
    match input.as_ref() {
        Values { cells } => Some(cells.clone()),
        Set { values: true, branches, .. } => branches.iter().map(|(branch, _)| {
            let Project { input, columns, .. } = branch else { return None };
            let [value] = columns.as_slice() else { return None };
            matches!(input.as_ref(), OneRow).then(|| value.expression.clone())
        }).collect(),
        _ => None,
    }
}

/// The plan cache decides whether a fresh parameter sample is useful.
/// Only a custom plan may retain a value supplied by this invocation.
#[derive(Clone, Copy)]
pub struct Parameters<'a> {
    pub values: &'a [ScalarValue],
    pub prefer_generic: &'a dyn Fn(f64) -> bool,
}

/// Parameter-dependent folding is restricted to the main scan. A subquery
/// inside a VALUES cell retains its independent evaluation boundary.
pub(super) fn specialize<C: Statistics>(
    mut node: &mut LogicalOperator<'_>,
    catalog: &C,
    parameters: Parameters<'_>,
) -> Result<Option<f64>, C::Error> {
    use LogicalOperator::*;
    while let Order { input, .. } | Distinct { input, .. } | Limit { input, .. }
        | Page { input, .. } | Project { input, .. } | Aggregate { input, .. }
        | Window { input, .. } = node
    {
        node = input;
    }
    fold(node, Some(parameters), catalog)
}

pub(super) fn simplify<C: Statistics>(
    node: &mut LogicalOperator<'_>,
    catalog: &C,
) -> Result<(), C::Error> {
    use LogicalOperator::*;
    match node {
        // A test with siblings can only fold while its original WHERE
        // position is known. Here the test must be the only restriction.
        Project { input, .. } | Aggregate { input, .. } | Window { input, .. } => {
            fold(input, None, catalog)?;
        }
        ScalarApply { probes, .. } | FunctionScan { probes, .. } | Join { on_probes: probes, .. } => {
            simplify_probes(probes, catalog.evaluator());
        }
        _ => {}
    }
    Ok(())
}

fn simplify_probes(
    probes: &mut [(usize, ScalarProbe<'_>)],
    evaluator: &dyn ExpressionEvaluator,
) {
    for (_, probe) in probes {
        if let ScalarProbe::Rows(rows) = probe {
            simplify_probes(&mut rows.children, evaluator);
            fold_probe(rows, evaluator);
        }
    }
}

// Nested WHERE tests use an array probe so UNKNOWN remains observable in
// the surrounding expression. Substitute only the array, keeping the
// comparison and its evaluation site. The owning probe can then go away.
fn fold_probe(rows: &mut RowProbe<'_>, evaluator: &dyn ExpressionEvaluator) -> Option<()> {
    let [(id, ScalarProbe::Query {
        kind: query::SubqueryKind::Array,
        independent: true,
        input,
    })] = rows.children.as_slice() else { return None };
    let [Predicate::Truth(Expr::Call {
        function: Function::ArrayComparison { .. },
        operands, ..
    }) | Predicate::Not(Expr::Call {
        function: Function::ArrayMember,
        operands, ..
    }) | Predicate::Truth(Expr::Call {
        function: Function::ArrayMember,
        operands, ..
    })] = rows.predicates.as_mut_slice() else { return None };
    let [a, b] = operands.as_mut() else { return None };
    let (array, subject) = match (&*a, &*b) {
        (Expr::Subquery { .. }, _) => (a, b),
        (_, Expr::Subquery { .. }) => (b, a),
        _ => return None,
    };
    let Expr::Subquery { index, kind: query::SubqueryKind::Array, return_type: Some(ty), .. } = array else {
        return None;
    };
    fn probe_ref(expr: &Expr) -> bool {
        matches!(expr, Expr::Subquery { .. }) || expr.any_child(probe_ref)
    }
    if index != id || probe_ref(subject) || probe_ref(&rows.target.expression)
        || rows.order.iter().any(|key| probe_ref(&key.expression)) {
        return None;
    }
    let element = ty.builtin()?.array_element()?;
    let items = projected_values(input)?;
    *array = constant_array(element, items, &[], evaluator)?;
    rows.children.clear();
    Some(())
}

fn fold<C: Statistics>(
    node: &mut LogicalOperator<'_>,
    parameters: Option<Parameters<'_>>,
    catalog: &C,
) -> Result<Option<f64>, C::Error> {
    use LogicalOperator::*;
    let SubqueryFilter { test, outer, inner, negated, predicates, .. } = node else {
        return Ok(None);
    };
    let sample = match (parameters, outer.as_ref()) {
        (Some(parameters), Scan { table, .. }) => Some((parameters, table)),
        (Some(_), _) => return Ok(None),
        (None, _) => None,
    };
    let Some(items) = cells(inner) else { return Ok(None) };
    // The cache records this choice even if the comparison cannot fold.
    let (cost, values) = if let Some((parameters, table)) = sample {
        let rows = catalog.analyzed_rows(table)?.unwrap_or(1000.);
        let estimate = crate::physical_planner::scan::prepared::sequential_cost(f64::from(rows));
        if (parameters.prefer_generic)(estimate) {
            return Ok(None);
        }
        (Some(estimate), parameters.values)
    } else {
        (None, &[][..])
    };
    if *negated || !predicates.is_empty() {
        return Ok(None);
    }
    let Some(condition) = comparison(test, items, values, catalog.evaluator()) else {
        return Ok(None);
    };
    let input = std::mem::replace(outer.as_mut(), OneRow);
    *node = match condition {
        Expr::Boolean(true) => input,
        expr => Filter { input: Box::new(input), predicates: vec![Predicate::Truth(expr)] },
    };
    Ok(cost)
}

pub(super) fn sibling_condition(
    test: &SubqueryTest,
    inner: &LogicalOperator<'_>,
    has_parents: bool,
    evaluator: &dyn ExpressionEvaluator,
) -> Option<Expr> {
    let SubqueryTest::Quantified { left, .. } = test else { return None };
    if !has_parents && left.depends_on_row() {
        return None;
    }
    comparison(test, cells(inner)?, &[], evaluator)
}

fn comparison(
    test: &SubqueryTest,
    items: Vec<Expr>,
    params: &[ScalarValue],
    evaluator: &dyn ExpressionEvaluator,
) -> Option<Expr> {
    let SubqueryTest::Quantified {
        left,
        operator: ComparisonOperator::Catalog(procedure),
        right: Expr::Column(query::ColumnRef::Column(column)),
        any,
    } = test else {
        return None;
    };
    let element = column.column_type.sql_type.builtin()?;
    if !matches!(
        element,
        Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::FLOAT4 | Oid::FLOAT8 | Oid::TEXT | Oid::NAME
    ) || left.is_volatile()
        || procedure.operator.is_none()
    {
        return None;
    }
    let literal = constant_array(element, items, params, evaluator)?;
    if procedure.null_behavior.is_strict()
        && left.is_immutable()
        && null_subject(left, params, evaluator)
    {
        return Some(Expr::Boolean(false));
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
    Some(match evaluate(&test, params, evaluator).and_then(|v| v.truth().ok()) {
        Some(result) => Expr::Boolean(matches!(result, values::Truth::True)),
        None => test,
    })
}

fn constant_array(
    element: Oid,
    items: Vec<Expr>,
    params: &[ScalarValue],
    evaluator: &dyn ExpressionEvaluator,
) -> Option<Expr> {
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
    array_literal(element, items, params, evaluator)
}

fn array_literal(
    element: Oid,
    items: Vec<Expr>,
    params: &[ScalarValue],
    evaluator: &dyn ExpressionEvaluator,
) -> Option<Expr> {
    let return_type = element.array_type()?.sql_type();
    let array = Expr::Call {
        function: Function::ArrayConstructor,
        operands: items.into(),
        return_type: return_type.clone(),
        nullable: false,
        sql: None,
    };
    let bytes = evaluate(&array, params, evaluator)?.into_bytes().ok()?;
    let literal = Expr::Literal(Box::new(Literal {
        bytes: bytes.to_vec().into_boxed_slice(),
        return_type,
        form: LiteralForm::Text,
    }));
    Some(literal)
}

/// A list of integer constants compared with the same built-in equality
/// as a positive semi join can use the array comparison directly.
pub(in crate::logical_optimizer) fn points(
    p: &Predicate,
    operator: ComparisonOperator,
    subject: &Expr,
    evaluator: &dyn ExpressionEvaluator,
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
    let literal = array_literal(element, values.clone(), &[], evaluator)?;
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
