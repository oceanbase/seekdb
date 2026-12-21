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

//! Collapse inner self joins only after proving that every pair of
//! matching aliases denotes the same base row. Keep the last scan.
use query::{
    ColumnRef, Comparison, Expr, JoinKind, Predicate, Query, RangeTableEntry, RelationIndex,
    RelationRef, Source, SourceId, Var,
};
use sql_types::postgres::routines::Volatility;

fn base<'a, 's>(e: &'a RangeTableEntry<'s>) -> Option<&'a RelationRef<'s>> {
    let RangeTableEntry::Table(t) = e else {
        return None;
    };
    (t.sampling.is_none()
        && t.snapshot.is_none()
        && t.partitions.is_none()
        && t.index_hints.is_none()
        && !t.returning_image)
        .then_some(t)
}

fn simple(q: &Query<'_>) -> bool {
    !q.locks_rows()
        && q.grouping.is_none()
        && q.having.is_empty()
        && q.set.is_none()
        && q.common_tables.is_empty()
        && q.named_window_columns.is_empty()
        && q.limit.is_none()
        && q.order.is_empty()
        && !q.options.distinct
        && q.projection.iter().all(|p| {
            matches!(
                p.expression,
                Expr::Column(ColumnRef::Column(_)) | Expr::SignedInteger { .. }
            )
        })
}

fn safe(e: &Expr) -> bool {
    match e {
        Expr::Column(ColumnRef::Column(_)) => true,
        Expr::Column(_)
        | Expr::OuterColumn { .. }
        | Expr::Subquery { .. }
        | Expr::Aggregate(_)
        | Expr::Window(_)
        | Expr::MatchAgainst { .. }
        | Expr::ElasticMatch { .. }
        | Expr::Call {
            function: query::Function::WholeRow(..),
            ..
        } => false,
        _ => !e.any_child(|c| !safe(c)),
    }
}

// Lift a simple semi join into a product for the identity proof only.
// If the proof fails, leave the original EXISTS untouched.
fn clauses(q: &Query<'_>) -> Option<Vec<Predicate>> {
    if let [child] = q.subqueries.as_slice() {
        let [Predicate::Exists {
            query: Expr::Subquery { index: 0, .. },
            negated: false,
        }] = q.filter.as_slice()
        else {
            return None;
        };
        if q.relations.len() != 1
            || child.relations.len() != 1
            || !child.subqueries.is_empty()
            || !simple(child)
        {
            return None;
        }
        let mut tests = child.filter.clone();
        let mut valid = true;
        for test in &mut tests {
            test.substitute_columns(&mut |mut v, level| {
                if level > 1 || v.relation.0 != 0 {
                    valid = false;
                    return None;
                }
                v.relation.0 = 1 - level;
                Some(Expr::Column(ColumnRef::Column(v)))
            });
        }
        return valid.then_some(tests);
    }
    if !q.subqueries.is_empty() {
        return None;
    }
    let mut tests = vec![];
    for (_, source) in &q.sources.nodes {
        if let Source::Join {
            kind,
            conditions,
            keys,
            using_alias,
            ..
        } = source
        {
            if *kind != JoinKind::Inner || !keys.is_empty() || using_alias.is_some() {
                return None;
            }
            tests.extend_from_slice(conditions);
        }
    }
    tests.extend_from_slice(&q.filter);
    Some(tests)
}

fn field(e: &Expr) -> Option<&Var> {
    match e {
        Expr::Column(ColumnRef::Column(v)) => Some(v),
        _ => None,
    }
}

fn equality(p: &Predicate) -> Option<(&Expr, &Expr)> {
    let Predicate::Compare {
        left,
        operator,
        right,
        ..
    } = p
    else {
        return None;
    };
    (codegen::key_comparison(*operator) == Some(Comparison::Eq)
        && left.sql_type()?.is_signed_integer()
        && right.sql_type()?.is_signed_integer())
    .then_some((left, right))
}

