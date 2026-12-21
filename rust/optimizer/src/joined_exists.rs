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

//! Split an EXISTS over a product when one correlation is fixed.
//! Project and deduplicate just the remaining key from the joined input.
//! A strict equality then preserves exactly the multiplicity of the product.
use query::{
    ColumnIdentity, ColumnRef, Comparison, Expr, JoinKind, Predicate, Query, RangeTableEntry,
    RelationIndex, Source, SourceId, Var,
};

pub struct Path {
    pub anchor: Predicate,
    pub restriction: Predicate,
    pub key: Var,
    pub probe: Var,
    test: Predicate,
}

fn equality(p: &Predicate) -> Option<(&Expr, &Expr)> {
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = p
    else {
        return None;
    };
    let ty = left.sql_type()?;
    (operator.operation() == Some(Comparison::Eq)
        && operator.is_immutable()
        && ty.is_signed_integer()
        && right.sql_type()?.oid() == ty.oid())
    .then_some((left, right))
}

pub fn prove(q: &Query<'_>) -> Option<Path> {
    let [child] = q.subqueries.as_slice() else {
        return None;
    };
    let [Predicate::Exists {
        query: Expr::Subquery { index: 0, .. },
        negated: false,
    }] = q.filter.as_slice()
    else {
        return None;
    };
    let Source::Join {
        kind: JoinKind::Inner,
        conditions,
        keys,
        ..
    } = q.sources.single_root()?
    else {
        return None;
    };
    if q.relations.len()!=2 || !keys.is_empty() || !matches!(conditions.as_slice(),[]|[Predicate::Truth(Expr::Boolean(true))])
        || (q.limit.is_some() || q.grouping.is_some() || !q.order.is_empty() || !q.having.is_empty() || q.set.is_some())
        || q.locks_rows() || !q.common_tables.is_empty() || q.options.distinct || !q.named_window_columns.is_empty()
        || !q.projection.iter().all(|t|matches!(&t.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0))
        || !super::simple_subquery(child) || child.relations.len()<2 || !child.common_tables.is_empty()
        || child.options.distinct || child.filter.len()!=3 || !child.named_window_columns.is_empty()
        || !matches!(child.projection.as_slice(),[t] if matches!(t.expression,Expr::SignedInteger{..}))
        || !q.relations.iter().chain(&child.relations).all(|t|matches!(t,RangeTableEntry::Table(t) if t.sampling.is_none()&&t.index_hints.is_none() && t.snapshot.is_none()))
    {return None;}
    for (_, n) in &child.sources.nodes {
        if let Source::Join {
            kind,
            conditions,
            keys,
            ..
        } = n
        {
            if *kind != JoinKind::Inner
                || !keys.is_empty()
                || !conditions.iter().all(|p| {
                    matches!(
                        equality(p),
                        Some((
                            Expr::Column(ColumnRef::Column(_)),
                            Expr::Column(ColumnRef::Column(_))
                        ))
                    )
                })
            {
                return None;
            }
        }
    }
    let mut links = [None, None];
    let mut fixed = None;
    for p in &child.filter {
        let (x, y) = equality(p)?;
        match (x, y) {
            (Expr::Column(ColumnRef::Column(a)), Expr::SignedInteger { .. }) => {
                fixed = Some((a, p))
            }
            (
                Expr::Column(ColumnRef::Column(a)),
                Expr::OuterColumn {
                    levels: 1,
                    value: ColumnRef::Column(b),
                },
            )
            | (
                Expr::OuterColumn {
                    levels: 1,
                    value: ColumnRef::Column(b),
                },
                Expr::Column(ColumnRef::Column(a)),
            ) => {
                *links.get_mut(b.relation.0)? = Some((a, b, p));
            }
            _ => return None,
        }
    }
    let (col, anchor) = fixed?;
    let (local, driver, _) = links[0]?;
    let (variable, probe, predicate) = links[1]?;
    if local != col || variable == col {
        return None;
    }
    let mut restriction = anchor.clone();
    let Predicate::Compare { left, .. } = &mut restriction else {
        return None;
    };
    *left = Expr::Column(ColumnRef::Column(driver.clone()));
    let mut test = predicate.clone();
    let Predicate::Compare { left, right, .. } = &mut test else {
        return None;
    };
    let mut projected = variable.clone();
    projected.identity = ColumnIdentity::Output(query::OutputOrdinal(1));
    projected.relation = RelationIndex(1);
    projected.generated = false;
    let mut tail = probe.clone();
    tail.relation = RelationIndex(2);
    *left = Expr::Column(ColumnRef::Column(projected));
    *right = Expr::Column(ColumnRef::Column(tail));
    Some(Path {
        anchor: anchor.clone(),
        restriction,
        key: variable.clone(),
        probe: probe.clone(),
        test,
    })
}

