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

//! Convert existence tests over a single correlated key. The parent keeps
//! its range number and the inner table remains the next authorized scan.

use super::{simple, Catalog};
use query::{
    ColumnRef, Comparison, ComparisonType, Expr, JoinKind, Predicate, Query, RangeTableEntry,
    RelationIndex, Source, SourceId, SubqueryKind,
};
use sql_types::{postgres::builtins::procedure::COUNT_STAR, Oid};

fn correlation(p: &Predicate) -> Option<u64> {
    let Predicate::Compare {
        left,
        operator,
        right,
        comparison_type: ComparisonType::Value,
    } = p
    else {
        return None;
    };
    if crate::access::key_comparison(*operator) != Some(Comparison::Eq) || !p.is_immutable() {
        return None;
    }
    let (local, outer) = match (left, right) {
        (
            Expr::Column(ColumnRef::Column(v)),
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(o),
            },
        )
        | (
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(o),
            },
            Expr::Column(ColumnRef::Column(v)),
        ) => (v, o),
        _ => return None,
    };
    let ty = &local.column_type.sql_type;
    if local.relation.0 != 0
        || outer.relation.0 != 0
        || *ty != outer.column_type.sql_type
        || !matches!(ty.builtin(), Some(Oid::INT2 | Oid::INT4 | Oid::INT8))
    {
        return None;
    }
    Some(local.catalog_id()?.0)
}

// Only COUNT(*) measures existence. NULL arguments, filters, grouped
// counts and offsets require the original scalar aggregate.
fn count_test(p: &Predicate) -> Option<bool> {
    let Predicate::Compare {
        left:
            Expr::Subquery {
                index: 0,
                kind: SubqueryKind::Scalar,
                ..
            },
        operator,
        right: Expr::SignedInteger { value, .. },
        comparison_type: ComparisonType::Value,
    } = p
    else {
        return None;
    };
    use Comparison::*;
    match (crate::access::key_comparison(*operator)?, *value) {
        (Gt | Ne, 0) | (Ge, 1) => Some(false),
        (Eq | Le, 0) | (Lt, 1) => Some(true),
        _ => None,
    }
}

