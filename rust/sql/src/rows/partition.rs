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
                _ => Vec::new(),
            }),
        ),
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
        return Vec::new();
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
    let Some(value) = datum(key, constant, parameters, comparison) else {
        return Vec::new();
    };
    let key = RestrictionKey {
        expression: key,
        collation: query::input_collation([left, right]),
    };
    if comparison == Eq && value != Datum::Null {
        return vec![ScanBranch {
            equal: vec![(key, value)],
            bounds: Vec::new(),
        }];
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

pub(super) fn datum(
    key: &Expr,
    constant: &Expr,
    parameters: &[ScalarValue],
    comparison: Comparison,
) -> Option<Datum> {
    if !key.depends_on_row() || constant.depends_on_row() {
        return None;
    }
    let column = key.sql_type()?;
    let input = constant.sql_type()?;
    // sql_type() reports the generic text input for a string literal, but
    // its resolved return type identifies a blank-padded comparison.
    let compatible = column == input
        || column.oid() == Oid::TEXT && matches!(input.oid(), Oid::TEXT | Oid::VARCHAR)
        || column.oid() == Oid::BPCHAR && constant.try_return_type()?.oid() == Oid::BPCHAR
        || comparison != Comparison::Eq
            && (column.is_signed_integer() && input.is_signed_integer()
                || column.oid() == Oid::VARCHAR && matches!(input.oid(), Oid::VARCHAR | Oid::TEXT));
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