pub(super) fn pull_up(q: &mut Query<'_>) {
    let Some(path) = prove(q) else {
        return;
    };
    let Some(mut sub) = q.subqueries.pop() else {
        return;
    };
    let Predicate::Compare { ref left, .. } = path.anchor else {
        unreachable!()
    };
    let mut fixed = sub.projection[0].clone();
    fixed.sql_type = left.sql_type();
    fixed.expression = left.clone();
    sub.filter = vec![path.anchor];
    align_keys(&mut sub);
    sub.projection[0].sql_type = Some(path.key.column_type.sql_type.clone());
    sub.projection[0].expression = Expr::Column(ColumnRef::Column(path.key));
    sub.projection.insert(0, fixed);
    sub.options.distinct = true;
    q.relations.insert(
        1,
        RangeTableEntry::Derived {
            joined: false,
            query: Box::new(sub),
            alias: std::borrow::Cow::Borrowed(b""),
            anonymous_id: None,
            column_aliases: vec![],
            snapshot: None,
            hybrid_search: false,
            lateral: false,
        },
    );
    q.filter = vec![path.restriction];
    let join = |left, right, conditions| Source::Join {
        kind: JoinKind::Inner,
        left: SourceId(left),
        right: SourceId(right),
        conditions,
        keys: vec![],
        using_alias: None,
    };
    q.sources.nodes = vec![
        (SourceId(0), Source::Table(RelationIndex(0))),
        (SourceId(1), Source::Table(RelationIndex(1))),
        (SourceId(2), join(0, 1, vec![])),
        (SourceId(3), Source::Table(RelationIndex(2))),
        (SourceId(4), join(2, 3, vec![path.test])),
    ];
    q.sources.roots = vec![SourceId(4)];
}

// On a left-deep tree of strict integer equalities, keep using the
// earliest representative of each key. A previous match proves the
// equality and non-nullness for every row reaching the next join.
fn align_keys(q: &mut Query<'_>) {
    let mut cursor = q.sources.root_id();
    let mut joins = Vec::new();
    while let Some(id) = cursor {
        let Some(Source::Join {
            left,
            right,
            conditions,
            ..
        }) = q.sources.get(id)
        else {
            break;
        };
        let Some(Source::Table(r)) = q.sources.get(*right) else {
            return;
        };
        if conditions.len() != 1 {
            return;
        }
        joins.push((id, *r));
        cursor = Some(*left);
    }
    let mut equivalent = Vec::<(Var, Var)>::new();
    for (id, relation) in joins.into_iter().rev() {
        let Some((_, Source::Join { conditions, .. })) =
            q.sources.nodes.iter_mut().find(|(i, _)| *i == id)
        else {
            return;
        };
        let Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(mut_a)),
            right: Expr::Column(ColumnRef::Column(mut_b)),
            ..
        } = &mut conditions[0]
        else {
            return;
        };
        let (earlier, new) = if mut_b.relation == relation {
            (mut_a, mut_b)
        } else if mut_a.relation == relation {
            (mut_b, mut_a)
        } else {
            continue;
        };
        if earlier.relation == relation {
            continue;
        }
        if let Some((_, old)) = equivalent.iter().find(|(a, _)| a == earlier) {
            *earlier = old.clone();
        }
        equivalent.push((new.clone(), earlier.clone()));
    }
}