pub(super) fn pull_up<C: Catalog>(catalog: C, q: &mut Query<'_>) -> Result<(), C::Error> {
    let [child] = q.subqueries.as_slice() else {
        return Ok(());
    };
    if !simple::plain(q)
        || !simple::scan(q)
        || !q.projection.iter().all(|p| simple::integer(&p.expression))
        || !simple::plain(child)
        || !simple::scan(child)
        || !child.subqueries.is_empty()
    {
        return Ok(());
    }
    let Some(at) = q.filter.iter().position(|p| !simple::restriction(p)) else {
        return Ok(());
    };
    if !q.filter[at + 1..].iter().all(simple::restriction) {
        return Ok(());
    }
    let [target] = child.projection.as_slice() else {
        return Ok(());
    };
    let (negated, count) = match (&q.filter[at], &target.expression) {
        (
            Predicate::Exists {
                query: Expr::Subquery { index: 0, .. },
                negated,
            },
            Expr::SignedInteger { .. } | Expr::Column(_),
        ) => (*negated, false),
        (p, Expr::Aggregate(a))
            if !a.distinct
                && a.filter.is_none()
                && a.order.is_empty()
                && a.ordered_alias.is_none()
                && a.arguments.is_empty()
                && a.function.is_some_and(|f| f.oid == COUNT_STAR) =>
        {
            let Some(negated) = count_test(p) else {
                return Ok(());
            };
            (negated, true)
        }
        _ => return Ok(()),
    };
    let Some(edge) = child.filter.iter().position(|p| !simple::restriction(p)) else {
        return Ok(());
    };
    let Some(key) = correlation(&child.filter[edge]) else {
        return Ok(());
    };
    if !child.filter[edge + 1..].iter().all(simple::restriction) {
        return Ok(());
    }
    let RangeTableEntry::Table(t) = &child.relations[0] else {
        return Ok(());
    };
    if !catalog.repeatable_scan(t.id, t.only)? || (count && !catalog.count_star_equivalent()?) {
        return Ok(());
    }
    // A semi join may become an ordinary join only under a strict unique
    // equality. Otherwise retain semi semantics even for a positive count.
    if !negated && !catalog.strict_join_key(t.id, t.only, &[key])? {
        if count {
            let Predicate::Compare {
                left: Expr::Subquery { display_width, .. },
                ..
            } = &q.filter[at]
            else {
                unreachable!()
            };
            q.filter[at] = Predicate::Exists {
                negated: false,
                query: Expr::Subquery {
                    index: 0,
                    width: 1,
                    kind: SubqueryKind::Set,
                    return_type: Some(Oid::BOOL.sql_type()),
                    nullable: true,
                    display_width: *display_width,
                },
            };
            let target = &mut q.subqueries[0].projection[0];
            target.expression = Expr::SignedInteger {
                value: 1,
                length: 1,
                precision: 1,
            };
            target.sql_type = target.expression.sql_type();
        }
        return Ok(());
    }
    let mut inner = q.subqueries.pop().unwrap();
    inner.filter.swap(0, edge);
    for pred in &mut inner.filter {
        pred.substitute_columns(&mut |mut v, level| {
            v.relation = RelationIndex(usize::from(level == 0));
            Some(Expr::Column(ColumnRef::Column(v)))
        });
    }
    q.filter.remove(at);
    q.relations.append(&mut inner.relations);
    q.sources.nodes = vec![
        (SourceId(0), Source::Table(RelationIndex(0))),
        (SourceId(1), Source::Table(RelationIndex(1))),
        (
            SourceId(2),
            Source::Join {
                kind: if negated {
                    JoinKind::Anti
                } else {
                    JoinKind::Inner
                },
                left: SourceId(0),
                right: SourceId(1),
                conditions: inner.filter,
                keys: Vec::new(),
                using_alias: None,
            },
        ),
    ];
    q.sources.roots = vec![SourceId(2)];
    Ok(())
}

// Two identical conjuncts over the same snapshot can share one probe.
// Restrict this to two dedicated subqueries so no other index needs remapping.
pub(super) fn coalesce<'sql, C: Catalog>(
    catalog: C,
    q: &mut Query<'sql>,
    discarded: &mut Vec<query::RelationRef<'sql>>,
) -> Result<(), C::Error> {
    let [a, b] = q.subqueries.as_slice() else {
        return Ok(());
    };
    let [Predicate::Exists {
        query: Expr::Subquery { index: 0, .. },
        negated: x,
    }, Predicate::Exists {
        query: Expr::Subquery { index: 1, .. },
        negated: y,
    }] = q.filter.as_slice()
    else {
        return Ok(());
    };
    let probe = |child: &Query<'_>| {
        simple::plain(child)
            && simple::scan(child)
            && child.subqueries.is_empty()
            && matches!(child.projection.as_slice(), [p] if matches!(p.expression, Expr::SignedInteger { .. }))
    };
    if x != y
        || !simple::plain(q)
        || !simple::scan(q)
        || !q.projection.iter().all(|p| simple::integer(&p.expression))
        || !probe(a)
        || !probe(b)
        || a.filter != b.filter
        || !a
            .filter
            .iter()
            .all(|p| simple::restriction(p) || correlation(p).is_some())
    {
        return Ok(());
    }
    let (RangeTableEntry::Table(left), RangeTableEntry::Table(right)) =
        (&a.relations[0], &b.relations[0])
    else {
        return Ok(());
    };
    if left.id == right.id
        && left.only == right.only
        && catalog.repeatable_scan(left.id, left.only)?
    {
        q.filter.pop();
        let mut child = q.subqueries.pop().unwrap();
        let Some(RangeTableEntry::Table(table)) = child.relations.pop() else {
            unreachable!()
        };
        discarded.push(table);
    }
    Ok(())
}
