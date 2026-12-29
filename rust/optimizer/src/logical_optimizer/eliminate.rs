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

//! Eliminate an unused right scan only when the ON keys prove at most one match.
//! Keep removed bindings in the plan so authorization is finalized exactly once.

use super::block::{Block, require};
use super::scopes::Catalog;
use crate::{LogicalOperator, ScanBinding, Statistics};
use query::{ColumnIdentity, ColumnRef, Expr, JoinKind, Predicate, RelationIndex};

pub(super) fn equality_keys(on: &[Predicate], i: &RelationIndex) -> Vec<ColumnIdentity> {
    on.iter()
        .filter_map(|p| {
            let Predicate::Compare {
                operator,
                left,
                right,
                comparison_type,
            } = p
            else {
                return None;
            };
            if crate::access::key_comparison(*operator) != Some(query::Comparison::Eq) {
                return None;
            }
            let (v, other) = match (left, right) {
                (Expr::Column(ColumnRef::Column(v)), e) if v.relation == *i => (v, e),
                (e, Expr::Column(ColumnRef::Column(v))) if v.relation == *i => (v, e),
                _ => return None,
            };
            match other {
                Expr::Column(ColumnRef::Column(o)) if o.relation.0 < i.0 => (),
                e if !e.depends_on_row() && !e.references_outer() && e.is_immutable() => (),
                _ => return None,
            }
            let a = &v.column_type.sql_type;
            let b = other.sql_type()?;
            let same_text = a.oid() == sql_types::Oid::TEXT
                && matches!(b.oid(), sql_types::Oid::TEXT | sql_types::Oid::NAME)
                && a.collation() == b.collation()
                && comparison_type
                    .collation()
                    .is_none_or(|c| Some(c) == a.collation());
            if !same_text && !(a.is_signed_integer() && b.is_signed_integer()) {
                return None;
            }
            Some(v.identity)
        })
        .collect()
}

// Uniqueness bounds the match count, but every discarded condition
// must also be safe to skip. Immutable calls can still throw.
pub(super) fn safe_join_term(p: &Predicate) -> bool {
    let direct = |e: &Expr| {
        matches!(
            e,
            Expr::Column(ColumnRef::Column(_))
                | Expr::SignedInteger { .. }
                | Expr::Literal(_)
                | Expr::Boolean(_)
                | Expr::Null
        )
    };
    match p {
        Predicate::Compare {
            left,
            right,
            operator,
            ..
        } => {
            direct(left)
                && direct(right)
                && crate::access::key_comparison(*operator).is_some()
                && p.is_immutable()
        }
        Predicate::NullTest {
            operand,
            row_width: None,
            ..
        } => direct(operand),
        _ => false,
    }
}

pub(super) fn left_join<'sql, C: Statistics>(
    node: &mut LogicalOperator<'sql>,
    block: Block<'_>,
    discarded: &mut Vec<ScanBinding<'sql>>,
    catalog: &C,
) -> Result<(), C::Error> {
    use LogicalOperator::*;
    let (input, columns, scope) = match node {
        Project {
            input,
            columns,
            join_scope,
            ..
        } => (input, columns, Some(join_scope)),
        Aggregate {
            input,
            columns,
            join_scope,
            keys,
            sets,
            having,
            ..
        } if keys.is_empty() && sets.is_empty() && having.is_empty() => {
            (input, columns, Some(join_scope))
        }
        Window { input, columns, .. } => (input, columns, None),
        _ => return Ok(()),
    };
    let mut needed = block.required_inputs();
    for column in columns {
        require(&column.expression, &mut needed);
    }
    let join = match input.as_mut() {
        Filter { input, predicates } => {
            for predicate in predicates {
                predicate.for_each_child(|e| require(e, &mut needed));
            }
            input.as_mut()
        }
        source => source,
    };
    let Join {
        left,
        right,
        kind: JoinKind::Left,
        lock: None,
        conditions,
        on_probes,
        ..
    } = join
    else {
        return Ok(());
    };
    if needed > 1 || !on_probes.is_empty() || !conditions.iter().all(safe_join_term) {
        return Ok(());
    }
    let Some((RelationIndex(0), _)) = crate::logical_plan::logical_scan(left) else {
        return Ok(());
    };
    let Some((relation @ RelationIndex(1), table)) = crate::logical_plan::logical_scan(right)
    else {
        return Ok(());
    };
    let ids = equality_keys(conditions, &relation)
        .into_iter()
        .filter_map(|id| match id {
            ColumnIdentity::Catalog(column) => Some(column.0),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !ids.is_empty()
        && catalog
            .scope_catalog()
            .repeatable_scan(table.id, table.only)?
        && catalog.strict_join_columns(table, &ids)?
    {
        let Scan { table, .. } = std::mem::replace(right.as_mut(), OneRow) else {
            unreachable!()
        };
        discarded.push(table);
        *join = std::mem::replace(left.as_mut(), OneRow);
        if let Some(scope) = scope {
            *scope = crate::JoinScope::Fixed;
        }
    }
    Ok(())
}