fn keys(tests: &[Predicate], a: usize, b: usize) -> Vec<u64> {
    let mut shared = vec![];
    let mut fixed = Vec::<(&Var, &Expr)>::new();
    for (x, y) in tests.iter().filter_map(equality) {
        match (field(x), field(y)) {
            (Some(l), Some(r))
                if l.identity == r.identity
                    && ((l.relation.0 == a && r.relation.0 == b)
                        || (l.relation.0 == b && r.relation.0 == a)) =>
            {
                if let Some(id) = l.catalog_id() {
                    shared.push(id.0);
                }
            }
            (Some(v), None) if !y.depends_on_row() && !y.references_outer() => fixed.push((v, y)),
            (None, Some(v)) if !x.depends_on_row() && !x.references_outer() => fixed.push((v, x)),
            _ => (),
        }
    }
    for &(v, value) in &fixed {
        if v.relation.0 == a
            && fixed.iter().any(|(other, e)| {
                other.relation.0 == b && v.identity == other.identity && *e == value
            })
        {
            if let Some(id) = v.catalog_id() {
                shared.push(id.0);
            }
        }
    }
    shared
}

fn collapse(e: &mut Expr) {
    e.substitute_columns(&mut |mut v, _| {
        v.relation = RelationIndex(0);
        Some(Expr::Column(ColumnRef::Column(v)))
    });
}

fn residuals(tests: Vec<Predicate>) -> Vec<Predicate> {
    let mut keep = vec![];
    for mut p in tests {
        p.for_each_child_mut(collapse);
        if let Some((left, right)) = equality(&p) {
            if left == right {
                p = Predicate::NullTest {
                    operand: left.clone(),
                    negated: true,
                };
            } else if field(right).is_some() && !left.depends_on_row() {
                if let Predicate::Compare { left, right, .. } = &mut p {
                    if left.sql_type() == right.sql_type() {
                        std::mem::swap(left, right);
                    }
                }
            }
        }
        if !keep.contains(&p) {
            keep.push(p);
        }
    }
    keep
}

pub(super) fn merge<'s>(
    r: catalog::Resolver<'_, '_>,
    q: &mut Query<'s>,
    discarded: &mut Vec<RelationRef<'s>>,
) -> error::Result<()> {
    let count = q.relations.len() + q.subqueries.len();
    if !(2..=16).contains(&count) || !simple(q) {
        return Ok(());
    }
    let Some(first) = q.relations.first().and_then(base) else {
        return Ok(());
    };
    if !q
        .relations
        .iter()
        .chain(q.subqueries.iter().flat_map(|s| &s.relations))
        .all(|e| {
            base(e).is_some_and(|t| {
                t.id == first.id && t.only == first.only && t.version == first.version
            })
        })
    {
        return Ok(());
    }
    let Some(tests) = clauses(q) else {
        return Ok(());
    };
    if tests.iter().any(|p| {
        p.any_child(|e| !safe(e))
            || Expr::Predicate(Box::new(p.clone())).exceeds_volatility(Volatility::Stable)
    }) {
        return Ok(());
    }
    // Prove every new range identical to a range in the already proven
    // prefix. A partial unique key or a different column is insufficient.
    for b in 1..count {
        let mut found = false;
        for a in 0..b {
            let ids = keys(&tests, a, b);
            if !ids.is_empty() && r.self_join_key(first.id, first.only, &ids)? {
                found = true;
                break;
            }
        }
        if !found {
            return Ok(());
        }
    }
    if let Some(child) = q.subqueries.pop() {
        q.relations.extend(child.relations);
    }
    for entry in q.relations.drain(..count - 1) {
        let RangeTableEntry::Table(t) = entry else {
            unreachable!()
        };
        discarded.push(t);
    }
    for t in &mut q.projection {
        collapse(&mut t.expression);
    }
    q.filter = residuals(tests);
    q.sources.nodes = vec![(SourceId(0), Source::Table(RelationIndex(0)))];
    q.sources.roots = vec![SourceId(0)];
    Ok(())
}
