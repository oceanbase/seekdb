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

//! Turn an immutable, single-valued FROM function into a one-row
//! projection. Keep an outer join's nullable projection at the join.
use crate::{ExpressionEvaluator, JoinScope, LogicalOperator, SubqueryTest};
use query::{ColumnIdentity, ColumnRef, Expr, JoinKind, Predicate, TargetEntry};
use sql_types::postgres::routines::Volatility;
use std::borrow::Cow;

fn evaluate(input: &LogicalOperator<'_>, evaluator: &dyn ExpressionEvaluator) -> Option<Expr> {
    let LogicalOperator::FunctionScan {
        columns,
        argument: Expr::Call { sql: Some(def), operands, return_type, .. },
        ordinality: false,
        cast: false,
        probes,
        ..
    } = input else { return None };
    if !probes.is_empty() || columns.len() != 1
        || !return_type.is_signed_integer()
        || return_type.is_domain()
        || def.volatility != Volatility::Immutable
        || def.returns_set
        || !def.notices.is_empty()
        || !operands.iter().all(|arg| evaluator.constant_value(arg).is_some())
    {
        return None;
    }
    // The bound inline expression already enforces the function's strictness,
    // argument mapping, and error-context requirements.
    let body = def.inline(operands)?;
    let value = evaluator.constant_integer(&body)?;
    let length = value.to_string().len() as i16;
    let result = Expr::SignedInteger {
        value,
        length,
        precision: length - i16::from(value < 0),
    };
    (result.sql_type()?.oid() == return_type.oid()).then_some(result)
}

// A derived table may expose the single function field under its own alias.
fn scalar(input: &LogicalOperator<'_>, evaluator: &dyn ExpressionEvaluator) -> Option<Expr> {
    use LogicalOperator::*;
    if let Inline { common_table: false, view: None, lateral: false, input, .. } = input {
        let Project { input, columns, .. } = input.as_ref() else { return None };
        let [field] = columns.as_slice() else { return None };
        let Expr::Column(ColumnRef::Column(column)) = &field.expression else { return None };
        if column.relation.0 == 0 && matches!(column.identity, ColumnIdentity::Output(i) if i.0 == 0) {
            return evaluate(input, evaluator);
        }
        return None;
    }
    evaluate(input, evaluator)
}

fn single<'sql>(input: &mut LogicalOperator<'sql>, expression: Expr) {
    use LogicalOperator::*;
    let FunctionScan { columns, alias, .. } = input else { return };
    let name: Cow<'sql, [u8]> = Cow::Owned(columns[0].clone());
    let target = TargetEntry {
        sql_type: expression.sql_type(),
        expression,
        source_name: name.clone(),
        original_name: None,
        display_name: name,
        from_star: false,
        explicit_alias: true,
        parameter_template: None,
    };
    *input = Inline {
        input: Box::new(Project {
            join_scope: JoinScope::Fixed,
            input: Box::new(OneRow),
            columns: vec![target],
            final_outputs: Vec::new(),
        }),
        name: alias.to_vec(),
        alias: std::mem::take(alias).into_owned(),
        column_aliases: std::mem::take(columns).into_iter().map(Cow::Owned).collect(),
        lateral: false,
        common_table: false,
        view: None,
        row_presence: false,
        schema: Vec::new(),
    };
}

// A subquery containing exactly one literal row has the same truth value
// for ANY and ALL. Never discard a coercion or a correlated expression.
fn comparison(node: &LogicalOperator<'_>) -> Option<Predicate> {
    use LogicalOperator::*;
    let SubqueryFilter { inner, test, predicates, negated: false, .. } = node else { return None };
    if !predicates.is_empty() { return None }
    let SubqueryTest::Quantified {
        left: left @ Expr::Column(_),
        operator,
        right: Expr::Column(ColumnRef::Column(column)),
        ..
    } = test.as_ref() else { return None };
    let Inline { input, common_table: false, view: None, lateral: false, .. } = inner.as_ref()
        else { return None };
    let Project { input, columns, .. } = input.as_ref() else { return None };
    let [target] = columns.as_slice() else { return None };
    if !matches!(input.as_ref(), OneRow)
        || !matches!(target.expression, Expr::SignedInteger { .. })
        || target.expression.sql_type().as_ref() != Some(&column.column_type.sql_type)
    {
        return None;
    }
    Some(Predicate::Compare {
        operator: *operator,
        comparison_type: query::ComparisonType::Value,
        left: left.clone(),
        right: target.expression.clone(),
    })
}

