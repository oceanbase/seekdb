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

//! Remove single-row projections from a lateral product. The projected
//! columns retain their ordinals so a reference to the entire derived
//! record still sees the original shape and null extension.
use super::simple_subquery;
use query::{
    ColumnIdentity, ColumnRef, Expr, JoinKind, Predicate, Query, RangeTableEntry as Entry,
    RelationIndex, Source, SourceId,
};

fn plain(q: &Query<'_>) -> bool {
    simple_subquery(q)
        && q.filter.is_empty()
        && q.common_tables.is_empty()
        && !q.options.distinct
        && !q.options.straight_join
        && q.named_window_columns.is_empty()
}

fn singleton(q: &Query<'_>) -> bool {
    q.relations.is_empty()
        && q.sources.roots.is_empty()
        && plain(q)
        && q.projection.iter().all(|p| {
            matches!(
                p.expression,
                Expr::OuterColumn { levels: 2.., .. }
                    | Expr::SignedInteger { .. }
                    | Expr::Boolean(_)
                    | Expr::Null
                    | Expr::Literal(_)
            )
        })
}

fn expand(q: &Query<'_>, e: &Expr) -> Option<Expr> {
    let Expr::Column(ColumnRef::Column(v)) = e else {
        return None;
    };
    let mut v = v.clone();
    match q.relations.get(v.relation.0)? {
        Entry::Table(_) => {
            v.relation = RelationIndex(0);
            Some(Expr::Column(ColumnRef::Column(v)))
        }
        Entry::Derived { query, .. } => {
            let ColumnIdentity::Output(index) = v.identity else {
                return None;
            };
            let mut value = query.projection.get(index.0)?.expression.clone();
            if let Expr::OuterColumn { levels, .. } = &mut value {
                *levels = levels.checked_sub(1)?;
            }
            Some(value)
        }
        _ => None,
    }
}

fn simplify(q: &mut Query<'_>) -> Option<()> {
    if !plain(q) || q.relations.len() != 2 {
        return None;
    }
    let Source::Join {
        kind: JoinKind::Inner,
        conditions,
        ..
    } = q.sources.single_root()?
    else {
        return None;
    };
    if !conditions
        .iter()
        .all(|p| matches!(p, Predicate::Truth(Expr::Boolean(true))))
    {
        return None;
    }
    let mut kept = None;
    for (i, entry) in q.relations.iter().enumerate() {
        match entry {
            Entry::Table(_) if kept.is_none() => kept = Some(i),
            Entry::Derived {
                query,
                snapshot: None,
                hybrid_search: false,
                ..
            } if singleton(query) => {}
            _ => return None,
        }
    }
    let targets = q
        .projection
        .iter()
        .map(|p| expand(q, &p.expression))
        .collect::<Option<Vec<_>>>()?;
    for (column, value) in q.projection.iter_mut().zip(targets) {
        column.expression = value;
    }
    q.sources.nodes.clear();
    q.sources.roots.clear();
    if let Some(i) = kept {
        q.relations.remove(1 - i);
        q.sources
            .nodes
            .push((SourceId(0), Source::Table(RelationIndex(0))));
        q.sources.roots.push(SourceId(0));
    } else {
        q.relations.clear();
    }
    Some(())
}

// A strict local comparison on a forwarded table column can run before
// the remaining projection. It cannot depend on a row from the left.
fn local(p: &Predicate, index: RelationIndex, q: &Query<'_>) -> Option<Predicate> {
    if !p.is_immutable() {
        return None;
    }
    let mut test = p.clone();
    let Predicate::Compare { left, right, .. } = &mut test else {
        return None;
    };
    let mut referenced = false;
    for e in [left, right] {
        if let Expr::Column(ColumnRef::Column(var)) = e {
            if var.relation != index {
                return None;
            }
            let ColumnIdentity::Output(id) = var.identity else {
                return None;
            };
            let value = &q.projection.get(id.0)?.expression;
            if !matches!(value, Expr::Column(ColumnRef::Column(_))) {
                return None;
            }
            *e = value.clone();
            referenced = true;
        } else if !matches!(
            e,
            Expr::SignedInteger { .. } | Expr::Boolean(_) | Expr::Literal(_)
        ) {
            return None;
        }
    }
    referenced.then_some(test)
}

pub(super) fn pull_up(q: &mut Query<'_>) {
    prune_forwarded_tail(q);
    let mut reduced = Vec::new();
    for (i, relation) in q.relations.iter_mut().enumerate() {
        let Entry::Derived {
            query,
            lateral: true,
            hybrid_search: false,
            snapshot: None,
            ..
        } = relation
        else {
            continue;
        };
        if query.options.row_presence && simplify(query).is_some() {
            reduced.push(RelationIndex(i));
        }
    }
    if reduced.is_empty() {
        return;
    }
    let leaves = q
        .sources
        .nodes
        .iter()
        .filter_map(|(id, node)| match node {
            Source::Table(i) if reduced.contains(i) => Some((*id, *i)),
            _ => None,
        })
        .collect::<Vec<_>>();
    for (_, node) in &mut q.sources.nodes {
        let Source::Join {
            kind: JoinKind::Left,
            right,
            conditions,
            ..
        } = node
        else {
            continue;
        };
        let Some((_, index)) = leaves.iter().find(|(id, _)| id == right) else {
            continue;
        };
        let Entry::Derived { query, .. } = &mut q.relations[index.0] else {
            continue;
        };
        if let Some(filters) = conditions
            .iter()
            .map(|p| local(p, *index, query))
            .collect::<Option<Vec<_>>>()
        {
            query.filter.extend(filters);
            conditions.clear();
        }
    }
}

/// A final LATERAL result can supply a row without supplying any values.
/// Keep its OFFSET/LIMIT and projection shape. Only replace direct outer
/// references, which have no evaluation effects, when no consumer remains.
fn prune_forwarded_tail(q: &mut Query<'_>) {
    let Some(last) = q.relations.len().checked_sub(1) else {
        return;
    };
    if !plain(q)
        || !q.projection.iter().all(
            |p| matches!(&p.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0<last),
        )
        || q.sources.nodes.iter().any(|(_, node)| {
            matches!(node,
            Source::Join{conditions,keys,..} if !keys.is_empty() ||
            conditions.iter().any(|p|!matches!(p,Predicate::Truth(Expr::Boolean(true)))))
        })
    {
        return;
    }
    let Some(Entry::Derived {
        query: child,
        lateral: true,
        snapshot: None,
        hybrid_search: false,
        ..
    }) = q.relations.last_mut()
    else {
        return;
    };
    if !child.relations.is_empty()
        || child.options.distinct
        || child.set.is_some()
        || !child.order.is_empty()
        || child.grouping.is_some()
        || !child.subqueries.is_empty()
        || !child.filter.is_empty()
        || !child.having.is_empty()
        || !child.common_tables.is_empty()
    {
        return;
    }
    for item in &mut child.projection {
        let Expr::OuterColumn {
            levels: 1,
            value: ColumnRef::Column(v),
        } = &item.expression
        else {
            continue;
        };
        if v.column_type.sql_type.is_signed_integer() && !v.column_type.sql_type.is_domain() {
            item.expression = Expr::Call {
                function: query::Function::Cast,
                sql: None,
                operands: Box::new([Expr::Null]),
                return_type: v.column_type.sql_type.clone(),
                nullable: true,
            };
        }
    }
}
