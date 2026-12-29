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
use crate::logical_plan::scope::{Operand as Entry, Scope, SetInput};
use super::simple_subquery;
use query::{ColumnIdentity, ColumnRef, Expr, JoinKind, Predicate, RelationIndex, Source, SourceId};

pub(super) fn plain(q: &Scope<'_>) -> bool {
    simple_subquery(q)
        && q.predicates.is_empty()
        && q.definitions.is_empty()
        && !q.output.distinct
        && !q.input.straight
        && q.output.window_columns.is_empty()
}

fn singleton(q: &Scope<'_>) -> bool {
    q.input.operands.is_empty()
        && q.input.joins.roots.is_empty()
        && plain(q)
        && q.output.columns.iter().all(|p| {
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

fn expand(q: &Scope<'_>, e: &Expr) -> Option<Expr> {
    let Expr::Column(ColumnRef::Column(v)) = e else {
        return None;
    };
    let mut v = v.clone();
    match q.input.operands.get(v.relation.0)? {
        Entry::Scan(_) => {
            v.relation = RelationIndex(0);
            Some(Expr::Column(ColumnRef::Column(v)))
        }
        Entry::Derived { query, .. } => {
            let ColumnIdentity::Output(index) = v.identity else {
                return None;
            };
            let mut value = query.output.columns.get(index.0)?.expression.clone();
            if let Expr::OuterColumn { levels, .. } = &mut value {
                *levels = levels.checked_sub(1)?;
            }
            Some(value)
        }
        _ => None,
    }
}

fn simplify(q: &mut Scope<'_>) -> Option<()> {
    if !plain(q) || q.input.operands.len() != 2 {
        return None;
    }
    let Source::Join {
        kind: JoinKind::Inner,
        conditions,
        ..
    } = q.input.joins.single_root()?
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
    for (i, entry) in q.input.operands.iter().enumerate() {
        match entry {
            Entry::Scan(_) if kept.is_none() => kept = Some(i),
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
        .output.columns
        .iter()
        .map(|p| expand(q, &p.expression))
        .collect::<Option<Vec<_>>>()?;
    for (column, value) in q.output.columns.iter_mut().zip(targets) {
        column.expression = value;
    }
    q.input.joins.nodes.clear();
    q.input.joins.roots.clear();
    if let Some(i) = kept {
        q.input.operands.remove(1 - i);
        q.input.joins
            .nodes
            .push((SourceId(0), Source::Table(RelationIndex(0))));
        q.input.joins.roots.push(SourceId(0));
    } else {
        q.input.operands.clear();
    }
    Some(())
}

// A strict local comparison on a forwarded table column can run before
// the remaining projection. It cannot depend on a row from the left.
fn local(p: &Predicate, index: RelationIndex, q: &Scope<'_>) -> Option<Predicate> {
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
            let value = &q.output.columns.get(id.0)?.expression;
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

pub(super) fn literal_source(entry: &Entry<'_>) -> bool {
    matches!(entry, Entry::Derived {
        query, hybrid_search: false, snapshot: None, lateral: false, ..
    } if singleton(query) && query.output.columns.iter().all(|p|
        !matches!(p.expression, Expr::OuterColumn { .. })))
}

// A join of two single rows on TRUE yields exactly one row, even
// for FULL JOIN. ANY and ALL over that row both reduce to one comparison.
// Keep the bound comparison operator and null semantics intact.
fn fold_membership(q: &mut Scope<'_>) -> Option<()> {
    let [rhs] = q.apply.as_slice() else {
        return None;
    };
    let [Predicate::Compare {
        left,
        right: Expr::Quantified { query, .. },
        ..
    }] = q.predicates.as_slice()
    else {
        return None;
    };
    let [target] = rhs.output.columns.as_slice() else {
        return None;
    };
    if !matches!(
        **query,
        Expr::Subquery {
            index: 0,
            width: 1,
            ..
        }
    ) || !matches!(q.input.joins.single_root()?, Source::Table(_))
        || q.input.operands.len() != 1
        || !literal_source(&q.input.operands[0])
        || q.input.set.is_some()
        || q.group.is_some()
        || !q.having.is_empty()
        || q.input.lock.is_some()
        || !q.order.is_empty()
        || !q.output.window_columns.is_empty()
        || !q.definitions.is_empty()
        || !plain(rhs)
        || rhs.input.operands.len() != 2
        || !rhs.input.operands.iter().all(literal_source)
    {
        return None;
    }
    let Source::Join {
        kind: JoinKind::Inner | JoinKind::Left | JoinKind::Right | JoinKind::Full,
        conditions,
        keys,
        ..
    } = rhs.input.joins.single_root()?
    else {
        return None;
    };
    if !keys.is_empty()
        || !conditions
            .iter()
            .all(|p| matches!(p, Predicate::Truth(Expr::Boolean(true))))
    {
        return None;
    }
    let a = expand(q, left)?;
    let b = expand(rhs, &target.expression)?;
    let outputs = q
        .output.columns
        .iter()
        .map(|p| expand(q, &p.expression))
        .collect::<Option<Vec<_>>>()?;
    let Predicate::Compare { left, right, .. } = &mut q.predicates[0] else {
        return None;
    };
    *left = a;
    *right = b;
    for (out, value) in q.output.columns.iter_mut().zip(outputs) {
        out.expression = value;
    }
    q.input.operands.clear();
    q.input.joins.nodes.clear();
    q.input.joins.roots.clear();
    q.apply.clear();
    Some(())
}

// Traverse only preserved join inputs. A base NOT NULL constraint
// cannot prove anything about a slot introduced by null extension.
fn preserved(q: &Scope<'_>) -> Vec<bool> {
    let mut required = vec![false; q.input.operands.len()];
    let mut pending = q.input.joins.roots.clone();
    while let Some(id) = pending.pop() {
        match q.input.joins.get(id) {
            Some(Source::Table(i)) if i.0 < required.len() => required[i.0] = true,
            Some(Source::Join {
                kind, left, right, ..
            }) => {
                if !matches!(kind, JoinKind::Full | JoinKind::Right) {
                    pending.push(*left);
                }
                if !matches!(kind, JoinKind::Full | JoinKind::Left | JoinKind::Anti) {
                    pending.push(*right);
                }
            }
            _ => {}
        }
    }
    required
}

// A direct outer reference is fixed for the duration of each UNION ALL
// arm. Stay above row limits and never push into a nullable join input.
fn push_union_filter(q: &mut Scope<'_>) -> Option<()> {
    let (v, nonnull) = match q.predicates.as_slice() {
        [Predicate::Truth(Expr::Column(ColumnRef::Column(v)))] => (v, false),
        [Predicate::NullTest {
            operand: Expr::Column(ColumnRef::Column(v)),
            negated: true,
            row_width: None,
        }] => (v, true),
        _ => return None,
    };
    let ColumnIdentity::Output(field) = v.identity else {
        return None;
    };
    let last = v.relation;
    if last.0 == 0 || last.0 + 1 != q.input.operands.len() || q.input.lock.is_some() {
        return None;
    }
    let required = preserved(q);
    if !required[last.0] {
        return None;
    }
    let Entry::Derived {
        query,
        lateral: true,
        snapshot: None,
        hybrid_search: false,
        ..
    } = q.input.operands.get_mut(last.0)?
    else {
        return None;
    };
    if query.limit.is_some()
        || !query.order.is_empty()
        || !query.predicates.is_empty()
        || query.output.distinct
        || query.input.lock.is_some()
    {
        return None;
    }
    let set = query.input.set.as_mut()?;
    if set.operator != sql_types::query::SetOperator::UnionAll {
        return None;
    }
    let SetInput::Compound(branches) = &mut set.input else {
        return None;
    };
    for branch in &*branches {
        let child = branch;
        if !plain(child)
            || !child.input.operands.is_empty()
            || !child.input.joins.roots.is_empty()
            || child.output.columns.len() != 1
            || !matches!(
                child.output.columns.get(field.0)?.expression,
                Expr::Boolean(_) | Expr::OuterColumn { .. }
            )
        {
            return None;
        }
    }
    for branch in branches {
        let expr = &branch.output.columns[field.0].expression;
        if nonnull {
            let guaranteed = match expr {
                Expr::OuterColumn {
                    levels: 1,
                    value: ColumnRef::Column(v),
                } => !v.column_type.nullable && required.get(v.relation.0) == Some(&true),
                Expr::Boolean(_) => true,
                _ => false,
            };
            if !guaranteed {
                branch.predicates.push(Predicate::NullTest {
                    operand: expr.clone(),
                    negated: true,
                    row_width: None,
                });
            }
        } else if !matches!(expr, Expr::Boolean(true)) {
            branch.predicates.push(Predicate::Truth(expr.clone()));
        }
    }
    q.predicates.clear();
    Some(())
}

pub(super) fn pull_up(q: &mut Scope<'_>) {
    push_union_filter(q);
    fold_membership(q);
    fold_grouped_scan(q);
    prune_forwarded_tail(q);
    let mut reduced = Vec::new();
    for (i, relation) in q.input.operands.iter_mut().enumerate() {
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
        if query.output.row_presence && simplify(query).is_some() {
            reduced.push(RelationIndex(i));
        }
    }
    if reduced.is_empty() {
        return;
    }
    let leaves = q
        .input.joins
        .nodes
        .iter()
        .filter_map(|(id, node)| match node {
            Source::Table(i) if reduced.contains(i) => Some((*id, *i)),
            _ => None,
        })
        .collect::<Vec<_>>();
    for (_, node) in &mut q.input.joins.nodes {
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
        let Entry::Derived { query, .. } = &mut q.input.operands[index.0] else {
            continue;
        };
        if let Some(filters) = conditions
            .iter()
            .map(|p| local(p, *index, query))
            .collect::<Option<Vec<_>>>()
        {
            query.predicates.extend(filters);
            conditions.clear();
        }
    }
}

/// A final LATERAL result can supply a row without supplying any values.
/// Keep its OFFSET/LIMIT and projection shape. Only replace direct outer
/// references, which have no evaluation effects, when no consumer remains.
pub(super) fn prune_forwarded_tail(q: &mut Scope<'_>) {
    let Some(last) = q.input.operands.len().checked_sub(1) else {
        return;
    };
    if !plain(q)
        || !q.output.columns.iter().all(
            |p| matches!(&p.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0<last),
        )
        || q.input.joins.nodes.iter().any(|(_, node)| {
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
    }) = q.input.operands.last_mut()
    else {
        return;
    };
    if !child.input.operands.is_empty()
        || child.output.distinct
        || child.input.set.is_some()
        || !child.order.is_empty()
        || child.group.is_some()
        || !child.apply.is_empty()
        || !child.predicates.is_empty()
        || !child.having.is_empty()
        || !child.definitions.is_empty()
    {
        return;
    }
    for item in &mut child.output.columns {
        let Expr::OuterColumn {
            value: ColumnRef::Column(v),
            ..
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

/// A one-row literal source can be substituted into a lateral grouping
/// expression over a single scan. When another source consumes that
/// projection, retain its evaluation boundary instead.
pub fn grouped_scan(q: &Scope<'_>) -> Option<Expr> {
    let g = q.group.as_ref()?;
    if g.rollup
        || g.sets.is_empty()
        || !g.dependencies.is_empty()
        || !q.predicates.is_empty()
        || !q.having.is_empty()
        || !q.order.is_empty()
        || !q.apply.is_empty()
        || q.output.distinct
        || q.input.lock.is_some()
        || q.input.set.is_some()
        || !q.definitions.is_empty()
        || !q.output.window_columns.is_empty()
        || q.input.joins.roots.len() != 2
    {
        return None;
    }
    let [key] = g.keys.as_slice() else {
        return None;
    };
    let [target] = q.output.columns.as_slice() else {
        return None;
    };
    if super::key_output(&q.output.columns, &key.expression) != Some(0) {
        return None;
    }
    let Expr::Column(ColumnRef::Column(v)) = &target.expression else {
        return None;
    };
    let ColumnIdentity::Output(i) = v.identity else {
        return None;
    };
    let [Entry::Derived {
        query: one,
        lateral: false,
        snapshot: None,
        hybrid_search: false,
        ..
    }, Entry::Derived {
        query: body,
        lateral: true,
        snapshot: None,
        hybrid_search: false,
        ..
    }] = q.input.operands.as_slice()
    else {
        return None;
    };
    if v.relation.0 != 1
        || !singleton(one)
        || !plain(body)
        || body.output.columns.len() != 1
        || !matches!(body.input.operands.as_slice(), [Entry::Scan(_)])
    {
        return None;
    }
    let mut expr = body.output.columns.get(i.0)?.expression.clone();
    let Expr::Call {
        function: query::Function::Procedure(proc),
        operands,
        ..
    } = &expr
    else {
        return None;
    };
    if proc.operator.is_none()
        || !expr.is_immutable()
        || expr.contains_set_returning_call()
        || !operands.iter().all(|e| {
            matches!(
                e,
                Expr::Column(ColumnRef::Column(_))
                    | Expr::OuterColumn {
                        levels: 1,
                        value: ColumnRef::Column(_)
                    }
                    | Expr::SignedInteger { .. }
            )
        })
    {
        return None;
    }
    let mut folded = false;
    let mut valid = true;
    expr.substitute_columns(&mut |v, level| {
        if level == 0 {
            return None;
        }
        let ColumnIdentity::Output(index) = v.identity else {
            valid = false;
            return None;
        };
        if level != 1 || v.relation.0 != 0 {
            valid = false;
            return None;
        }
        let Some(t) = one.output.columns.get(index.0) else {
            valid = false;
            return None;
        };
        if !matches!(t.expression, Expr::SignedInteger { .. }) {
            valid = false;
            return None;
        }
        folded = true;
        Some(t.expression.clone())
    });
    (valid && folded).then_some(expr)
}

fn fold_grouped_scan(q: &mut Scope<'_>) {
    let Some(expr) = grouped_scan(q) else { return };
    let Some(Entry::Derived { query: body, .. }) = q.input.operands.pop() else {
        unreachable!()
    };
    q.input.operands = body.input.operands;
    q.input.joins = body.input.joins;
    q.output.columns[0].expression = expr.clone();
    let key = &mut q.group.as_mut().unwrap().keys[0];
    if !matches!(key.expression, Expr::OutputRef { .. }) {
        key.expression = expr;
    }
}
