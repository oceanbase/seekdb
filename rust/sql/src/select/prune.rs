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

//! Drop unused, at-most-one LEFT JOIN inputs before join reassociation.
//! Work from the root down so the removed ON clause no longer makes a
//! column of its predecessor live. Only remove suffixes of the range table.
use query::{
    ColumnRef, Expr, JoinKind, Predicate, Query, RangeTableEntry, RelationRef, Source, SourceId,
};

fn require(e: &Expr, needed: &mut usize) {
    match e {
        Expr::Column(ColumnRef::Column(v)) => *needed = (*needed).max(v.relation.0 + 1),
        Expr::Column(_) | Expr::OuterColumn { .. } | Expr::Subquery { .. } => *needed = usize::MAX,
        _ => e.for_each_child(|c| require(c, needed)),
    }
}

// A complete unique key must be bound by earlier relations. Additional
// immutable conditions can suppress a match but cannot add another one.
fn unique(
    resolver: catalog::Resolver<'_, '_>,
    q: &Query<'_>,
    id: SourceId,
    on: &[Predicate],
    removed: &mut Vec<SourceId>,
    end: &mut usize,
) -> error::Result<bool> {
    if !on.iter().all(Predicate::is_immutable) {
        return Ok(false);
    }
    removed.push(id);
    match q.sources.get(id) {
        Some(Source::Table(i)) if i.0 + 1 == *end => {
            let RangeTableEntry::Table(t) = &q.relations[i.0] else {
                return Ok(false);
            };
            let keys = on
                .iter()
                .filter_map(|p| {
                    let Predicate::Compare {
                        operator,
                        left: Expr::Column(ColumnRef::Column(a)),
                        right: Expr::Column(ColumnRef::Column(b)),
                        ..
                    } = p
                    else {
                        return None;
                    };
                    if codegen::key_comparison(*operator) != Some(query::Comparison::Eq)
                        || !a.column_type.sql_type.is_signed_integer()
                        || a.column_type.sql_type != b.column_type.sql_type
                    {
                        return None;
                    }
                    let (v, other) = if a.relation == *i { (a, b) } else { (b, a) };
                    if v.relation != *i || other.relation.0 >= i.0 {
                        return None;
                    }
                    Some(v.catalog_id()?.0)
                })
                .collect::<Vec<_>>();
            *end = i.0;
            Ok(!keys.is_empty() && resolver.grouping_key(t.id, t.only, &keys)?.is_some())
        }
        Some(Source::Join {
            left,
            right,
            kind: JoinKind::Left,
            conditions,
            ..
        }) => Ok(unique(resolver, q, *right, conditions, removed, end)?
            && unique(resolver, q, *left, on, removed, end)?),
        _ => Ok(false),
    }
}

pub(super) fn suffix<'s>(
    resolver: catalog::Resolver<'_, '_>,
    q: &mut Query<'s>,
    discarded: &mut Vec<RelationRef<'s>>,
) -> error::Result<()> {
    for sub in &mut q.subqueries {
        suffix(resolver, sub, discarded)?;
    }
    for entry in &mut q.relations {
        if let RangeTableEntry::Derived {
            query,
            lateral: false,
            ..
        } = entry
        {
            suffix(resolver, query, discarded)?;
        }
    }
    let plain = |e: &RangeTableEntry<'_>| matches!(e,RangeTableEntry::Table(t) if t.sampling.is_none() && t.index_hints.is_none());
    if !(2..=128).contains(&q.relations.len())
        || q.sources.roots.len() != 1
        || q.locks_rows()
        || q.grouping.is_some()
        || !q.having.is_empty()
        || !q.subqueries.is_empty()
        || !q.common_tables.is_empty()
        || !q.named_window_columns.is_empty()
        || q.set.is_some()
        || !q.relations.iter().all(plain)
    {
        return Ok(());
    }
    let mut needed = 0;
    for p in &q.projection {
        require(&p.expression, &mut needed);
    }
    for key in &q.order {
        require(&key.expression, &mut needed);
    }
    for p in &q.filter {
        p.for_each_child(|e| require(e, &mut needed));
    }
    while let Some(Source::Join {
        kind: JoinKind::Left,
        left,
        right,
        conditions,
        ..
    }) = q.sources.single_root()
    {
        let mut end = q.relations.len();
        let mut removed = vec![q.sources.roots[0]];
        if !unique(resolver, q, *right, conditions, &mut removed, &mut end)? || needed > end {
            break;
        }
        q.sources.roots[0] = *left;
        q.sources.nodes.retain(|(id, _)| !removed.contains(id));
        for entry in q.relations.drain(end..) {
            let RangeTableEntry::Table(table) = entry else {
                unreachable!()
            };
            discarded.push(table);
        }
    }
    Ok(())
}
