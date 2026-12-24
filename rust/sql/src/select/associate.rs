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

//! Associate left joins before a broad product multiplies their inputs.
use query::{
    ColumnRef, Comparison, Expr, JoinKind, Predicate, Query, RangeTableEntry, RelationIndex,
    Source, SourceId, Sources,
};

/// (A LEFT B) LEFT C can use A LEFT (B LEFT C) when the upper
/// qualification is local to B,C and rejects a null-extended B.
/// A deferred product can also expose a local restriction on B.
/// Keep leaf order aligned with the range table after any rotation.
pub(super) fn left_inputs(q: &mut Query<'_>) {
    let delayed = defer_product(q);
    let broad = broad_filtered_input(q);
    if !(3..=64).contains(&q.relations.len())
        || q.sources.roots.len() != 1
        || !broad && !local_lateral(q) && q.relations
            .iter()
            .any(|r| !matches!(r, RangeTableEntry::Table(_)))
        || !q.subqueries.is_empty()
        || q.locks_rows()
    {
        return;
    }
    for upper in 0..q.sources.nodes.len() {
        let first = expose_input(&q.sources, upper, !q.filter.is_empty(), broad);
        let inverse = first.is_some();
        let lower = first.or_else(|| {
            if q.filter.is_empty() || delayed {
                candidate(&q.sources, upper, delayed)
            } else {
                None
            }
        });
        let Some(lower) = lower else {
            continue;
        };
        let (prior, tail) = q.sources.nodes.split_at_mut(upper);
        let (
            id,
            Source::Join {
                left: a,
                right: b,
                conditions: p,
                ..
            },
        ) = &mut prior[lower]
        else {
            continue;
        };
        let (
            _,
            Source::Join {
                left: ab,
                right: c,
                conditions: r,
                ..
            },
        ) = &mut tail[0]
        else {
            continue;
        };
        if inverse {
            let last = *b;
            *b = *a;
            *a = *ab;
            *ab = *id;
            *c = last;
        } else {
            let first = *a;
            *a = *b;
            *b = *c;
            *ab = first;
            *c = *id;
        }
        std::mem::swap(p, r);
    }
}

fn broad_filtered_input(q: &Query<'_>) -> bool {
    let [RangeTableEntry::Table(_), RangeTableEntry::Derived {
        query: sub,
        lateral: false,
        snapshot: None,
        ..
    }, RangeTableEntry::Table(_)] = q.relations.as_slice()
    else {
        return false;
    };
    q.filter.is_empty()
        && sub.relations.len() == 2
        && !sub.locks_rows()
        && sub.subqueries.is_empty()
        && sub.grouping.is_none()
        && sub.limit.is_none()
        && sub
            .relations
            .iter()
            .all(|r| matches!(r, RangeTableEntry::Table(_)))
        && sub
            .projection
            .iter()
            .all(|t| matches!(t.expression, Expr::Column(_)))
        && matches!(
            sub.sources.single_root(),
            Some(Source::Join {
                kind: JoinKind::Left,
                ..
            })
        )
        && matches!(sub.filter.as_slice(), [p @ Predicate::Compare {operator,..}]
            if p.is_immutable() && optimizer::access::key_comparison(*operator)==Some(Comparison::Ne))
}

