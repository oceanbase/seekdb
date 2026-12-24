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

mod generated;
mod exists;
mod lateral;
mod derived;
mod product;
pub use generated::{expand_virtuals, expand_write, nullable_inputs};

/// An inline view retains its physical output width. Do not evaluate an
/// invalidated attribute just to fill a slot the consumer never reads.
fn discard_unused_attributes(block: &mut Query<'_>) {
    use query::{ColumnIdentity, ColumnRef};
    let stale = |e: &Expr| matches!(e, Expr::Column(ColumnRef::Column(v))
        if matches!(v.identity, ColumnIdentity::Stale { .. }));
    if !block.relations.iter().any(|r| matches!(r, RangeTableEntry::View { query, .. }
        if query.projection.iter().any(|c| stale(&c.expression)))) { return; }
    let mut needed = std::collections::BTreeSet::new();
    if block.visit_selected_columns(|_, oid, id| {
        if let Some(i) = id { needed.insert((oid, i)); }
        false
    }) { return; }
    for entry in &mut block.relations {
        let RangeTableEntry::View { table, query } = entry else { continue };
        if !query.order.is_empty() || query.grouping.is_some() || query.options.distinct { continue; }
        for (i, target) in query.projection.iter_mut().enumerate() {
            if stale(&target.expression) && !needed.contains(&(table.id, i as u64 + 1)) {
                let Some(ty) = target.sql_type.clone() else { continue };
                target.expression = Expr::Call {
                    function: query::Function::Cast, sql: None, operands: Box::new([Expr::Null]),
                    return_type: ty, nullable: true,
                };
            }
        }
    }
}

pub fn query(block: &mut Query<'_>) {
    discard_unused_attributes(block);
    for child in &mut block.subqueries {
        query(child);
    }
    for definition in &mut block.common_tables {
        query(&mut definition.query);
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
                query(child);
                if let Some(snapshot) = snapshot {
                    expression(snapshot);
                }
            }
            RangeTableEntry::View {
                table,
                query: child,
            } => {
                query(child);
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
                    query(&mut branch.query);
                }
            }
            SetInput::Values { rows, .. } => rows.iter_mut().for_each(expression),
            SetInput::Recursive(branches, _) => branches.iter_mut().for_each(query),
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
    exists::lift(block);
    lateral::pull_up(block);
    derived::push_filters(block);
    product::lift(block);
    // Simple integer equalities supply fixed grouping keys. As in the
    // planner's equivalence-class pass, append these implied restrictions
    // after the ordinary filters. Never move a call with observable effects.
    if block.options.distinct && block.filter.len() > 1 && block.filter.iter().all(|p| {
        let Predicate::Compare { left, right, operator, .. } = p else { return false };
        operator.operation().is_some() && [left, right].iter().all(|e|
            matches!(e, Expr::Column(_) | Expr::SignedInteger { .. } | Expr::UnsignedInteger { .. })
                && e.sql_type().is_some_and(|t| t.is_signed_integer()))
    }) {
        let equality = |p: &Predicate| matches!(p, Predicate::Compare { operator, .. }
            if operator.operation() == Some(query::Comparison::Eq));
        if !block.filter.is_sorted_by_key(equality) {
            let equalities: Vec<_> = block.filter.extract_if(.., |p| equality(p)).collect();
            block.filter.extend(equalities);
        }
    }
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
        match &mut set.input {
            SetInput::Compound(branches) => {
                for branch in branches {
                    expand_block(&mut branch.query, resolve, path)?;
                }
            }
            SetInput::Recursive(branches, _) => {
                // The working relation has no storage of its own. Resolve
                // and authorize the real inputs of both arms as usual.
                for branch in branches.iter_mut() {
                    expand_block(branch, resolve, path)?;
                }
            }
            SetInput::Values { .. } => {}
        }
    }
    Ok(())
}
