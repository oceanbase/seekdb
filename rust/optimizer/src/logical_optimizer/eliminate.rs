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

use crate::{LogicalOperator, LogicalPlan, Statistics};
use query::{ColumnIdentity, ColumnRef, Expr, JoinKind, Predicate, RelationIndex};

pub(super) fn require(e: &Expr, needed: &mut usize) {
    match e {
        Expr::Column(ColumnRef::Column(v)) => *needed = (*needed).max(v.relation.0 + 1),
        // Outer variables do not make any local suffix live.
        Expr::OuterColumn {
            levels: 1..,
            value: ColumnRef::Column(_),
        } => (),
        Expr::Call {
            function: query::Function::WholeRow(..),
            ..
        }
        | Expr::Column(_)
        | Expr::OuterColumn { .. }
        | Expr::Subquery { .. }
        | Expr::MatchAgainst { .. }
        | Expr::ElasticMatch { .. } => *needed = usize::MAX,
        _ => e.for_each_child(|c| require(c, needed)),
    }
}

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

pub(super) fn left_join<C: Statistics>(
    plan: &mut LogicalPlan<'_>,
    catalog: &C,
) -> Result<(), C::Error> {
    use LogicalOperator::*;
    let mut node = &mut plan.root;
    let mut needed = 0;
    loop {
        match node {
            Limit { input, .. } | Page { input, .. } | Distinct { input, .. } => node = input,
            Order { input, keys, .. } => {
                for key in keys {
                    require(&key.expression, &mut needed);
                }
                node = input;
            }
            _ => break,
        }
    }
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
            keys,
            sets,
            having,
            ..
        } if keys.is_empty() && sets.is_empty() && having.is_empty() => (input, columns, None),
        Window { input, columns, .. } => (input, columns, None),
        _ => return Ok(()),
    };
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
    if needed > 1 || !on_probes.is_empty() || !conditions.iter().all(Predicate::is_immutable) {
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
    if !ids.is_empty() && catalog.strict_join_columns(table, &ids)? {
        let Scan { table, .. } = std::mem::replace(right.as_mut(), OneRow) else {
            unreachable!()
        };
        plan.discarded.push(table);
        *join = std::mem::replace(left.as_mut(), OneRow);
        if let Some(scope) = scope {
            *scope = crate::JoinScope::Fixed;
        }
    }
    Ok(())
}