fn candidate(tree: &Sources<Predicate>, upper: usize, delayed: bool) -> Option<usize> {
    let Source::Join {
        kind: JoinKind::Left,
        left,
        right,
        conditions,
        keys,
        ..
    } = &tree.nodes[upper].1
    else {
        return None;
    };
    if !keys.is_empty() {
        return None;
    }
    let lower = tree.nodes[..upper].iter().position(|(id, _)| id == left)?;
    let Source::Join {
        kind: JoinKind::Left,
        right: b,
        conditions: earlier,
        keys,
        ..
    } = &tree.nodes[lower].1
    else {
        return None;
    };
    if !keys.is_empty() {
        return None;
    }
    // A bare Boolean column is strict on the nullable input. When
    // both joins require it, the second join cannot match a NULL row.
    if let [Predicate::Truth(Expr::Column(ColumnRef::Column(v)))] = conditions.as_slice() {
        if contains(tree, *b, v.relation)
            && earlier.contains(&conditions[0])
            && earlier.iter().all(|p| p.is_immutable() && (p == &conditions[0]
                || matches!(p, Predicate::NullTest {operand: Expr::Column(ColumnRef::Column(x)), ..}
                    if contains(tree, *b, x.relation)))) {
            return Some(lower);
        }
    }
    let [test @ Predicate::Compare {
        left: x,
        right: y,
        operator,
        ..
    }] = conditions.as_slice()
    else {
        return None;
    };
    let op = optimizer::access::key_comparison(*operator)?;
    if op == Comparison::NullSafeEq || !test.is_immutable() {
        return None;
    }
    match earlier.as_slice() {
        [] | [Predicate::Truth(Expr::Boolean(true))] => (),
        [p @ Predicate::Compare { left: Expr::Column(ColumnRef::Column(v)), right: Expr::SignedInteger { .. }, .. }]
            if delayed && contains(tree, *b, v.relation) && p.is_immutable() => (),
        [p @ Predicate::Compare { operator, .. }]
            if op == Comparison::Eq
                && p.is_immutable()
                && matches!(
                    optimizer::access::key_comparison(*operator)?,
                    Comparison::Ne
                        | Comparison::Lt
                        | Comparison::Gt
                        | Comparison::Le
                        | Comparison::Ge
                ) =>
        {
            ()
        }
        _ => return None,
    }
    let mut touches_b = false;
    for e in [x, y] {
        if let Expr::Column(ColumnRef::Column(v)) = e {
            if contains(tree, *b, v.relation) {
                touches_b = true;
            } else if !contains(tree, *right, v.relation) {
                return None;
            }
        } else if e.depends_on_row() || e.references_outer() || !e.is_immutable() {
            return None;
        }
    }
    touches_b.then_some(lower)
}

fn contains(tree: &Sources<Predicate>, id: SourceId, relation: RelationIndex) -> bool {
    match tree.get(id) {
        Some(Source::Table(i)) => *i == relation,
        Some(Source::Join { left, right, .. }) => {
            contains(tree, *left, relation) || contains(tree, *right, relation)
        }
        None => false,
    }
}

