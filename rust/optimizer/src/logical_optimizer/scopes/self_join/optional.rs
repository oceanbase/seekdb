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

//! Fold an identity join under a nullable product only after a strict test
//! on a projected constant has ruled out the synthetic NULL row.
use super::*;

fn projected<'a, 's>(
    entry: &'a Operand<'s>,
) -> Option<(&'a Scope<'s>, &'a RelationRef<'s>)> {
    let Operand::Derived {
        query: q,
        lateral: false,
        joined: false,
        snapshot: None,
        hybrid_search: false,
        ..
    } = entry
    else {
        return None;
    };
    let [e] = q.input.operands.as_slice() else {
        return None;
    };
    if !simple(q)
        || q.group.is_some()
        || q.locks_rows()
        || !q.predicates.is_empty()
        || !q.apply.is_empty()
        || !q.having.is_empty()
        || !q.output.columns.iter().all(|p| {
            matches!(
                p.expression,
                Expr::Column(ColumnRef::Column(_)) | Expr::SignedInteger { .. }
            )
        })
    {
        return None;
    }
    Some((q, base(e)?))
}

fn item<'a>(expr: &Expr, pos: usize, q: &'a Scope<'_>) -> Option<&'a Expr> {
    let v = field(expr)?;
    let query::ColumnIdentity::Output(i) = v.identity else {
        return None;
    };
    (v.relation.0 == pos).then_some(())?;
    Some(&q.output.columns.get(i.0)?.expression)
}

pub(super) fn reduce<'s, C: Catalog>(
    r: C,
    q: &mut Scope<'s>,
    discarded: &mut Vec<crate::ScanBinding<'s>>,
) -> Result<(), C::Error> {
    let [driver, first, second] = q.input.operands.as_slice() else {
        return Ok(());
    };
    if base(driver).is_none()
        || !simple(q)
        || q.locks_rows()
        || q.group.is_some()
        || !q.having.is_empty()
        || !q.apply.is_empty()
        || !q.output.columns.iter().all(|p| {
            matches!(p.expression, Expr::SignedInteger { .. })
                || field(&p.expression).is_some_and(|v| v.relation.0 == 0)
        })
    {
        return Ok(());
    }
    let (Some((a, l)), Some((b, h))) = (projected(first), projected(second)) else {
        return Ok(());
    };
    if (l.id, l.version, l.only) != (h.id, h.version, h.only) {
        return Ok(());
    }
    let Some(Source::Join {
        kind: JoinKind::Left,
        left,
        right,
        conditions,
        keys,
        using_alias: None,
    }) = q.input.joins.single_root()
    else {
        return Ok(());
    };
    if !keys.is_empty()
        || !matches!(q.input.joins.get(*left), Some(Source::Table(RelationIndex(0))))
        || !matches!(
            conditions.as_slice(),
            [Predicate::Truth(Expr::Boolean(true))]
        )
    {
        return Ok(());
    }
    let Some(Source::Join {
        kind: JoinKind::Inner,
        left: i,
        right: j,
        conditions,
        keys,
        using_alias: None,
    }) = q.input.joins.get(*right)
    else {
        return Ok(());
    };
    let [test] = conditions.as_slice() else {
        return Ok(());
    };
    if !keys.is_empty()
        || !matches!(q.input.joins.get(*i), Some(Source::Table(RelationIndex(1))))
        || !matches!(q.input.joins.get(*j), Some(Source::Table(RelationIndex(2))))
    {
        return Ok(());
    }
    let Some((x, y)) = equality(test) else {
        return Ok(());
    };
    let Some((x, y)) = item(x, 1, a)
        .zip(item(y, 2, b))
        .or_else(|| item(y, 1, a).zip(item(x, 2, b)))
    else {
        return Ok(());
    };
    let (Some(x), Some(y)) = (field(x), field(y)) else {
        return Ok(());
    };
    let Some(id) = x.catalog_id() else {
        return Ok(());
    };
    if x.identity != y.identity
        || !r.self_join_key(l.id, l.only, &[id.0], &[])?
        || !r.required_attributes(l.id)?.contains(&id.0)
    {
        return Ok(());
    }

    let mut local = vec![];
    let mut on = vec![];
    for p in &q.predicates {
        if !p.is_immutable() || p.any_child(|e| !safe(e)) {
            return Ok(());
        }
        let mut expanded = p.clone();
        let mut valid = true;
        expanded.substitute_columns(&mut |v, level| {
            let e = Expr::Column(ColumnRef::Column(v));
            match item(&e, 1, a) {
                Some(c @ Expr::SignedInteger { .. }) if level == 0 => Some(c.clone()),
                _ => {
                    valid = false;
                    None
                }
            }
        });
        if valid && super::super::full::rejects_nulls(q, *right, p) {
            local.push(expanded);
        } else {
            let Some((x, y)) = equality(p) else {
                return Ok(());
            };
            let driver = |e: &Expr| {
                let mut only = true;
                let mut copy = e.clone();
                copy.substitute_columns(&mut |v, level| {
                    only &= level == 0 && v.relation.0 == 0;
                    None
                });
                only && e.depends_on_row()
            };
            let pair = |x: &Expr, y: &Expr| item(x, 1, a).and_then(field).is_some() && driver(y);
            if !pair(x, y) && !pair(y, x) {
                return Ok(());
            }
            on.push(p.clone());
        }
    }
    if local.is_empty() {
        return Ok(());
    }
    let (i, j, branch) = (*i, *j, *right);
    let root = q.input.joins.root_id().unwrap();
    q.input.joins.nodes.retain(|(id, _)| *id != i && *id != j);
    for (id, source) in &mut q.input.joins.nodes {
        if *id == branch {
            *source = Source::Table(RelationIndex(1));
        }
        if *id == root {
            let Source::Join {
                kind, conditions, ..
            } = source
            else {
                unreachable!()
            };
            *kind = JoinKind::Inner;
            *conditions = std::mem::take(&mut on);
        }
    }
    let Operand::Derived {
        query: mut other, ..
    } = q.input.operands.remove(2)
    else {
        unreachable!()
    };
    let Operand::Derived { query: child, .. } = &mut q.input.operands[1] else {
        unreachable!()
    };
    std::mem::swap(&mut child.input.operands, &mut other.input.operands);
    let Operand::Scan(removed) = other.input.operands.remove(0) else {
        unreachable!()
    };
    discarded.push(removed);
    child.predicates = local;
    q.predicates.clear();
    Ok(())
}
