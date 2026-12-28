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
use crate::logical_plan::scope::{SetInput};
use super::*;

/// Omit dead, direct column references without discarding a subquery
/// producer or changing the cardinality of an aggregate or SRF.
pub(super) fn fold(q: &mut Scope<'_>) {
    if !matches!(
        q.input.joins.single_root(),
        Some(Source::Join {
            kind: JoinKind::Left,
            ..
        })
    ) {
        return;
    }
    for target in &mut q.output.columns {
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

fn plain(q: &Scope<'_>) -> bool {
    q.predicates.is_empty()
        && q.order.is_empty()
        && q.having.is_empty()
        && q.group.is_none()
        && q.definitions.is_empty()
        && q.output.window_columns.is_empty()
        && !q.locks_rows()
        && !q.output.distinct
}

/// A scalar SELECT of one outer column makes just that range live.
pub(super) fn scalar(q: &Scope<'_>) -> Option<usize> {
    if q.input.operands.len() > 2 {
        return None;
    }
    let [child] = q.apply.as_slice() else {
        return None;
    };
    if !plain(q)
        || !plain(child)
        || child.limit.is_some()
        || child.input.set.is_some()
        || !child.input.operands.is_empty()
        || !child.apply.is_empty()
        || q.output.columns.len() != 1
        || !matches!(
            q.output.columns[0].expression,
            Expr::Subquery {
                index: 0,
                kind: query::SubqueryKind::Scalar,
                ..
            }
        )
    {
        return None;
    }
    let [p] = child.output.columns.as_slice() else {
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

fn transparent(q: &Scope<'_>) -> bool {
    if !plain(q) || !q.input.operands.iter().all(plain_table)
        || q.input.joins.nodes.iter().any(|(_,s)|matches!(s,Source::Join{conditions,..} if !conditions.iter().all(|p|matches!(p,Predicate::Truth(Expr::Boolean(true))))))
        || q.limit.iter().flat_map(|l|l.count.iter().chain(&l.offset)).any(|t|!matches!(t.expression,Expr::SignedInteger{..}))
        || !q.output.columns.iter().all(|t|matches!(t.expression,Expr::OuterColumn{value:ColumnRef::Column(_),..}|Expr::Subquery{..}|Expr::OutputRef{..}|Expr::Column(ColumnRef::Column(_)))
            || matches!(&t.expression,Expr::Aggregate(a) if a.arguments.iter().all(|e|matches!(e,Expr::OuterColumn{levels:1,value:ColumnRef::Column(_)})) && a.filter.is_none() && a.order.is_empty())) {return false}
    q.apply.iter().all(transparent) && q.input.set.as_ref().is_none_or(|set|
        matches!(&set.input,SetInput::Compound(branches) if branches.iter().all(|b|transparent(&b))))
}

fn rebind(q: &mut Scope<'_>, depth: usize) {
    for t in &mut q.output.columns {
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
    for child in &mut q.apply {
        rebind(child, depth + 1)
    }
    if let Some(SetInput::Compound(branches)) = q.input.set.as_mut().map(|s| &mut s.input) {
        for branch in branches {
            rebind(branch, depth)
        }
    }
}

/// Drive a constant RIGHT JOIN from the preserved base. Sibling
/// LATERALs and scalar subqueries still read the projected side.
pub(super) fn orient(q: &mut Scope<'_>) {
    let [Operand::Derived {
        query: input,
        lateral: false,
        joined: false,
        snapshot: None,
        hybrid_search: false,
        ..
    }, driver, tail @ ..] = q.input.operands.as_slice()
    else {
        return;
    };
    if tail.is_empty() && q.apply.is_empty() {
        return;
    }
    if !plain(q)
        || q.input.set.is_some()
        || q.limit.is_some()
        || !plain_table(driver)
        || !matches!(input.input.operands.as_slice(),[e] if plain_table(e))
        || !(simple(input) || scalar(input).is_some())
        || input.limit.is_some()
        || input.input.set.is_some()
        || !q.output.columns.iter().all(|p| {
            matches!(
                p.expression,
                Expr::Column(ColumnRef::Column(_)) | Expr::Subquery { .. }
            )
        })
        || !q.apply.iter().all(transparent)
        || !tail.iter().all(
            |e| matches!(e,Operand::Derived{lateral:true,query,..} if transparent(query)),
        )
    {
        return;
    }
    let Some(join) = q.input.joins.nodes.iter().position(|(_, s)| {
        matches!(s,
        Source::Join{kind:JoinKind::Right,left,right,conditions,keys,using_alias:None}
        if keys.is_empty() && matches!(conditions.as_slice(),[Predicate::Truth(Expr::Boolean(_))])
        && matches!(q.input.joins.get(*left),Some(Source::Table(query::RelationIndex(0))))
        && matches!(q.input.joins.get(*right),Some(Source::Table(query::RelationIndex(1)))))
    }) else {
        return;
    };
    if q.input.joins
        .nodes
        .iter()
        .filter(|(_, s)| matches!(s, Source::Join { .. }))
        .count()
        != 1
    {
        return;
    }
    exchange_ranges(q, 0, join, JoinKind::Left);
    for entry in &mut q.input.operands[2..] {
        if let Operand::Derived { query, .. } = entry {
            rebind(query, 1)
        }
    }
    for child in &mut q.apply {
        rebind(child, 1)
    }
}