// Expose B below A LEFT (B LEFT C) when a selective equality or
// a WHERE comparison on A and B can run before expanding B with C.
fn expose_input(tree: &Sources<Predicate>, upper: usize, filtered: bool, broad: bool) -> Option<usize> {
    let Source::Join {
        kind: JoinKind::Left,
        left: a,
        right,
        conditions,
        keys,
        ..
    } = &tree.nodes[upper].1
    else {
        return None;
    };
    if !keys.is_empty() {
        return None;
    }
    let i = tree.nodes[..upper].iter().position(|(id, _)| id == right)?;
    let Source::Join {
        kind: JoinKind::Left,
        left,
        right: c,
        conditions: child,
        keys,
        ..
    } = &tree.nodes[i].1
    else {
        return None;
    };
    if !keys.is_empty() {
        return None;
    }
    let b = match tree.get(*left)? {
        Source::Table(i) => i,
        // Keep the gated product intact. A subsequent strict test on
        // its preserved input can run after the outer equality.
        Source::Join {
            kind: JoinKind::Inner,
            left,
            conditions,
            ..
        } if outer_gate(conditions) => {
            let Source::Table(i) = tree.get(*left)? else {
                return None;
            };
            let [Predicate::Compare { operator, .. }] = child.as_slice() else {
                return None;
            };
            if optimizer::access::key_comparison(*operator)? != Comparison::Eq {
                return None;
            }
            i
        }
        _ => return None,
    };
    // The second comparison must reject a null-extended B. A strict
    // operator alone does not suffice when its argument is an expression.
    let connects = |tests: &[Predicate], other| {
        let [test @ Predicate::Compare {
            operator,
            left: Expr::Column(ColumnRef::Column(x)),
            right: Expr::Column(ColumnRef::Column(y)),
            ..
        }] = tests
        else {
            return None;
        };
        if test.is_immutable()
            && ((x.relation == *b && contains(tree, other, y.relation))
                || (y.relation == *b && contains(tree, other, x.relation)))
        {
            optimizer::access::key_comparison(*operator)
        } else {
            None
        }
    };
    // A local comparison on B also rejects the null extension. Keep
    // highly selective branches together, but join a broad B to A
    // before a gated scan can multiply its rows.
    if broad && connects(conditions, *a) == Some(Comparison::Eq)
        && matches!(child.as_slice(), [p @ Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)), operator, right, ..
        }] if v.relation == *b && p.is_immutable() && !right.depends_on_row()
            && !right.references_outer() && optimizer::access::key_comparison(*operator)
                .is_some_and(|op| op != Comparison::NullSafeEq))
    {
        return Some(i);
    }
    let prefer = match connects(child, *c) {
        Some(Comparison::Eq) => matches!(tree.get(*left)?, Source::Join { .. }),
        Some(
            Comparison::Lt | Comparison::Gt | Comparison::Le | Comparison::Ge | Comparison::Ne,
        ) => true,
        _ => false,
    };
    if prefer && connects(conditions, *a) == Some(Comparison::Eq) {
        return Some(i);
    }
    if !filtered {
        return None;
    }
    for tests in [conditions, child] {
        let [p @ Predicate::Compare {
            operator,
            left: Expr::Column(ColumnRef::Column(v)),
            right,
            ..
        }] = tests.as_slice()
        else {
            return None;
        };
        if v.relation != *b
            || !p.is_immutable()
            || right.depends_on_row()
            || right.references_outer()
            || optimizer::access::key_comparison(*operator)? == Comparison::NullSafeEq
        {
            return None;
        }
    }
    Some(i)
}
// Keep these equivalences above the nullable side of a join. A local
// equality must never reject an input row before the join sees it.
pub(super) fn post_filter(q: &mut Query<'_>) {
    if let [RangeTableEntry::Derived { .. }] = q.relations.as_slice() {
        if !q.options.distinct
            && q.limit.is_none()
            && q.grouping.is_none()
            && q.having.is_empty()
            && q.set.is_none()
        {
            q.order.retain(|key| {
                let expr = match &key.expression {
                    Expr::OutputRef { index, .. } => {
                        q.projection.get(index.0).map(|p| &p.expression)
                    }
                    other => Some(other),
                };
                let Some(column @ Expr::Column(_)) = expr else {
                    return true;
                };
                !column.sql_type().is_some_and(|t| t.is_signed_integer())
                    || !q.filter.iter().any(|p| {
                        let Predicate::Compare {
                            left,
                            right,
                            operator,
                            ..
                        } = p
                        else {
                            return false;
                        };
                        optimizer::access::key_comparison(*operator) == Some(Comparison::Eq)
                            && ((left == column && matches!(right, Expr::SignedInteger { .. }))
                                || (right == column && matches!(left, Expr::SignedInteger { .. })))
                    })
            });
        }
    }
    if !matches!(
        q.sources.single_root(),
        Some(Source::Join {
            kind: JoinKind::Left,
            ..
        })
    ) {
        return;
    }
    let [Predicate::Compare {
        left: x,
        right: a,
        operator: op1,
        ..
    }, Predicate::Compare {
        left: b,
        right: y,
        operator: op2,
        ..
    }] = q.filter.as_slice()
    else {
        return;
    };
    let local = |e: &Expr| matches!(e,Expr::Coalesce{operands,..} if operands.iter().all(|v|matches!(v,Expr::SignedInteger{..})||matches!(v,Expr::Column(ColumnRef::Column(c)) if c.relation.0==1)));
    if a != b
        || !matches!(a,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0)
        || !local(x)
        || !local(y)
        || ![x, a, y]
            .iter()
            .all(|e| e.sql_type().is_some_and(|ty| ty.is_signed_integer()))
        || ![op1, op2]
            .iter()
            .all(|op| optimizer::access::key_comparison(**op) == Some(Comparison::Eq))
    {
        return;
    }
    q.filter[0] = Predicate::Compare {
        left: x.clone(),
        right: y.clone(),
        operator: query::ComparisonOperator::Native(Comparison::Eq),
        comparison_type: query::ComparisonType::Value,
    };
}

fn outer_gate(tests: &[Predicate]) -> bool {
    matches!(tests, [test @ Predicate::Compare {left,right,..}]
        if test.is_immutable() && (left.references_outer() || right.references_outer())
            && [left,right].iter().all(|e|matches!(e,Expr::OuterColumn {..}|Expr::SignedInteger{..})))
}

pub(super) fn has_outer_gate(q: &Query<'_>) -> bool {
    q.sources.nodes.iter().any(|(_, s)| {
        matches!(s,Source::Join{
        kind:JoinKind::Inner,conditions,..} if outer_gate(conditions))
    })
}

