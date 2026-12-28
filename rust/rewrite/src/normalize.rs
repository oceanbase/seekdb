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

// A column of a null-extended base tuple is itself null-extended. Project
// the column directly before the whole-row presence marker is introduced.
// Do not discard other fields of arbitrary ROW expressions.
fn selected_field(expr: &Expr) -> Option<Expr> {
    use query::{ColumnRef, Function};
    let inlined;
    let field = if let Expr::Call { sql: Some(def), operands, .. } = expr {
        if def.language.is_procedural() || !matches!(operands.as_ref(),
            [Expr::Call { function: Function::WholeRow(_, 0), .. }]) {
            return None;
        }
        inlined = def.inline(operands)?;
        &inlined
    } else { expr };
    let Expr::Call { function: Function::Field(slot), operands, return_type, .. } = field
        else { return None };
    let [Expr::Call { function: Function::WholeRow(id, 0), operands: columns, .. }] = operands.as_ref()
        else { return None };
    let value = columns.get(*slot)?;
    if !columns.iter().all(|v| matches!(v, Expr::Column(ColumnRef::Column(c)) if c.relation == *id))
        || value.try_return_type()? != return_type || expr.try_return_type()? != return_type {
        return None;
    }
    Some(value.clone())
}

fn expression(expr: &mut Expr) {
    if let Some(column) = selected_field(expr) {
        *expr = column;
        return;
    }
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
