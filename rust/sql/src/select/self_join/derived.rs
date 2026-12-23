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

//! Remove a unique lookup of a row already projected by a derived product.
//! Retain the product itself, including any duplicates it generates.
use super::*;

fn plain(q: &Query<'_>) -> bool {
    simple(q)
        && !q.locks_rows()
        && q.grouping.is_none()
        && q.having.is_empty()
        && q.subqueries.is_empty()
        && q.filter
            .iter()
            .all(|p| p.is_immutable() && !p.any_child(|e| !safe(e)))
        && q.projection.iter().all(|t| field(&t.expression).is_some())
}

fn pair<'a>(q: &'a Query<'_>) -> Option<(&'a Var, &'a Var)> {
    let Source::Join {
        kind: JoinKind::Inner,
        left,
        right,
        conditions,
        keys,
        using_alias: None,
    } = q.sources.single_root()?
    else {
        return None;
    };
    if !keys.is_empty()
        || !matches!(q.sources.get(*left), Some(Source::Table(RelationIndex(0))))
        || !matches!(q.sources.get(*right), Some(Source::Table(RelationIndex(1))))
    {
        return None;
    }
    let [test] = conditions.as_slice() else {
        return None;
    };
    let (a, b) = equality(test)?;
    let (a, b) = (field(a)?, field(b)?);
    match (a.relation.0, b.relation.0) {
        (0, 1) => Some((a, b)),
        (1, 0) => Some((b, a)),
        _ => None,
    }
}

pub(super) fn reduce<'s>(
    r: catalog::Resolver<'_, '_>,
    q: &mut Query<'s>,
    discarded: &mut Vec<RelationRef<'s>>,
) -> error::Result<()> {
    let [RangeTableEntry::Derived {
        query: child,
        lateral: false,
        joined: false,
        snapshot: None,
        hybrid_search: false,
        ..
    }, table] = q.relations.as_slice()
    else {
        return Ok(());
    };
    if !plain(q)
        || !plain(child)
        || child.relations.len() < 2
        || q.hints
            .from_collapse_limit
            .is_some_and(|n| child.relations.len() >= n)
        || child.relations.iter().any(|t| base(t).is_none())
        || child
            .sources
            .nodes
            .iter()
            .any(|(_, s)| !matches!(s, Source::Table(_)))
    {
        return Ok(());
    }
    let (Some(table), Some((output, lookup))) = (base(table), pair(q)) else {
        return Ok(());
    };
    let query::ColumnIdentity::Output(i) = output.identity else {
        return Ok(());
    };
    let Some(key) = child.projection.get(i.0).and_then(|t| field(&t.expression)) else {
        return Ok(());
    };
    let (Some(id), Some(origin)) = (
        key.catalog_id(),
        child.relations.get(key.relation.0).and_then(base),
    ) else {
        return Ok(());
    };
    if (table.id, table.version, table.only) != (origin.id, origin.version, origin.only)
        || key.identity != lookup.identity
        || !r.self_join_key(table.id, table.only, &[id.0], &[])?
    {
        return Ok(());
    }
    let mut valid = true;
    let mut expand = |mut v: Var, level| {
        if level == 0 {
            match (v.relation.0, v.identity) {
                (0, query::ColumnIdentity::Output(i)) => {
                    if let Some(t) = child.projection.get(i.0) {
                        return Some(t.expression.clone());
                    }
                }
                (1, _) => {
                    v.relation = key.relation;
                    return Some(Expr::Column(ColumnRef::Column(v)));
                }
                _ => {}
            }
        }
        valid = false;
        None
    };
    let mut projection = q.projection.clone();
    for t in &mut projection {
        t.expression.substitute_columns(&mut expand)
    }
    let mut filters = q.filter.clone();
    for p in &mut filters {
        p.substitute_columns(&mut expand)
    }
    if !valid {
        return Ok(());
    }
    if !r.required_attributes(table.id)?.contains(&id.0) {
        filters.push(Predicate::NullTest { row_width: None,
            operand: child.projection[i.0].expression.clone(),
            negated: true,
        });
    }
    let Some(RangeTableEntry::Table(t)) = q.relations.pop() else {
        unreachable!()
    };
    let Some(RangeTableEntry::Derived { query: mut sub, .. }) = q.relations.pop() else {
        unreachable!()
    };
    discarded.push(t);
    sub.filter.extend(filters);
    q.filter = sub.filter;
    q.projection = projection;
    q.relations = sub.relations;
    q.sources = sub.sources;
    Ok(())
}
