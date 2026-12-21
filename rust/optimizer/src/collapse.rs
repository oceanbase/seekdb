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

//! Pull a forwarding FROM subquery into its parent product without
//! changing the evaluation boundary of a dependent OFFSET or LIMIT.
use super::singleton::{plain, prune_forwarded_tail};
use query::{
    ColumnIdentity, ColumnRef, Expr, Query, RangeTableEntry as Entry, RelationIndex, Source,
    SourceId,
};

pub fn collapse_from(q: &mut Query<'_>, limit: usize) {
    q.hints.from_collapse_limit = Some(limit);
    if limit < 3 {
        return;
    }
    for entry in &mut q.relations {
        if let Entry::Derived { query, .. } = entry {
            collapse_from(query, limit);
        }
    }
    pull_tail(q, limit);
    pull_guard(q, limit);
}

// Keep leaf order. With the derived input last, only references to its
// projected fields change, and no sibling can depend on its output slots.
fn product(q: &Query<'_>) -> bool {
    plain(q)
        && q.relations.len() == q.sources.roots.len()
        && q.sources
            .roots
            .iter()
            .enumerate()
            .all(|(i, id)| matches!(q.sources.get(*id), Some(Source::Table(r)) if r.0 == i))
}

fn pull_tail(q: &mut Query<'_>, limit: usize) -> Option<()> {
    let n = q.relations.len();
    if n < 2
        || n >= limit
        || !product(q)
        || !q.relations[..n - 1]
            .iter()
            .all(|r| matches!(r, Entry::Table(_)))
    {
        return None;
    }
    let Entry::Derived {
        query,
        snapshot: None,
        hybrid_search: false,
        lateral: true,
        ..
    } = q.relations.last_mut()?
    else {
        return None;
    };
    if !product(query)
        || query.relations.len() != 2
        || !matches!(query.relations[0], Entry::Table(ref t) if t.sampling.is_none())
    {
        return None;
    }
    // The inner lateral projection may reference either query level.
    // Only remove the intervening scope after all such references are dead.
    prune_forwarded_tail(query);
    let Entry::Derived {
        query: tail,
        snapshot: None,
        hybrid_search: false,
        lateral: true,
        ..
    } = &query.relations[1]
    else {
        return None;
    };
    if !tail.relations.is_empty()
        || !tail.filter.is_empty()
        || !tail.having.is_empty()
        || tail.set.is_some()
        || !tail.common_tables.is_empty()
        || !tail.subqueries.is_empty()
        || tail.grouping.is_some()
        || !tail.order.is_empty()
        || tail.lock.is_some()
        || tail
            .limit
            .iter()
            .flat_map(|l| l.count.iter().chain(&l.offset))
            .any(|v| !matches!(v.expression, Expr::SignedInteger { .. } | Expr::Literal(_)))
        || !tail.projection.iter().all(|p| {
            matches!(&p.expression, Expr::Call {
            function: query::Function::Cast, operands, ..
        } if matches!(operands.as_ref(), [Expr::Null]))
        })
    {
        return None;
    }
    let targets = forwarded(query, &q.projection, n)?;
    let id = SourceId(
        q.sources
            .nodes
            .iter()
            .map(|(id, _)| id.0)
            .max()?
            .checked_add(1)?,
    );
    let entries = std::mem::take(&mut query.relations);
    q.relations.pop();
    q.relations.extend(entries);
    q.sources.nodes.push((id, Source::Table(RelationIndex(n))));
    q.sources.roots.push(id);
    for (p, e) in q.projection.iter_mut().zip(targets) {
        p.expression = e;
    }
    Some(())
}

