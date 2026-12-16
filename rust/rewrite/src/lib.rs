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

use query::{Expr, Predicate, Query, LogicalOperator, Source};

mod generated;
pub use generated::{expand_virtuals, expand_write};

pub fn query(block: &mut Query<'_>) {
    if let Some(query::SetInput::Compound(branches)) = block.set.as_deref_mut().map(|set| &mut set.input) {
        for branch in branches { query(&mut branch.query); }
    }
    for child in &mut block.subqueries { query(child); }
    for definition in &mut block.common_tables { query(&mut definition.query); }
    for relation in &mut block.relations {
        if let query::RangeTableEntry::Derived { query: child, .. }
        | query::RangeTableEntry::View { query: child, .. } = relation
        {
            query(child);
        }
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
                    Expr::Predicate(test) => *test,
                    other => Predicate::Truth(other),
                }));
            }
            other => rewritten.push(other),
        }
    }
    *values = rewritten;
}

fn expression(expr: &mut Expr) {
    match expr {
        Expr::Predicate(expr) => predicate(expr),
        Expr::Call { operands, .. } => operands.iter_mut().for_each(expression),
        Expr::Arithmetic(expr) => {
            expression(&mut expr.left);
            expression(&mut expr.right);
        }
        Expr::Negate(expr) => expression(expr),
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
            let raw = std::mem::replace(value, Predicate::Truth(Expr::Null));
            *value = match raw {
                Predicate::Membership {
                    mut subject,
                    mut values,
                    comparison_type,
                    operator,
                    negated,
                } => {
                    expression(&mut subject);
                    values.iter_mut().for_each(expression);
                    Predicate::membership(subject, values, comparison_type, operator, negated)
                }
                Predicate::Between {
                    mut subject,
                    mut lower,
                    mut upper,
                    comparison_types,
                    operators,
                    negated,
                } => {
                    expression(&mut subject);
                    expression(&mut lower);
                    expression(&mut upper);
                    Predicate::between(subject, lower, upper, comparison_types, operators, negated)
                }
                _ => unreachable!(),
            };
        }
        _ => {}
    }
}

/// Expand each range-table entry independently, keeping the outer scope
/// and projection intact. Siblings may reference the same view.
pub fn expand<E>(
    block: &mut Query<'_>,
    resolve: &mut impl FnMut(
        &query::RelationRef<'_>,
        &[query::codec::Oid],
    ) -> Result<Option<Box<Query<'static>>>, E>,
) -> Result<(), E> {
    expand_block(block, resolve, &mut Vec::new())
}

fn expand_block<E>(
    block: &mut Query<'_>,
    resolve: &mut impl FnMut(
        &query::RelationRef<'_>,
        &[query::codec::Oid],
    ) -> Result<Option<Box<Query<'static>>>, E>,
    path: &mut Vec<query::codec::Oid>,
) -> Result<(), E> {
    use query::{RangeTableEntry as Entry, SetInput};
    for mut entry in std::mem::take(&mut block.relations) {
        match &mut entry {
            Entry::Table(table) => {
                if let Some(mut child) = resolve(table, path)? {
                    path.push(table.id);
                    expand_block(&mut child, resolve, path)?;
                    path.pop();
                    let Entry::Table(table) = entry else {
                        unreachable!()
                    };
                    entry = Entry::View {
                        table,
                        query: child,
                    };
                }
            }
            Entry::Derived { query, .. } => expand_block(query, resolve, path)?,
            _ => {}
        }
        block.relations.push(entry);
    }
    for child in &mut block.subqueries {
        expand_block(child, resolve, path)?;
    }
    for cte in &mut block.common_tables {
        expand_block(&mut cte.query, resolve, path)?;
    }
    if let Some(set) = &mut block.set {
        if let SetInput::Compound(branches) = &mut set.input {
            for branch in branches {
                expand_block(&mut branch.query, resolve, path)?;
            }
        }
    }
    Ok(())
}
