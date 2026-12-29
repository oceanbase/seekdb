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

//! Keep scalar sublinks separate from the identity proof. After reducing
//! the outer pair, two restrictions on one local key amount to one
//! parameter comparison and one scan condition.
use super::*;

fn operands(p: &Predicate) -> Option<(&Expr, &Expr)> {
    let (x, y) = equality(p)?;
    match (x, y) {
        (
            local @ Expr::Column(ColumnRef::Column(_)),
            outer @ Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(_),
            },
        )
        | (
            outer @ Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(_),
            },
            local @ Expr::Column(ColumnRef::Column(_)),
        ) if x.sql_type() == y.sql_type() => Some((local, outer)),
        _ => None,
    }
}

pub(super) fn reduce<'s, C: Catalog>(
    r: C,
    q: &mut Scope<'s>,
    discarded: &mut Vec<crate::ScanBinding<'s>>,
) -> Result<(), C::Error> {
    let ([a, b], [child]) = (q.input.operands.as_slice(), q.apply.as_slice()) else {
        return Ok(());
    };
    let (Some(a), Some(b)) = (base(a), base(b)) else {
        return Ok(());
    };
    if (a.id, a.only, a.version) != (b.id, b.only, b.version)
        || q.locks_rows()
        || !simple_shape(q)
        || q.limit.is_some()
        || !q.having.is_empty()
        || q.group.is_some()
        || !q.output.columns.iter().all(|t| {
            field(&t.expression).is_some()
                || matches!(t.expression, Expr::Subquery { index: 0, .. })
        })
        || !q
            .output.columns
            .iter()
            .any(|t| matches!(t.expression, Expr::Subquery { index: 0, .. }))
        || !simple(child)
        || child.locks_rows()
        || child.group.is_some()
        || !child.having.is_empty()
        || !child.apply.is_empty()
        || child.input.operands.len() != 1
        || base(&child.input.operands[0]).is_none()
        || !child
            .output.columns
            .iter()
            .all(|t| field(&t.expression).is_some())
    {
        return Ok(());
    }
    let mut tests = q.predicates.clone();
    for (_, s) in &q.input.joins.nodes {
        if let Source::Join {
            kind,
            keys,
            conditions,
            using_alias,
            ..
        } = s
        {
            if *kind != JoinKind::Inner || !keys.is_empty() || using_alias.is_some() {
                return Ok(());
            }
            tests.extend_from_slice(conditions);
        }
    }
    if !tests
        .iter()
        .all(|p| equality(p).is_some_and(|(x, y)| field(x).is_some() && field(y).is_some()))
    {
        return Ok(());
    }
    let (keys, _) = keys_for_pair(&tests, 0, 1);
    if keys.is_empty() || !r.self_join_key(a.id, a.only, &keys, &[])? {
        return Ok(());
    }
    let [p, h] = child.predicates.as_slice() else {
        return Ok(());
    };
    let (Some((x, u)), Some((y, v))) = (operands(p), operands(h)) else {
        return Ok(());
    };
    if field(x).unwrap().identity != field(y).unwrap().identity || u.sql_type() != v.sql_type() {
        return Ok(());
    }
    let mut gate = p.clone();
    let Predicate::Compare { left, right, .. } = &mut gate else {
        unreachable!()
    };
    *left = u.clone();
    *right = v.clone();
    let mut conditions = vec![gate, h.clone()];
    for p in &mut conditions {
        p.substitute_columns(&mut |mut v, level| {
            if level != 1 {
                return None;
            }
            v.relation = RelationIndex(0);
            Some(Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(v),
            })
        });
    }
    let filters = residuals(&r.required_attributes(a.id)?, tests);
    q.apply[0].predicates = conditions;
    for t in &mut q.output.columns {
        collapse(&mut t.expression)
    }
    let Operand::Scan(t) = q.input.operands.remove(0) else {
        unreachable!()
    };
    discarded.push(t);
    q.input.joins.nodes = vec![(SourceId(0), Source::Table(RelationIndex(0)))];
    q.input.joins.roots = vec![SourceId(0)];
    q.predicates = filters;
    Ok(())
}
