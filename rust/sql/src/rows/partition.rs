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

//! Extract necessary scan conditions without changing the row filter.
//! Unbound or row-dependent values never stand in for execution parameters.
use catalog::partition::{Datum, RestrictionKey, ScanBound, ScanBranch};
use query::{BoundParameter, Expr, LogicalOperator, Predicate};
use sql_types::postgres::{Comparison, Oid};
use values::ScalarValue;

type Branches<'a> = Vec<ScanBranch<'a>>;

// Distributing AND over OR must not cause exponential planning work.
// Discard an oversized conjunct, or the whole disjunction if any arm is unknown.
const MAX_BRANCHES: usize = 32;

pub(super) fn branches<'a>(filters: &'a [Predicate], parameters: &[ScalarValue]) -> Branches<'a> {
    combine(false, filters.iter().map(|p| extract(p, parameters)))
}

fn combine<'a>(any: bool, parts: impl Iterator<Item = Branches<'a>>) -> Branches<'a> {
    let mut result = Branches::new();
    for mut next in parts {
        if any {
            if next.is_empty() || result.len() + next.len() > MAX_BRANCHES {
                return Vec::new();
            }
            result.append(&mut next);
        } else if result.is_empty() {
            result = next;
        } else if let [term] = next.as_slice() {
            for branch in &mut result {
                branch.equal.extend_from_slice(&term.equal);
                branch.bounds.extend_from_slice(&term.bounds);
            }
        } else if !next.is_empty() && result.len() * next.len() <= MAX_BRANCHES {
            let mut product = Vec::new();
            for left in &result {
                for right in &next {
                    let mut branch = left.clone();
                    branch.equal.extend_from_slice(&right.equal);
                    branch.bounds.extend_from_slice(&right.bounds);
                    product.push(branch);
                }
            }
            result = product;
        }
    }
    result
}

fn extract<'a>(predicate: &'a Predicate, parameters: &[ScalarValue]) -> Branches<'a> {
    match predicate {
        Predicate::Logical { operator, operands } if *operator != LogicalOperator::Xor => combine(
            *operator == LogicalOperator::Or,
            operands.iter().map(|term| match term {
                Expr::Predicate(test) => extract(test, parameters),
                _ => boolean(term, true, false),
            }),
        ),
        Predicate::Truth(Expr::Predicate(test)) => extract(test, parameters),
        Predicate::Truth(value @ Expr::Call { .. }) => array_equalities(value).unwrap_or_default(),
        Predicate::Truth(value) => boolean(value, true, false),
        Predicate::Not(Expr::Predicate(test)) => {
            let Predicate::Compare {
                left,
                operator,
                right: Expr::Boolean(expected),
                ..
            } = test.as_ref()
            else {
                return Vec::new();
            };
            match optimizer::access::key_comparison(*operator) {
                Some(Comparison::Eq) => boolean(left, !expected, false),
                Some(Comparison::Ne) => boolean(left, *expected, false),
                Some(Comparison::NullSafeEq) => boolean(left, !expected, true),
                _ => Vec::new(),
            }
        }
        Predicate::Not(value) => boolean(value, false, false),
        Predicate::NullTest {
            operand,
            negated,
            row_width: None,
        } if operand.depends_on_row() => {
            let key = RestrictionKey {
                expression: operand,
                collation: None,
            };
            let mut branch = ScanBranch::default();
            if *negated {
                branch.bounds.push((key, ScanBound::NotNull));
            } else {
                branch.equal.push((key, Datum::Null));
            }
            vec![branch]
        }
        Predicate::Compare {
            left,
            right,
            operator,
            ..
        } => comparison(left, right, *operator, parameters),
        Predicate::Between {
            subject,
            lower,
            upper,
            operators,
            negated,
            ..
        } => combine(
            *negated,
            operators.iter().zip([lower, upper]).map(|(op, bound)| {
                if op.cast.is_some() {
                    return Vec::new();
                }
                comparison(subject, bound, op.operator, parameters)
            }),
        ),
        Predicate::Membership {
            subject,
            values,
            operator,
            negated,
            ..
        } if values.len() <= MAX_BRANCHES => combine(
            !negated,
            values
                .iter()
                .map(|value| comparison(subject, value, *operator, parameters)),
        ),
        _ => Vec::new(),
    }
}

// NOT (x = true) rejects NULL, but x IS NOT TRUE admits it.
fn boolean(expression: &Expr, expected: bool, or_null: bool) -> Branches<'_> {
    if !expression.depends_on_row() || expression.sql_type().is_none_or(|ty| ty.oid() != Oid::BOOL)
    {
        return Vec::new();
    }
    let key = RestrictionKey {
        expression,
        collation: None,
    };
    let mut branches = vec![equality(key, Datum::Number(i64::from(expected)))];
    if or_null {
        branches.push(equality(key, Datum::Null));
    }
    branches
}

