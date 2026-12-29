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

//! Narrow a LEFT JOIN chain with a range scan and use its surviving
//! prefix to parameterize the last scan or an entire inner join group.
use crate::{LogicalOperator, Statistics, access, logical_plan::logical_scan};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};
use sql_types::Oid;

/// The range restriction remains usable if a tail has no matching index.
#[derive(Clone, Copy)]
pub enum Tail {
    Range,
    Single,
    Pair([Key; 2]),
}
#[derive(Clone, Copy)]
pub struct Key {
    pub predicate: usize,
    pub relation: usize,
    pub column: u64,
    pub index: Oid,
}

pub(super) fn candidate(
    head: &LogicalOperator<'_>,
    tail: &LogicalOperator<'_>,
    filter: &[Predicate],
    on: &[Predicate],
) -> bool {
    let [
        Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)),
            right: Expr::SignedInteger { .. },
            operator,
            ..
        },
    ] = filter
    else {
        return false;
    };
    if v.relation.0 != 0
        || !v.column_type.sql_type.is_signed_integer()
        || !matches!(
            access::key_comparison(*operator),
            Some(
                query::Comparison::Lt
                    | query::Comparison::Le
                    | query::Comparison::Gt
                    | query::Comparison::Ge
            )
        )
    {
        return false;
    }
    if logical_scan(head).is_none() || on.len() < 2 || !on.iter().all(Predicate::is_immutable) {
        return false;
    }
    match tail {
        LogicalOperator::Join {
            kind: JoinKind::Inner,
            left,
            right,
            lock: None,
            on_probes,
            conditions,
            ..
        } => {
            logical_scan(left).is_some()
                && logical_scan(right).is_some()
                && on_probes.is_empty()
                && conditions.iter().all(Predicate::is_immutable)
        }
        n => logical_scan(n).is_some(),
    }
}

fn key<C: Statistics>(
    catalog: &mut C,
    source: &LogicalOperator<'_>,
    on: &[Predicate],
    prefix: usize,
    side: usize,
) -> Result<Option<Key>, C::Error> {
    let Some((predicate, relation, column, target)) =
        on.iter().enumerate().find_map(|(predicate, p)| {
            let (v, target) = access::join_equality(p, RelationIndex(side))?;
            (v.relation.0 < prefix && v.column_type.sql_type.is_signed_integer()).then_some((
                predicate,
                v.relation.0,
                v.catalog_id()?.0,
                target,
            ))
        })
    else {
        return Ok(None);
    };
    let LogicalOperator::Scan { table, .. } = source else {
        return Ok(None);
    };
    catalog.prepare_access(table, &[])?;
    let keys = [target];
    Ok(catalog
        .ordered_access(table, &keys, &keys, true)?
        .filter(|p| p.positions == [0])
        .map(|p| Key {
            predicate,
            relation,
            column,
            index: p.index,
        }))
}
pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    filters: &[Predicate],
) -> Result<Option<Tail>, C::Error> {
    let LogicalOperator::Join {
        right: tail,
        conditions: on,
        ..
    } = node
    else {
        return Ok(None);
    };
    let mut head = node;
    let mut width = 0;
    while let LogicalOperator::Join {
        left,
        on_probes,
        kind,
        ..
    } = head
    {
        if !on_probes.is_empty() || *kind != JoinKind::Left {
            return Ok(None);
        }
        width += 1;
        head = left;
    }
    if width < 2 {
        return Ok(None);
    }
    let mut tests = filters.to_vec();
    if let LogicalOperator::Filter { input, predicates } = head {
        head = input;
        tests.extend_from_slice(predicates);
    }
    if !candidate(head, tail, &tests, on) {
        return Ok(None);
    }
    let LogicalOperator::Join { left, right, .. } = tail.as_ref() else {
        return Ok(Some(Tail::Single));
    };
    let Some(first) = key(catalog, left, on, width, width)? else {
        return Ok(Some(Tail::Range));
    };
    let Some(second) = key(catalog, right, on, width, width + 1)? else {
        return Ok(Some(Tail::Range));
    };
    Ok(Some(Tail::Pair([first, second])))
}
