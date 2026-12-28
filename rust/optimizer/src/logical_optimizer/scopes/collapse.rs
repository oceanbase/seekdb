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
use crate::logical_plan::scope::{Operand as Entry, Scope};
use super::singleton::{plain, prune_forwarded_tail};
use query::{ColumnIdentity, ColumnRef, Expr, RelationIndex, Source, SourceId};

pub fn collapse_from(q: &mut Scope<'_>, limit: usize) {
    q.input.collapse_limit = Some(limit);
    if limit < 3 {
        return;
    }
    for entry in &mut q.input.operands {
        if let Entry::Derived { query, .. } = entry {
            collapse_from(query, limit);
        }
    }
    pull_restricted_pair(q);
    pull_tail(q, limit);
    pull_guard(q, limit);
}

// Keep leaf order. With the derived input last, only references to its
// projected fields change, and no sibling can depend on its output slots.
fn product(q: &Scope<'_>) -> bool {
    plain(q)
        && q.input.operands.len() == q.input.joins.roots.len()
        && q.input.joins
            .roots
            .iter()
            .enumerate()
            .all(|(i, id)| matches!(q.input.joins.get(*id), Some(Source::Table(r)) if r.0 == i))
}

fn pull_tail(q: &mut Scope<'_>, limit: usize) -> Option<()> {
    let n = q.input.operands.len();
    if n < 2
        || n >= limit
        || !product(q)
        || !q.input.operands[..n - 1]
            .iter()
            .all(|r| matches!(r, Entry::Scan(_)))
    {
        return None;
    }
    let Entry::Derived {
        query,
        snapshot: None,
        hybrid_search: false,
        lateral: true,
        ..
    } = q.input.operands.last_mut()?
    else {
        return None;
    };
    if !product(query)
        || query.input.operands.len() != 2
        || !matches!(query.input.operands[0], Entry::Scan(ref t) if t.sampling.is_none())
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
    } = &query.input.operands[1]
    else {
        return None;
    };
    if !tail.input.operands.is_empty()
        || !tail.predicates.is_empty()
        || !tail.having.is_empty()
        || tail.input.set.is_some()
        || !tail.definitions.is_empty()
        || !tail.apply.is_empty()
        || tail.group.is_some()
        || !tail.order.is_empty()
        || tail.input.lock.is_some()
        || tail
            .limit
            .iter()
            .flat_map(|l| l.count.iter().chain(&l.offset))
            .any(|v| !matches!(v.expression, Expr::SignedInteger { .. } | Expr::Literal(_)))
        || !tail.output.columns.iter().all(|p| {
            matches!(&p.expression, Expr::Call {
            function: query::Function::Cast, operands, ..
        } if matches!(operands.as_ref(), [Expr::Null]))
        })
    {
        return None;
    }
    let targets = forwarded(query, &q.output.columns, n)?;
    let id = SourceId(
        q.input.joins
            .nodes
            .iter()
            .map(|(id, _)| id.0)
            .max()?
            .checked_add(1)?,
    );
    let entries = std::mem::take(&mut query.input.operands);
    q.input.operands.pop();
    q.input.operands.extend(entries);
    q.input.joins.nodes.push((id, Source::Table(RelationIndex(n))));
    q.input.joins.roots.push(id);
    for (p, e) in q.output.columns.iter_mut().zip(targets) {
        p.expression = e;
    }
    Some(())
}

