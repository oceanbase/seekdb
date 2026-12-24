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

//! Substitute virtual columns only after view definitions have been expanded.
//! The stored query retains its dependency on the generated column itself.
use query::{
    codec::Oid, BoundWrite, Query, RangeTableEntry, SetInput, Source,
    VirtualColumns,
};

type Definition<'a> = (&'a VirtualColumns, Option<query::Var>);

/// Track relation slots, including separate slots for self joins. Ordinary
/// queries without null extension need no flag allocation.
pub fn nullable_inputs(q: &Query<'_>) -> impl Fn(usize) -> bool {
    use query::JoinKind::{Left, Right, Full};
    let mut inputs = Vec::new();
    let mut mark = |slot: usize| {
        if inputs.is_empty() {
            inputs.resize(q.relations.len(), false);
        }
        if let Some(flag) = inputs.get_mut(slot) {
            *flag = true;
        }
    };
    // RETURNING images are null-extended by the writer, outside the join
    // tree. Non-strict virtual expressions still need a presence guard.
    for (slot, entry) in q.relations.iter().enumerate() {
        if matches!(entry, RangeTableEntry::Table(table) if table.returning_image) {
            mark(slot);
        }
    }
    let mut pending = Vec::new();
    for (_, source) in &q.sources.nodes {
        if let Source::Join { left, right, kind, .. } = source {
            if matches!(kind, Right | Full) { pending.push(*left); }
            if matches!(kind, Left | Full) { pending.push(*right); }
        }
    }
    while let Some(id) = pending.pop() {
        match q.sources.get(id) {
            Some(Source::Table(table)) => mark(table.0),
            Some(Source::Join { left, right, .. }) => pending.extend([*left, *right]),
            None => {}
        }
    }
    move |slot| inputs.get(slot).copied().unwrap_or(false)
}

pub fn expand_virtuals<'a>(
    query: &mut Query<'_>,
    tables: impl Iterator<Item = (Oid, Definition<'a>)>,
) {
    let mut definitions: Vec<_> = tables.collect();
    if !definitions.is_empty() {
        definitions.sort_by_key(|(oid, _)| *oid);
        expand(query, &definitions, &mut Vec::new());
    }
}

fn expand<'a>(
    q: &mut Query<'_>,
    definitions: &[(Oid, Definition<'a>)],
    scopes: &mut Vec<Vec<Option<Definition<'a>>>>,
) {
    let nullable = nullable_inputs(q);
    // Only the preserved side can rely on the base table's NOT NULL proof.
    // A virtual column can have a different expression in a partition.
    for predicate in &mut q.filter {
        use query::{ColumnRef, Expr, LogicalOperator, Predicate};
        let Predicate::Logical { operator: LogicalOperator::Or, operands } = predicate else { continue };
        let impossible = |e: &Expr| matches!(e, Expr::Predicate(test) if matches!(test.as_ref(),
            Predicate::NullTest { operand: Expr::Column(ColumnRef::Column(v)), negated: false, row_width: None }
            if !v.generated && !v.column_type.nullable && !nullable(v.relation.0)
                && matches!(q.relations.get(v.relation.0), Some(RangeTableEntry::Table(_)))));
        operands.retain(|e| !impossible(e));
        if operands.len() <= 1 {
            *predicate = match operands.pop() {
                Some(Expr::Predicate(p)) => *p,
                other => Predicate::Truth(other.unwrap_or(Expr::Boolean(false))),
            };
        }
    }
    scopes.push(
        q.relations
            .iter()
            .enumerate()
            .map(|(slot, entry)| {
                let RangeTableEntry::Table(table) = entry else { return None };
                // Stable order keeps the last definition for a repeated OID.
                let end = definitions.partition_point(|(oid, _)| *oid <= table.id);
                let (_, (columns, presence)) = definitions[..end].last().filter(|(oid, _)| *oid == table.id)?;
                Some((*columns, presence.clone().filter(|_| nullable(slot))))
            })
            .collect(),
    );
    let mut replace = |var: query::Var, levels: usize| {
        let scope = scopes.iter().rev().nth(levels)?;
        let (columns, presence) = scope.get(var.relation.0)?.as_ref()?;
        let relation = var.relation;
        let expression = columns.expand(var, levels)?;
        let Some(mut key) = presence.clone() else { return Some(expression) };
        key.relation = relation;
        key.column_type.nullable = true;
        let value = query::ColumnRef::Column(key);
        let guard = if levels == 0 { query::Expr::Column(value) }
            else { query::Expr::OuterColumn { levels, value } };
        Some(query::Expr::Call {
            function: query::Function::NullExtend, return_type: expression.sql_type()?,
            nullable: true, sql: None, operands: vec![guard, expression].into(),
        })
    };
    for target in &mut q.projection {
        target.expression.substitute_columns(&mut replace);
    }
    for predicate in q.filter.iter_mut().chain(&mut q.having) {
        predicate.substitute_columns(&mut replace);
    }
    for (_, source) in &mut q.sources.nodes {
        if let Source::Join { conditions, .. } = source {
            for condition in conditions {
                condition.substitute_columns(&mut replace);
            }
        }
    }
    for key in q
        .order
        .iter_mut()
        .chain(q.grouping.iter_mut().flat_map(|g| &mut g.keys))
    {
        key.expression.substitute_columns(&mut replace);
    }
    for entry in &mut q.relations {
        match entry {
            RangeTableEntry::Derived { query, .. } | RangeTableEntry::View { query, .. } => {
                expand(query, definitions, scopes)
            }
            _ => {}
        }
    }
    for sub in &mut q.subqueries {
        expand(sub, definitions, scopes);
    }
    for cte in &mut q.common_tables {
        expand(&mut cte.query, definitions, scopes);
    }
    if let Some(set) = &mut q.set {
        match &mut set.input {
            SetInput::Compound(branches) => {
                for branch in branches {
                    expand(&mut branch.query, definitions, scopes);
                }
            }
            SetInput::Recursive(branches, _) => {
                for branch in branches.iter_mut() {
                    expand(branch, definitions, scopes);
                }
            }
            SetInput::Values { .. } => {}
        }
    }
    scopes.pop();
}

pub fn expand_write(write: &mut BoundWrite, columns: &VirtualColumns) {
    if columns.is_empty() {
        return;
    }
    let filter = match write {
        BoundWrite::Update {
            assignments,
            filter,
        } => {
            for assignment in assignments {
                for expr in assignment.value.expressions_mut() {
                    columns.expand_row(expr);
                }
            }
            filter
        }
        BoundWrite::Delete { filter } => filter,
        BoundWrite::Insert { .. } => return,
    };
    for predicate in filter {
        predicate.substitute_columns(&mut |v, levels| columns.expand(v, levels));
    }
}
