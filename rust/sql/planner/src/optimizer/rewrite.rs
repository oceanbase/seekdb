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

use bound_statement::{Expression, LogicalOperator, BoundQuery, Predicate, Source};

pub(crate) fn query(query: &mut BoundQuery<'_>) {
    conditions(&mut query.filter);
    for (_, source) in &mut query.sources.nodes {
        if let Source::Join { conditions: on, .. } = source {
            conditions(on);
        }
    }
    for column in &mut query.projection {
        expression(&mut column.expression);
    }
}

fn conditions(values: &mut Vec<Predicate>) {
    let mut rewritten = Vec::with_capacity(values.len());
    for mut value in std::mem::take(values) {
        predicate(&mut value);
        match value {
            Predicate::Logical {
                operator: LogicalOperator::And,
                operands,
            } => {
                rewritten.extend(operands.into_iter().map(|operand| match operand {
                    Expression::Predicate(test) => *test,
                    other => Predicate::Truth(other),
                }));
            }
            other => rewritten.push(other),
        }
    }
    *values = rewritten;
}

fn expression(expr: &mut Expression) {
    match expr {
        Expression::Predicate(expr) => predicate(expr),
        Expression::Arithmetic(expr) => {
            expression(&mut expr.left);
            expression(&mut expr.right);
        }
        Expression::Negate(expr) => expression(expr),
        _ => {}
    }
}

fn predicate(value: &mut Predicate) {
    match value {
        Predicate::Compare { left, right, .. } => {
            expression(left);
            expression(right);
        }
        Predicate::NullTest { operand, .. }
        | Predicate::Not(operand)
        | Predicate::Truth(operand) => expression(operand),
        Predicate::Logical { operands, .. } => operands.iter_mut().for_each(expression),
        Predicate::Membership { .. } | Predicate::Between { .. } => {
            let raw = std::mem::replace(value, Predicate::Truth(Expression::Null));
            *value = match raw {
                Predicate::Membership {
                    mut subject,
                    mut values,
                    comparison_type,
                    negated,
                } => {
                    expression(&mut subject);
                    values.iter_mut().for_each(expression);
                    Predicate::membership(subject, values, comparison_type, negated)
                }
                Predicate::Between {
                    mut subject,
                    mut lower,
                    mut upper,
                    comparison_types,
                    negated,
                } => {
                    expression(&mut subject);
                    expression(&mut lower);
                    expression(&mut upper);
                    Predicate::between(subject, lower, upper, comparison_types, negated)
                }
                _ => unreachable!(),
            };
        }
        _ => {}
    }
}