fn forwarded(
    query: &Query<'_>,
    projection: &[query::TargetEntry<'_>],
    n: usize,
) -> Option<Vec<Expr>> {
    let fields = query
        .projection
        .iter()
        .map(|p| {
            let Expr::Column(ColumnRef::Column(v)) = &p.expression else {
                return None;
            };
            if v.relation.0 != 0 {
                return None;
            }
            let mut v = v.clone();
            v.relation = RelationIndex(n - 1);
            Some(v)
        })
        .collect::<Option<Vec<_>>>()?;
    projection
        .iter()
        .map(|p| {
            let mut e = p.expression.clone();
            remap(&mut e, n - 1, &fields)?;
            Some(e)
        })
        .collect::<Option<Vec<_>>>()
}

// A LATERAL scan guarded solely by a comparison of two outer columns
// can run as an ordinary product. Place its restriction on the completed
// prefix, so an unmatched row from the LEFT JOIN still carries its NULLs.
fn pull_guard(q: &mut Query<'_>, limit: usize) -> Option<()> {
    let n = q.relations.len();
    if !plain(q)
        || !(3..=limit).contains(&n)
        || !q.relations[..n - 1]
            .iter()
            .all(|e| matches!(e, Entry::Table(_)))
    {
        return None;
    }
    let [left, right] = *q.sources.roots.as_slice() else {
        return None;
    };
    if !matches!(
        q.sources.get(left),
        Some(Source::Join {
            kind: query::JoinKind::Left,
            ..
        })
    ) || !matches!(q.sources.get(right),Some(Source::Table(i)) if i.0==n-1)
    {
        return None;
    }
    let Entry::Derived {
        query,
        lateral: true,
        snapshot: None,
        hybrid_search: false,
        ..
    } = q.relations.last_mut()?
    else {
        return None;
    };
    if !super::simple_subquery(query)
        || query.options.distinct
        || !query.common_tables.is_empty()
        || !matches!(query.relations.as_slice(), [Entry::Table(t)] if t.sampling.is_none())
        || !matches!(query.sources.single_root(), Some(Source::Table(_)))
    {
        return None;
    }
    let [guard @ query::Predicate::Compare {
        left: a, right: b, ..
    }] = query.filter.as_slice()
    else {
        return None;
    };
    if !guard.is_immutable() || ![a,b].iter().all(|e|matches!(e,Expr::OuterColumn{levels:1,value:ColumnRef::Column(v)} if v.relation.0<n-1)){return None;}
    let mut test = guard.clone();
    test.for_each_child_mut(|e| {
        if let Expr::OuterColumn { value, .. } = e {
            *e = Expr::Column(value.clone())
        }
    });
    let targets = forwarded(query, &q.projection, n)?;
    let id = SourceId(
        q.sources
            .nodes
            .iter()
            .map(|(id, _)| id.0)
            .max()?
            .checked_add(1)?,
    );
    let table = query.relations.pop()?;
    *q.relations.last_mut()? = table;
    for (p, e) in q.projection.iter_mut().zip(targets) {
        p.expression = e;
    }
    q.filter.push(test);
    q.sources.nodes.push((
        id,
        Source::Join {
            left,
            right,
            kind: query::JoinKind::Inner,
            conditions: vec![],
            keys: vec![],
            using_alias: None,
        },
    ));
    q.sources.roots = vec![id];
    Some(())
}

fn remap(e: &mut Expr, last: usize, fields: &[query::Var]) -> Option<()> {
    match e {
        Expr::Column(ColumnRef::Column(v)) => {
            if v.relation.0 == last {
                let ColumnIdentity::Output(i) = v.identity else {
                    return None;
                };
                *v = fields.get(i.0)?.clone();
            }
            Some(())
        }
        Expr::Call {
            function: query::Function::Procedure(_) | query::Function::Cast,
            ..
        }
        | Expr::Coalesce { .. } => {
            let mut valid = Some(());
            e.for_each_child_mut(|child| {
                if valid.is_some() {
                    valid = remap(child, last, fields);
                }
            });
            valid
        }
        Expr::Literal(_) | Expr::SignedInteger { .. } | Expr::Null | Expr::Boolean(_) => Some(()),
        _ => None,
    }
}
