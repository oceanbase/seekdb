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

use query::{Expr, LogicalOperator, Predicate, Query, RangeTableEntry, SetInput, Source};

/// Canonicalize expressions in every scope without changing the relation graph.
pub fn normalize(block: &mut Query<'_>) {
    for child in &mut block.subqueries {
        normalize(child);
    }
    for definition in &mut block.common_tables {
        normalize(&mut definition.query);
    }
    for relation in &mut block.relations {
        match relation {
            RangeTableEntry::Table(table) => {
                if let Some(snapshot) = &mut table.snapshot {
                    expression(snapshot);
                }
            }
            RangeTableEntry::Derived {
                query: child,
                snapshot,
                ..
            } => {
                normalize(child);
                if let Some(snapshot) = snapshot {
                    expression(snapshot);
                }
            }
            RangeTableEntry::View {
                table,
                query: child,
            } => {
                normalize(child);
                if let Some(snapshot) = &mut table.snapshot {
                    expression(snapshot);
                }
            }
            RangeTableEntry::Values { cells, .. } => cells.iter_mut().for_each(expression),
            RangeTableEntry::Generator { argument, .. } => expression(argument),
            RangeTableEntry::JsonTable(table) => expression(&mut table.document),
            RangeTableEntry::CommonTable { .. } | RangeTableEntry::WorkingTable { .. } => {}
        }
    }
    if let Some(set) = &mut block.set {
        match &mut set.input {
            SetInput::Compound(branches) => {
                for branch in branches {
                    normalize(&mut branch.query);
                }
            }
            SetInput::Values { rows, .. } => rows.iter_mut().for_each(expression),
            SetInput::Recursive(branches, _) => branches.iter_mut().for_each(normalize),
        }
    }
    for key in block
        .order
        .iter_mut()
        .chain(block.grouping.iter_mut().flat_map(|g| &mut g.keys))
    {
        expression(&mut key.expression);
    }
    if let Some(limit) = &mut block.limit {
        if let Some(count) = &mut limit.count {
            expression(&mut count.expression);
        }
        if let Some(offset) = &mut limit.offset {
            expression(&mut offset.expression);
        }
    }
    conditions(&mut block.filter);
    conditions(&mut block.having);
    for (_, source) in &mut block.sources.nodes {
        if let Source::Join { conditions: on, .. } = source {
            conditions(on);
        }
    }
    for column in &mut block.projection {
        expression(&mut column.expression);
    }
}

/// Normalize the same predicates in a direct write and in a read source.
/// Assignment evaluation and parameter substitution stay with execution.
pub fn normalize_write(write: &mut query::BoundWrite) {
    use query::BoundWrite::*;
    let assignments = |values: &mut [query::Assignment]| {
        for assignment in values {
            for expr in assignment.value.expressions_mut() {
                expression(expr);
            }
        }
    };
    match write {
        Insert(insert) => {
            for row in &mut insert.rows {
                assignments(row);
            }
        }
        Delete(delete) => conditions(&mut delete.filter),
        Update(update) => {
            conditions(&mut update.filter);
            assignments(&mut update.assignments);
        }
    }
}

fn conditions(values: &mut Vec<Predicate>) {
    for value in &mut *values {
        predicate(value);
    }
    if !values.iter().any(conjunction) {
        return;
    }
    // Normalizing BETWEEN can introduce an AND inside another conjunct.
    // Flatten the entire top-level chain in evaluation order in this pass.
    let mut pending = std::mem::take(values);
    pending.reverse();
    while let Some(test) = pending.pop() {
        match test {
            Predicate::Logical {
                operator: LogicalOperator::And,
                operands,
            } => pending.extend(operands.into_iter().rev().map(|operand| match operand {
                Expr::Predicate(test) => *test,
                other => Predicate::Truth(other),
            })),
            other => values.push(other),
        }
    }
}

fn conjunction(value: &Predicate) -> bool {
    matches!(
        value,
        Predicate::Logical {
            operator: LogicalOperator::And,
            ..
        }
    )
}

fn expression(expr: &mut Expr) {
    if let Expr::Predicate(test) = expr {
        predicate(test);
    } else {
        expr.for_each_child_mut(expression);
    }
}

fn predicate(value: &mut Predicate) {
    value.for_each_child_mut(expression);
    if !matches!(
        value,
        Predicate::Membership { .. } | Predicate::Between { .. }
    ) {
        return;
    }
    *value = match std::mem::replace(value, Predicate::Truth(Expr::Null)) {
        Predicate::Membership {
            subject,
            values,
            comparison_type,
            operator,
            negated,
        } => Predicate::membership(subject, values, comparison_type, operator, negated),
        Predicate::Between {
            subject,
            lower,
            upper,
            comparison_types,
            operators,
            negated,
        } => Predicate::between(subject, lower, upper, comparison_types, operators, negated),
        _ => unreachable!(),
    };
}