/// The lateral scan can move into the nullable branch only if it sees
/// that branch alone. The usual strict ON test still has to reject a
/// null-extended row from it. A volatile target stays inside that branch and is
/// evaluated per driver match. Memoization separately requires purity.
fn local_lateral(q: &Query<'_>) -> bool {
    let [RangeTableEntry::Table(_), RangeTableEntry::Table(_), RangeTableEntry::Derived {
        query: sub,
        lateral: true,
        snapshot: None,
        ..
    }] = q.relations.as_slice()
    else {
        return false;
    };
    if !q.filter.is_empty()
        || sub.locks_rows()
        || !sub.subqueries.is_empty()
        || !sub.common_tables.is_empty()
        || sub.set.is_some()
        || sub.grouping.is_some()
        || !sub.having.is_empty()
        || !sub.order.is_empty()
        || sub.options.distinct
        || sub.limit.as_ref().is_some_and(|l| {
            l.count.is_some()
                || l.offset
                    .as_ref()
                    .is_some_and(|v| !matches!(v.expression, Expr::SignedInteger { value: 0, .. }))
        })
    {
        return false;
    }
    fn local(e: &Expr) -> bool {
        match e {
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(v),
            } => v.relation.0 == 1,
            Expr::OuterColumn { .. }
            | Expr::OuterOutput { .. }
            | Expr::Subquery { .. }
            | Expr::Call {
                function: query::Function::WholeRow(..),
                ..
            } => false,
            _ => !e.any_child(|child| !local(child)),
        }
    }
    let safe = |e: &Expr| e.is_immutable() && local(e);
    if !sub.projection.iter().all(|t| {
        local(&t.expression)
            && !t.expression.contains_aggregate()
            && !t.expression.contains_window()
    }) || !sub
        .filter
        .iter()
        .all(|p| p.is_immutable() && !p.any_child(|e| !local(e)))
    {
        return false;
    }
    match sub.relations.as_slice() {
        [RangeTableEntry::Table(t)] => t.sampling.is_none() && t.snapshot.is_none(),
        [RangeTableEntry::Generator { argument, .. }] => safe(argument),
        _ => false,
    }
}

/// A comma input independent of a left-join tree can run after the
/// post-join null test. The filter must stay above the nullable join.
fn defer_product(q: &mut Query<'_>) -> bool {
    let [first, branch] = q.sources.roots.as_slice() else {
        return false;
    };
    let (first, branch) = (*first, *branch);
    let n = q.relations.len();
    if !(3..=64).contains(&n) || q.locks_rows() || !q.subqueries.is_empty() || !q.common_tables.is_empty()
        || q.set.is_some() || q.grouping.is_some() || !q.having.is_empty() || !q.order.is_empty() || q.limit.is_some()
        || q.options.distinct || !q.named_window_columns.is_empty() || !q.hints.items.is_empty()
        || !q.relations.iter().all(|r|matches!(r,RangeTableEntry::Table(t) if t.sampling.is_none()&&t.snapshot.is_none()&&t.index_hints.is_none()))
        || !matches!(q.sources.get(first),Some(Source::Table(RelationIndex(0))))
        || !matches!(q.sources.get(branch),Some(Source::Join{kind:JoinKind::Left,..}))
        || !matches!(q.filter.as_slice(),[Predicate::NullTest{row_width: None,operand:Expr::Column(ColumnRef::Column(v)),negated:false}] if v.relation.0==n-1)
        || !q.projection.iter().all(|t|t.source_relation().is_some()){return false}
    let simple = |e: &Expr| {
        matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0>0)
            || matches!(e, Expr::SignedInteger { .. })
    };
    if !q.sources.nodes.iter().all(|(_,node)|match node{
        Source::Table(_)=>true,
        Source::Join{kind:JoinKind::Left,keys,conditions,using_alias:None,..}=>keys.is_empty()&&conditions.iter().all(|p|
            matches!(p,Predicate::Compare{left,right,..} if p.is_immutable()&&simple(left)&&simple(right))),
        _=>false
    }){return false}
    let Some(next) = q
        .sources
        .nodes
        .iter()
        .map(|(id, _)| id.0)
        .max()
        .and_then(|i| i.checked_add(1))
    else {
        return false;
    };
    let root = SourceId(next);
    q.relations.rotate_left(1);
    let rotate = |i: &mut RelationIndex| {
        i.0 = if i.0 == 0 { n - 1 } else { i.0 - 1 };
    };
    let mut remap = |mut v: query::Var, _: usize| {
        rotate(&mut v.relation);
        Some(Expr::Column(ColumnRef::Column(v)))
    };
    for t in &mut q.projection {
        t.expression.substitute_columns(&mut remap);
    }
    for p in &mut q.filter {
        p.substitute_columns(&mut remap);
    }
    for (_, source) in &mut q.sources.nodes {
        match source {
            Source::Table(i) => rotate(i),
            Source::Join { conditions, .. } => {
                for p in conditions {
                    p.substitute_columns(&mut remap);
                }
            }
        }
    }
    q.sources.nodes.push((
        root,
        Source::Join {
            left: branch,
            right: first,
            kind: JoinKind::Inner,
            conditions: vec![],
            keys: vec![],
            using_alias: None,
        },
    ));
    q.sources.roots = vec![root];
    true
}