fn forwarded(
    query: &Scope<'_>,
    projection: &[query::TargetEntry<'_>],
    n: usize,
) -> Option<Vec<Expr>> {
    let fields = query
        .output.columns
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
fn pull_guard(q: &mut Scope<'_>, limit: usize) -> Option<()> {
    let n = q.input.operands.len();
    if !plain(q)
        || !(3..=limit).contains(&n)
        || !q.input.operands[..n - 1]
            .iter()
            .all(|e| matches!(e, Entry::Scan(_)))
    {
        return None;
    }
    let [left, right] = *q.input.joins.roots.as_slice() else {
        return None;
    };
    if !matches!(
        q.input.joins.get(left),
        Some(Source::Join {
            kind: query::JoinKind::Left,
            ..
        })
    ) || !matches!(q.input.joins.get(right),Some(Source::Table(i)) if i.0==n-1)
    {
        return None;
    }
    let Entry::Derived {
        query,
        lateral: true,
        snapshot: None,
        hybrid_search: false,
        ..
    } = q.input.operands.last_mut()?
    else {
        return None;
    };
    if !super::simple_subquery(query)
        || query.output.distinct
        || !query.definitions.is_empty()
        || !matches!(query.input.operands.as_slice(), [Entry::Scan(t)] if t.sampling.is_none())
        || !matches!(query.input.joins.single_root(), Some(Source::Table(_)))
    {
        return None;
    }
    let [guard @ query::Predicate::Compare {
        left: a, right: b, ..
    }] = query.predicates.as_slice()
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
    let targets = forwarded(query, &q.output.columns, n)?;
    let id = SourceId(
        q.input.joins
            .nodes
            .iter()
            .map(|(id, _)| id.0)
            .max()?
            .checked_add(1)?,
    );
    let table = query.input.operands.pop()?;
    *q.input.operands.last_mut()? = table;
    for (p, e) in q.output.columns.iter_mut().zip(targets) {
        p.expression = e;
    }
    q.predicates.push(test);
    q.input.joins.nodes.push((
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
    q.input.joins.roots = vec![id];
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

// Move an independent product input ahead of a derived pair and apply
// the parent's point restriction before testing the pair's inequality.
// Keep projection order independent of the new physical range order.
fn pull_restricted_pair(q: &mut Scope<'_>) -> Option<()> {
    use query::{Comparison, Predicate};
    fn pair(q: &Scope<'_>) -> bool {
        super::simple_subquery(q)
            && q.input.operands.len() == 2
            && q.input.joins.roots.len() == 2
            && q.input.joins
                .nodes
                .iter()
                .all(|(_, s)| matches!(s, Source::Table(_)))
            && !q.output.distinct
            && !q.input.straight
            && q.output.window_columns.is_empty()
            && q.definitions.is_empty()
            && q.output.columns
                .iter()
                .all(|t| matches!(t.expression, Expr::Column(ColumnRef::Column(_))))
    }
    let [Entry::Derived {
        query: child,
        lateral: false,
        joined: false,
        snapshot: None,
        hybrid_search: false,
        ..
    }, Entry::Scan(driver)] = q.input.operands.as_slice()
    else {
        return None;
    };
    if !pair(q)
        || !pair(child)
        || driver.sampling.is_some()
        || !child
            .input.operands
            .iter()
            .all(|e| matches!(e,Entry::Scan(t) if t.sampling.is_none()))
    {
        return None;
    }
    let [edge @ Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(a)),
        right: Expr::Column(ColumnRef::Column(b)),
        operator,
        ..
    }] = child.predicates.as_slice()
    else {
        return None;
    };
    if a.relation == b.relation
        || !edge.is_immutable()
        || !a.column_type.sql_type.is_signed_integer()
        || a.column_type.sql_type != b.column_type.sql_type
        || !matches!(
            operator.operation(),
            Some(
                Comparison::Ne | Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge
            )
        )
    {
        return None;
    }
    let [point @ Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(v)),
        right: Expr::SignedInteger { .. },
        operator,
        ..
    }] = q.predicates.as_slice()
    else {
        return None;
    };
    if v.relation.0 != 0 || !point.is_immutable() || operator.operation() != Some(Comparison::Eq) {
        return None;
    }
    let ColumnIdentity::Output(pos) = v.identity else {
        return None;
    };
    let Expr::Column(ColumnRef::Column(key)) = &child.output.columns.get(pos.0)?.expression else {
        return None;
    };
    let at = key.relation.0;
    let shift = |mut v: query::Var| {
        v.relation.0 = if v.relation.0 == at { 1 } else { 2 };
        Expr::Column(ColumnRef::Column(v))
    };
    let expand = |mut v: query::Var| match (v.relation.0, v.identity) {
        (0, ColumnIdentity::Output(i)) => {
            let Expr::Column(ColumnRef::Column(x)) = &child.output.columns.get(i.0)?.expression else {
                return None;
            };
            Some(shift(x.clone()))
        }
        (1, _) => {
            v.relation.0 = 0;
            Some(Expr::Column(ColumnRef::Column(v)))
        }
        _ => None,
    };
    let targets = q
        .output.columns
        .iter()
        .map(|t| match &t.expression {
            Expr::Column(ColumnRef::Column(v)) => expand(v.clone()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let mut edge = edge.clone();
    edge.substitute_columns(&mut |v, _| Some(shift(v)));
    let mut point = point.clone();
    point.substitute_columns(&mut |v, _| expand(v));
    let Entry::Derived {
        query: mut child, ..
    } = q.input.operands.remove(0)
    else {
        unreachable!()
    };
    child.input.operands.swap(0, at);
    q.input.operands.extend(child.input.operands);
    q.predicates = vec![point, edge];
    for (t, e) in q.output.columns.iter_mut().zip(targets) {
        t.expression = e
    }
    q.input.joins.nodes = (0..3)
        .map(|i| (SourceId(i), Source::Table(RelationIndex(i))))
        .collect();
    q.input.joins.roots = (0..3).map(SourceId).collect();
    Some(())
}
