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

pub(super) fn plain(q: &Query<'_>) -> bool {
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

pub(super) fn literal_source(entry: &Entry<'_>) -> bool {
    matches!(entry, Entry::Derived {
        query, hybrid_search: false, snapshot: None, lateral: false, ..
    } if singleton(query) && query.projection.iter().all(|p|
        !matches!(p.expression, Expr::OuterColumn { .. })))
}

// A join of two single rows on TRUE yields exactly one row, even
// for FULL JOIN. ANY and ALL over that row both reduce to one comparison.
// Keep the bound comparison operator and null semantics intact.
fn fold_membership(q: &mut Query<'_>) -> Option<()> {
    let [rhs] = q.subqueries.as_slice() else {
        return None;
    };
    let [Predicate::Compare {
        left,
        right: Expr::Quantified { query, .. },
        ..
    }] = q.filter.as_slice()
    else {
        return None;
    };
    let [target] = rhs.projection.as_slice() else {
        return None;
    };
    if !matches!(
        **query,
        Expr::Subquery {
            index: 0,
            width: 1,
            ..
        }
    ) || !matches!(q.sources.single_root()?, Source::Table(_))
        || q.relations.len() != 1
        || !literal_source(&q.relations[0])
        || q.set.is_some()
        || q.grouping.is_some()
        || !q.having.is_empty()
        || q.lock.is_some()
        || !q.order.is_empty()
        || !q.named_window_columns.is_empty()
        || !q.common_tables.is_empty()
        || !plain(rhs)
        || rhs.relations.len() != 2
        || !rhs.relations.iter().all(literal_source)
    {
        return None;
    }
    let Source::Join {
        kind: JoinKind::Inner | JoinKind::Left | JoinKind::Right | JoinKind::Full,
        conditions,
        keys,
        ..
    } = rhs.sources.single_root()?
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
        .projection
        .iter()
        .map(|p| expand(q, &p.expression))
        .collect::<Option<Vec<_>>>()?;
    let Predicate::Compare { left, right, .. } = &mut q.filter[0] else {
        return None;
    };
    *left = a;
    *right = b;
    for (out, value) in q.projection.iter_mut().zip(outputs) {
        out.expression = value;
    }
    q.relations.clear();
    q.sources.nodes.clear();
    q.sources.roots.clear();
    q.subqueries.clear();
    Some(())
}

// Expose restrictions on a forwarding projection to the product's join
// planner. Keep the projection itself so output slots and row multiplicity
// are unchanged. Move the whole filter or leave its evaluation order intact.
fn push_product_filter(q: &mut Query<'_>) -> Option<()> {
    // An outer equality may prove that DISTINCT needs just one row.
    // Preserve early termination for both implicit and explicit limits.
    if q.filter.is_empty()
        || q.limit.is_some()
        || q.options.distinct
        || q.lock.is_some()
        || !q.subqueries.is_empty()
        || q.set.is_some()
    {
        return None;
    }
    let Source::Table(index) = q.sources.single_root()? else {
        return None;
    };
    let [Entry::Derived {
        query,
        lateral: false,
        joined: false,
        snapshot: None,
        hybrid_search: false,
        ..
    }] = q.relations.as_mut_slice()
    else {
        return None;
    };
    if !plain(query)
        || query.relations.len() < 2
        || !query.relations.iter().all(|entry| {
            matches!(entry, Entry::Table(table) if table.sampling.is_none() && table.snapshot.is_none())
        })
        || !query.sources.nodes.iter().all(|(_, source)| match source {
            Source::Table(_) => true,
            Source::Join { kind, conditions, keys, .. } => {
                *kind == JoinKind::Inner && conditions.is_empty() && keys.is_empty()
            }
        })
        || !query
            .projection
            .iter()
            .all(|item| matches!(item.expression, Expr::Column(ColumnRef::Column(_))))
    {
        return None;
    }
    query.filter = q
        .filter
        .iter()
        .map(|test| local(test, *index, query))
        .collect::<Option<_>>()?;
    q.filter.clear();
    Some(())
}

// Traverse only preserved join inputs. A base NOT NULL constraint
// cannot prove anything about a slot introduced by null extension.
fn preserved(q: &Query<'_>) -> Vec<bool> {
    let mut required = vec![false; q.relations.len()];
    let mut pending = q.sources.roots.clone();
    while let Some(id) = pending.pop() {
        match q.sources.get(id) {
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
fn push_union_filter(q: &mut Query<'_>) -> Option<()> {
    let (v, nonnull) = match q.filter.as_slice() {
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
    if last.0 == 0 || last.0 + 1 != q.relations.len() || q.lock.is_some() {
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
    } = q.relations.get_mut(last.0)?
    else {
        return None;
    };
    if query.limit.is_some()
        || !query.order.is_empty()
        || !query.filter.is_empty()
        || query.options.distinct
        || query.lock.is_some()
    {
        return None;
    }
    let set = query.set.as_mut()?;
    if set.operator != sql_types::query::SetOperator::UnionAll {
        return None;
    }
    let query::SetInput::Compound(branches) = &mut set.input else {
        return None;
    };
    for branch in &*branches {
        let child = &branch.query;
        if !plain(child)
            || !child.relations.is_empty()
            || !child.sources.roots.is_empty()
            || child.projection.len() != 1
            || !matches!(
                child.projection.get(field.0)?.expression,
                Expr::Boolean(_) | Expr::OuterColumn { .. }
            )
        {
            return None;
        }
    }
    for branch in branches {
        let expr = &branch.query.projection[field.0].expression;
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
                branch.query.filter.push(Predicate::NullTest {
                    operand: expr.clone(),
                    negated: true,
                    row_width: None,
                });
            }
        } else if !matches!(expr, Expr::Boolean(true)) {
            branch.query.filter.push(Predicate::Truth(expr.clone()));
        }
    }
    q.filter.clear();
    Some(())
}

pub(super) fn pull_up(q: &mut Query<'_>) {
    push_product_filter(q);
    push_union_filter(q);
    fold_membership(q);
    fold_grouped_scan(q);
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
pub(super) fn prune_forwarded_tail(q: &mut Query<'_>) {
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
pub fn grouped_scan(q: &Query<'_>) -> Option<Expr> {
    let g = q.grouping.as_ref()?;
    if g.rollup
        || g.sets.is_empty()
        || !g.dependencies.is_empty()
        || !q.filter.is_empty()
        || !q.having.is_empty()
        || !q.order.is_empty()
        || !q.subqueries.is_empty()
        || q.options.distinct
        || q.lock.is_some()
        || q.set.is_some()
        || !q.common_tables.is_empty()
        || !q.named_window_columns.is_empty()
        || q.sources.roots.len() != 2
    {
        return None;
    }
    let [key] = g.keys.as_slice() else {
        return None;
    };
    let [target] = q.projection.as_slice() else {
        return None;
    };
    if super::key_output(&q.projection, &key.expression) != Some(0) {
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
    }] = q.relations.as_slice()
    else {
        return None;
    };
    if v.relation.0 != 1
        || !singleton(one)
        || !plain(body)
        || body.projection.len() != 1
        || !matches!(body.relations.as_slice(), [Entry::Table(_)])
    {
        return None;
    }
    let mut expr = body.projection.get(i.0)?.expression.clone();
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
        let Some(t) = one.projection.get(index.0) else {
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

fn fold_grouped_scan(q: &mut Query<'_>) {
    let Some(expr) = grouped_scan(q) else { return };
    let Some(Entry::Derived { query: body, .. }) = q.relations.pop() else {
        unreachable!()
    };
    q.relations = body.relations;
    q.sources = body.sources;
    q.projection[0].expression = expr.clone();
    let key = &mut q.grouping.as_mut().unwrap().keys[0];
    if !matches!(key.expression, Expr::OutputRef { .. }) {
        key.expression = expr;
    }
}