fn equality(key: RestrictionKey<'_>, value: Datum) -> ScanBranch<'_> {
    ScanBranch {
        equal: vec![(key, value)],
        bounds: Vec::new(),
    }
}

// The binder represents = ANY as ArrayMember, and = ALL with the scalar
// comparison procedure. Only immutable arrays with native equality qualify.
fn array_equalities(expr: &Expr) -> Option<Branches<'_>> {
    use query::{ComparisonOperator, Function};
    let Expr::Call {
        function, operands, ..
    } = expr
    else {
        return None;
    };
    let [first, second] = operands.as_ref() else {
        return None;
    };
    let (expression, array, all) = match function {
        Function::ArrayMember => (second, first, false),
        Function::ArrayComparison { procedure, all }
            if optimizer::access::key_comparison(ComparisonOperator::Catalog(*procedure))
                == Some(Comparison::Eq) =>
        {
            (first, second, *all)
        }
        _ => return None,
    };
    let ty = array.try_return_type()?.oid();
    let element = ty.array_element()?;
    if !expression.depends_on_row()
        || !matches!(
            (expression.sql_type()?.oid(), element),
            (Oid::VARCHAR | Oid::TEXT, Oid::VARCHAR | Oid::TEXT)
        )
    {
        return None;
    }
    let key = RestrictionKey {
        expression,
        collation: query::input_collation(operands),
    };
    let value = crate::select::constant_value(array)?;
    let mut values = Vec::new();
    if let Some(bytes) = value.as_bytes().ok()? {
        sql_types::postgres::Array::visit(std::str::from_utf8(bytes).ok()?, ty, |item| {
            if values.len() == MAX_BRANCHES {
                return None;
            }
            values.push(
                item.map(|text| Datum::Text(text.as_bytes().to_vec()))
                    .unwrap_or(Datum::Null),
            );
            Some(())
        })?;
        if all && values.is_empty() {
            return Some(Vec::new());
        }
    }
    // Empty ANY, a NULL array, or ALL with a NULL element cannot be TRUE.
    // NULL elements in ANY contribute no matching rows.
    if values.is_empty() {
        values.push(Datum::Null);
    }
    Some(combine(
        !all,
        values
            .into_iter()
            .map(|value| restriction(key, Comparison::Eq, value)),
    ))
}

fn comparison<'a>(
    left: &'a Expr,
    right: &'a Expr,
    operator: query::ComparisonOperator,
    parameters: &[ScalarValue],
) -> Branches<'a> {
    use Comparison::*;
    let Some(mut comparison) = optimizer::access::key_comparison(operator) else {
        return Vec::new();
    };
    if comparison == NullSafeEq {
        return match right {
            Expr::Boolean(expected) => boolean(left, *expected, false),
            _ => Vec::new(),
        };
    }
    let (key, constant) = if left.depends_on_row() {
        (left, right)
    } else {
        comparison = match comparison {
            Gt => Lt,
            Ge => Le,
            Lt => Gt,
            Le => Ge,
            other => other,
        };
        (right, left)
    };
    let Some(value) = datum(key, constant, parameters) else {
        return Vec::new();
    };
    let key = RestrictionKey {
        expression: key,
        collation: query::input_collation([left, right]),
    };
    restriction(key, comparison, value)
}

fn restriction(key: RestrictionKey<'_>, comparison: Comparison, value: Datum) -> Branches<'_> {
    use Comparison::*;
    if comparison == Eq && value != Datum::Null {
        return vec![equality(key, value)];
    }
    let bound = |comparison, value| ScanBranch {
        equal: Vec::new(),
        bounds: vec![(key, ScanBound::Compare(comparison, value))],
    };
    if comparison == Ne {
        vec![bound(Lt, value.clone()), bound(Gt, value)]
    } else {
        vec![bound(comparison, value)]
    }
}

pub(super) fn datum(key: &Expr, constant: &Expr, parameters: &[ScalarValue]) -> Option<Datum> {
    if !key.depends_on_row() || constant.depends_on_row() {
        return None;
    }
    let column = key.sql_type()?;
    let input = constant.sql_type()?;
    // sql_type() reports the generic text input for a string literal, but
    // its resolved return type identifies a blank-padded comparison.
    // Only the SQL integer family compares across widths as a single i64
    // domain. Date/time and object identifiers also use integer storage.
    let integer = |oid| matches!(oid, Oid::INT2 | Oid::INT4 | Oid::INT8);
    let text = |oid| matches!(oid, Oid::TEXT | Oid::VARCHAR);
    let compatible = column == input
        || integer(column.oid()) && integer(input.oid())
        || text(column.oid()) && text(input.oid())
        || column.oid() == Oid::BPCHAR && constant.try_return_type()?.oid() == Oid::BPCHAR;
    if !compatible {
        return None;
    }
    match constant {
        Expr::Parameter(
            BoundParameter::Prepare { index, .. } | BoundParameter::Value { index, .. },
        ) => Datum::from_value(parameters.get(*index)?).ok(),
        _ => Datum::from_value(&crate::select::constant_value(constant)?).ok(),
    }
}
