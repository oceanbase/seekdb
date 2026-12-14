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

//! Normalize bound predicates and expressions before logical planning.

use binding::bound::{BoundExpr, BoundPredicate, BoundQuery, LogicalOperator, Source};

pub fn query(block: &mut BoundQuery<'_>) {
    for child in &mut block.subqueries { query(child); }
    for definition in &mut block.common_tables { query(&mut definition.query); }
    for relation in &mut block.relations {
        if let binding::bound::BoundRelation::Derived { query: child, .. } = relation { query(child); }
    }
    conditions(&mut block.filter);
    for (_, source) in &mut block.sources.nodes {
        if let Source::Join { conditions: on, .. } = source {
            conditions(on);
        }
    }
    for column in &mut block.projection {
        expression(&mut column.expression);
    }
}

fn conditions(values: &mut Vec<BoundPredicate>) {
    let mut rewritten = Vec::with_capacity(values.len());
    for mut value in std::mem::take(values) {
        predicate(&mut value);
        match value {
            BoundPredicate::Logical {
                operator: LogicalOperator::And,
                operands,
            } => {
                rewritten.extend(operands.into_iter().map(|operand| match operand {
                    BoundExpr::Predicate(test) => *test,
                    other => BoundPredicate::Truth(other),
                }));
            }
            other => rewritten.push(other),
        }
    }
    *values = rewritten;
}

fn expression(expr: &mut BoundExpr) {
    match expr {
        BoundExpr::Predicate(expr) => predicate(expr),
        BoundExpr::Arithmetic(expr) => {
            expression(&mut expr.left);
            expression(&mut expr.right);
        }
        BoundExpr::Negate(expr) => expression(expr),
        _ => {}
    }
}

fn predicate(value: &mut BoundPredicate) {
    match value {
        BoundPredicate::Compare { left, right, .. } => {
            expression(left);
            expression(right);
        }
        BoundPredicate::NullTest { operand, .. }
        | BoundPredicate::Not(operand)
        | BoundPredicate::Truth(operand) => expression(operand),
        BoundPredicate::Logical { operands, .. } => operands.iter_mut().for_each(expression),
        BoundPredicate::Membership { .. } | BoundPredicate::Between { .. } => {
            let raw = std::mem::replace(value, BoundPredicate::Truth(BoundExpr::Null));
            *value = match raw {
                BoundPredicate::Membership {
                    mut subject,
                    mut values,
                    comparison_type,
                    negated,
                } => {
                    expression(&mut subject);
                    values.iter_mut().for_each(expression);
                    BoundPredicate::membership(subject, values, comparison_type, negated)
                }
                BoundPredicate::Between {
                    mut subject,
                    mut lower,
                    mut upper,
                    comparison_types,
                    negated,
                } => {
                    expression(&mut subject);
                    expression(&mut lower);
                    expression(&mut upper);
                    BoundPredicate::between(subject, lower, upper, comparison_types, negated)
                }
                _ => unreachable!(),
            };
        }
        _ => {}
    }
}
