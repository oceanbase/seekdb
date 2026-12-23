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

//! Track the surviving input of an outer join through projections and
//! subqueries. A removed expression must leave its output type intact.
use super::*;

/// Omit dead, direct column references without discarding a subquery
/// producer or changing the cardinality of an aggregate or SRF.
pub(super) fn fold(q: &mut Query<'_>) {
    if !matches!(
        q.sources.single_root(),
        Some(Source::Join {
            kind: JoinKind::Left,
            ..
        })
    ) {
        return;
    }
    for target in &mut q.projection {
        let Expr::Case(case) = &target.expression else {
            continue;
        };
        if case.operand.is_some()
            || !case.arms.iter().all(|[test, value]| {
                matches!(test, Expr::Boolean(false))
                    && matches!(value, Expr::Column(ColumnRef::Column(_)))
            })
        {
            continue;
        }
        let Some(ty) = case.return_type.as_ref() else {
            continue;
        };
        if matches!(case.otherwise, Expr::Null) && ty.is_signed_integer() {
            target.expression = Expr::Call {
                function: query::Function::Cast,
                sql: None,
                operands: Box::new([Expr::Null]),
                return_type: ty.clone(),
                nullable: true,
            };
        } else if case.otherwise.sql_type().as_ref() == Some(ty) {
            target.expression = case.otherwise.clone();
        }
    }
}

fn plain(q: &Query<'_>) -> bool {
    q.filter.is_empty()
        && q.order.is_empty()
        && q.having.is_empty()
        && q.grouping.is_none()
        && q.common_tables.is_empty()
        && q.named_window_columns.is_empty()
        && !q.locks_rows()
        && !q.options.distinct
        && q.output_target.is_none()
}

/// A scalar SELECT of one outer column makes just that range live.
pub(super) fn scalar(q: &Query<'_>) -> Option<usize> {
    if q.relations.len() > 2 {
        return None;
    }
    let [child] = q.subqueries.as_slice() else {
        return None;
    };
    if !plain(q)
        || !plain(child)
        || child.limit.is_some()
        || child.set.is_some()
        || !child.relations.is_empty()
        || !child.subqueries.is_empty()
        || q.projection.len() != 1
        || !matches!(
            q.projection[0].expression,
            Expr::Subquery {
                index: 0,
                kind: query::SubqueryKind::Scalar,
                ..
            }
        )
    {
        return None;
    }
    let [p] = child.projection.as_slice() else {
        return None;
    };
    let Expr::OuterColumn {
        levels: 1,
        value: ColumnRef::Column(v),
    } = &p.expression
    else {
        return None;
    };
    Some(v.relation.0 + 1)
}

fn transparent(q: &Query<'_>) -> bool {
    if !plain(q) || !q.relations.iter().all(plain_table)
        || q.sources.nodes.iter().any(|(_,s)|matches!(s,Source::Join{conditions,..} if !conditions.iter().all(|p|matches!(p,Predicate::Truth(Expr::Boolean(true))))))
        || q.limit.iter().flat_map(|l|l.count.iter().chain(&l.offset)).any(|t|!matches!(t.expression,Expr::SignedInteger{..}))
        || !q.projection.iter().all(|t|matches!(t.expression,Expr::OuterColumn{value:ColumnRef::Column(_),..}|Expr::Subquery{..}|Expr::OutputRef{..}|Expr::Column(ColumnRef::Column(_)))
            || matches!(&t.expression,Expr::Aggregate(a) if a.arguments.iter().all(|e|matches!(e,Expr::OuterColumn{levels:1,value:ColumnRef::Column(_)})) && a.filter.is_none() && a.order.is_empty())) {return false}
    q.subqueries.iter().all(transparent) && q.set.as_ref().is_none_or(|set|
        matches!(&set.input,query::SetInput::Compound(branches) if branches.iter().all(|b|transparent(&b.query))))
}

fn rebind(q: &mut Query<'_>, depth: usize) {
    for t in &mut q.projection {
        t.expression.substitute_columns(&mut |mut v, level| {
            if level != depth || v.relation.0 > 1 {
                return None;
            }
            v.relation.0 = 1 - v.relation.0;
            Some(Expr::OuterColumn {
                levels: level,
                value: ColumnRef::Column(v),
            })
        })
    }
    for child in &mut q.subqueries {
        rebind(child, depth + 1)
    }
    if let Some(query::SetInput::Compound(branches)) = q.set.as_mut().map(|s| &mut s.input) {
        for branch in branches {
            rebind(&mut branch.query, depth)
        }
    }
}

/// Drive a constant RIGHT JOIN from the preserved base. Sibling
/// LATERALs and scalar subqueries still read the projected side.
pub(super) fn orient(q: &mut Query<'_>) {
    let [RangeTableEntry::Derived {
        query: input,
        lateral: false,
        joined: false,
        snapshot: None,
        hybrid_search: false,
        ..
    }, driver, tail @ ..] = q.relations.as_slice()
    else {
        return;
    };
    if tail.is_empty() && q.subqueries.is_empty() {
        return;
    }
    if !plain(q)
        || q.set.is_some()
        || q.limit.is_some()
        || !plain_table(driver)
        || !matches!(input.relations.as_slice(),[e] if plain_table(e))
        || !(simple(input) || scalar(input).is_some())
        || input.limit.is_some()
        || input.set.is_some()
        || !q.projection.iter().all(|p| {
            matches!(
                p.expression,
                Expr::Column(ColumnRef::Column(_)) | Expr::Subquery { .. }
            )
        })
        || !q.subqueries.iter().all(transparent)
        || !tail.iter().all(
            |e| matches!(e,RangeTableEntry::Derived{lateral:true,query,..} if transparent(query)),
        )
    {
        return;
    }
    let Some(join) = q.sources.nodes.iter().position(|(_, s)| {
        matches!(s,
        Source::Join{kind:JoinKind::Right,left,right,conditions,keys,using_alias:None}
        if keys.is_empty() && matches!(conditions.as_slice(),[Predicate::Truth(Expr::Boolean(_))])
        && matches!(q.sources.get(*left),Some(Source::Table(query::RelationIndex(0))))
        && matches!(q.sources.get(*right),Some(Source::Table(query::RelationIndex(1)))))
    }) else {
        return;
    };
    if q.sources
        .nodes
        .iter()
        .filter(|(_, s)| matches!(s, Source::Join { .. }))
        .count()
        != 1
    {
        return;
    }
    exchange_ranges(q, 0, join, JoinKind::Left);
    for entry in &mut q.relations[2..] {
        if let RangeTableEntry::Derived { query, .. } = entry {
            rebind(query, 1)
        }
    }
    for child in &mut q.subqueries {
        rebind(child, 1)
    }
}
