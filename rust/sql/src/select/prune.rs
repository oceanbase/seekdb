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
    ColumnIdentity, ColumnRef, Expr, JoinKind, Predicate, Query, RangeTableEntry, RelationRef,
    Source, SourceId,
};

fn require(e: &Expr, needed: &mut usize) {
    match e {
        Expr::Column(ColumnRef::Column(v)) => *needed = (*needed).max(v.relation.0 + 1),
        Expr::Column(_) | Expr::OuterColumn { .. } | Expr::Subquery { .. } => *needed = usize::MAX,
        _ => e.for_each_child(|c| require(c, needed)),
    }
}

fn plain_table(e: &RangeTableEntry<'_>) -> bool {
    matches!(e, RangeTableEntry::Table(t) if t.sampling.is_none() && t.index_hints.is_none())
}

// No correlated readers or hidden producers may disappear along with
// the right side. Keep this in sync with the handles drained by discard.
fn simple(q: &Query<'_>) -> bool {
    if q.locks_rows()
        || !q.subqueries.is_empty()
        || !q.common_tables.is_empty()
        || !q.named_window_columns.is_empty()
        || !q.having.is_empty()
        || q.limit.is_some()
        || !q.order.iter().all(|k| k.expression.is_immutable())
        || !q.filter.iter().all(Predicate::is_immutable)
        || !q.projection.iter().all(|p| {
            p.expression.is_immutable()
                && !p.expression.contains_set_returning_call()
                && !p.expression.contains_window()
        })
        || q.grouping
            .as_ref()
            .is_some_and(|g| g.keys.iter().any(|k| !k.expression.is_immutable()))
    {
        return false;
    }
    match q.set.as_deref() {
        None => q.relations.len() <= 1 && q.relations.iter().all(plain_table),
        Some(set) => {
            q.relations.is_empty()
                && matches!(&set.input,
            query::SetInput::Compound(inputs) if inputs.iter().all(|i| simple(&i.query)))
        }
    }
}

fn discard<'s>(q: Query<'s>, discarded: &mut Vec<RelationRef<'s>>) {
    for entry in q.relations {
        let RangeTableEntry::Table(t) = entry else {
            unreachable!()
        };
        discarded.push(t);
    }
    if let Some(set) = q.set {
        let query::SetInput::Compound(inputs) = set.input else {
            unreachable!()
        };
        for child in inputs {
            discard(child.query, discarded);
        }
    }
}

fn projected_key(
    resolver: catalog::Resolver<'_, '_>,
    q: &Query<'_>,
    keys: &[ColumnIdentity],
) -> error::Result<bool> {
    let covered = |i| keys.contains(&ColumnIdentity::Output(query::OutputOrdinal(i)));
    let complete = || (0..q.projection.len()).all(covered);
    if let Some(set) = &q.set {
        return Ok(set.operator == sql_types::query::SetOperator::Union && complete());
    }
    if q.options.distinct {
        return Ok(q.options.distinct_on == 0 && complete());
    }
    if let Some(g) = &q.grouping {
        // An empty grouping set contributes one row even without input.
        // Multiple occurrences can therefore generate duplicate matches.
        if !g.sets.is_empty() {
            return Ok(matches!(g.sets.as_slice(), [only] if only.is_empty()));
        }
        return Ok(!g.rollup
            && g.keys.iter().all(|key| match &key.expression {
                Expr::OutputRef { index, .. } => covered(index.0),
                e => q
                    .projection
                    .iter()
                    .enumerate()
                    .any(|(i, p)| covered(i) && &p.expression == e),
            }));
    }
    let [RangeTableEntry::Table(t)] = q.relations.as_slice() else {
        return Ok(q.relations.is_empty());
    };
    let ids = q
        .projection
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            let Expr::Column(ColumnRef::Column(v)) = &p.expression else {
                return None;
            };
            covered(i).then_some(v.catalog_id()?.0)
        })
        .collect::<Vec<_>>();
    Ok(!ids.is_empty() && resolver.grouping_key(t.id, t.only, &ids)?.is_some())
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
                        || !b.column_type.sql_type.is_signed_integer()
                    {
                        return None;
                    }
                    let (v, other) = if a.relation == *i { (a, b) } else { (b, a) };
                    if v.relation != *i || other.relation.0 >= i.0 {
                        return None;
                    }
                    Some(v.identity)
                })
                .collect::<Vec<_>>();
            *end = i.0;
            if keys.is_empty() {
                return Ok(false);
            }
            match &q.relations[i.0] {
                RangeTableEntry::Table(t) => {
                    let ids = keys
                        .iter()
                        .filter_map(|k| match k {
                            ColumnIdentity::Catalog(id) => Some(id.0),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    Ok(!ids.is_empty() && resolver.grouping_key(t.id, t.only, &ids)?.is_some())
                }
                RangeTableEntry::Derived { query, .. } => projected_key(resolver, query, &keys),
                _ => Ok(false),
            }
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
    let plain = |e: &RangeTableEntry<'_>| {
        plain_table(e)
            || matches!(e,
        RangeTableEntry::Derived {query, lateral:false, snapshot:None, joined:false, hybrid_search:false,..}
            if simple(query))
    };
    if !(2..=128).contains(&q.relations.len())
        || q.sources.roots.is_empty()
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
    // Earlier comma-separated inputs cannot refer to a later range.
    // Remove a suffix from the final tree without renumbering them.
    let last = q.sources.roots.len() - 1;
    while let Some(Source::Join {
        kind: JoinKind::Left,
        left,
        right,
        conditions,
        ..
    }) = q.sources.get(q.sources.roots[last])
    {
        let mut end = q.relations.len();
        let mut removed = vec![q.sources.roots[last]];
        if !unique(resolver, q, *right, conditions, &mut removed, &mut end)? || needed > end {
            break;
        }
        q.sources.roots[last] = *left;
        q.sources.nodes.retain(|(id, _)| !removed.contains(id));
        for entry in q.relations.drain(end..) {
            match entry {
                RangeTableEntry::Table(t) => discarded.push(t),
                RangeTableEntry::Derived { query, .. } => discard(*query, discarded),
                _ => unreachable!(),
            }
        }
    }
    Ok(())
}