// Eliminate the source only when all references can be substituted. An
// outer join must still null-extend the singleton on a non-matching row.
fn remove(
    node: &mut LogicalOperator<'_>,
    order: &[query::SortKey],
    evaluator: &dyn ExpressionEvaluator,
) -> Option<()> {
    use LogicalOperator::*;
    let Project { input, columns, join_scope, .. } = node else { return None };
    let source = match input.as_ref() {
        Filter { input, .. } => input.as_ref(),
        SubqueryFilter { outer, .. } => outer.as_ref(),
        other => other,
    };
    let (value, index) = match source {
        Join { left, right, kind: JoinKind::Inner, lock: None, on_probes, .. }
            if matches!(left.as_ref(), Scan { lock: None, .. }) && on_probes.is_empty() =>
                (scalar(right, evaluator)?, 1),
        FunctionScan { .. } | Inline { .. } if !matches!(input.as_ref(), Filter { .. } | SubqueryFilter { .. }) =>
            (scalar(source, evaluator)?, 0),
        _ => return None,
    };
    // A hidden sort key still binds against the original FROM layout.
    let mut needed = 0;
    for key in order {
        super::eliminate::require(&key.expression, &mut needed);
    }
    if needed > index {
        return None;
    }
    if !columns.iter().all(|p| {
        matches!(p.expression, Expr::Column(ColumnRef::Column(_)) | Expr::SignedInteger { .. })
            || matches!(&p.expression, Expr::Call { .. } if !p.expression.depends_on_row())
    }) {
        return None;
    }
    let mut filters = match input.as_ref() {
        Filter { predicates, .. } => predicates.clone(),
        SubqueryFilter { .. } => vec![comparison(input)?],
        _ => Vec::new(),
    };
    if let Join { conditions, .. } = source {
        filters.extend_from_slice(conditions);
    }
    if filters
        .iter()
        .any(|p| !matches!(p, Predicate::Compare { .. }))
    {
        return None;
    }
    let mut valid = true;
    let mut replace = |v: query::Var, level: usize| {
        if level != 0 || v.relation.0 != index {
            return None;
        }
        if !matches!(v.identity,ColumnIdentity::Output(i) if i.0==0) {
            valid = false;
            return None;
        }
        Some(value.clone())
    };
    let targets = columns
        .iter()
        .map(|p| {
            let mut e = p.expression.clone();
            e.substitute_columns(&mut replace);
            e
        })
        .collect::<Vec<_>>();
    for p in &mut filters {
        p.substitute_columns(&mut replace);
        if let Predicate::Compare {
            left,
            right,
            operator,
            ..
        } = p
        {
            if matches!(left, Expr::SignedInteger { .. })
                && matches!(right, Expr::Column(_))
                && left.sql_type() == right.sql_type()
                && operator.operation() == Some(query::Comparison::Eq)
            {
                std::mem::swap(left, right);
            }
        }
    }
    if !valid {
        return None;
    }
    for (p, e) in columns.iter_mut().zip(targets) {
        p.expression = e;
    }
    let source = match input.as_mut() {
        Filter { input, .. } | SubqueryFilter { outer: input, .. } => input.as_mut(),
        other => other,
    };
    let single = match source {
        Join { left, .. } => std::mem::replace(left.as_mut(), OneRow),
        _ => OneRow,
    };
    **input = if filters.is_empty() {
        single
    } else {
        Filter { input: Box::new(single), predicates: filters }
    };
    *join_scope = JoinScope::Fixed;
    Some(())
}

pub(super) fn fold(
    node: &mut LogicalOperator<'_>,
    order: &[query::SortKey],
    evaluator: &dyn ExpressionEvaluator,
) {
    match node {
        LogicalOperator::Project { .. } => { remove(node, order, evaluator); }
        LogicalOperator::FunctionScan { .. } => {
            if let Some(value) = evaluate(node, evaluator) {
                single(node, value);
            }
        }
        _ => {}
    }
}
