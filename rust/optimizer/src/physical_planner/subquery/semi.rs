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

//! Positive IN used as a filter only needs TRUE matches. Grouping the
//! correlation columns with the selected key removes multiplicity before
//! joining, without changing NULL semantics of projected or negated IN.
use crate::{LogicalOperator, ScalarProbe, Statistics, SubqueryTest, access};
use query::{ColumnRef, Comparison, Expr, Predicate, RelationIndex, Var};
use sql_types::Oid;
pub struct Keys(pub Vec<(u64, u64)>);

fn key(var: &Var, relation: RelationIndex) -> Option<u64> {
    if var.relation != relation || var.column_type.sql_type.builtin() != Some(Oid::INT4) {
        return None;
    }
    Some(var.catalog_id()?.0)
}

impl Keys {
    fn new(
        subject: &Expr,
        target: &Expr,
        filters: &[Predicate],
        relation: RelationIndex,
        tested: RelationIndex,
    ) -> Option<Self> {
        if filters.is_empty() {
            return None;
        }
        let mut pairs = Vec::new();
        for filter in filters {
            let Predicate::Compare {
                left,
                right,
                operator,
                ..
            } = filter
            else {
                return None;
            };
            if access::key_comparison(*operator) != Some(Comparison::Eq) {
                return None;
            }
            let (outer, inner) = match (left, right) {
                (
                    Expr::OuterColumn {
                        levels: 1,
                        value: ColumnRef::Column(a),
                    },
                    Expr::Column(ColumnRef::Column(b)),
                )
                | (
                    Expr::Column(ColumnRef::Column(b)),
                    Expr::OuterColumn {
                        levels: 1,
                        value: ColumnRef::Column(a),
                    },
                ) => (a, b),
                _ => return None,
            };
            pairs.push((key(outer, relation)?, key(inner, RelationIndex(0))?));
        }
        let (Expr::Column(ColumnRef::Column(a)), Expr::Column(ColumnRef::Column(b))) =
            (subject, target)
        else {
            return None;
        };
        pairs.push((key(a, tested)?, key(b, RelationIndex(0))?));
        Some(Self(pairs))
    }

    /// In a positive WHERE test, (x,y) IN (SELECT k,k ...) implies
    /// x = y. Filter those rows first and group the build key only once.
    pub(super) fn repeated(test: &SubqueryTest) -> Option<(Self, [u64; 2])> {
        let SubqueryTest::Quantified {
            left: Expr::Row(lhs),
            right: Expr::Row(rhs),
            operator,
            any: true,
        } = test
        else {
            return None;
        };
        if access::key_comparison(*operator) != Some(Comparison::Eq) {
            return None;
        }
        let columns = |fields: &[Expr]| {
            let [
                Expr::Column(ColumnRef::Column(x)),
                Expr::Column(ColumnRef::Column(y)),
            ] = fields
            else {
                return None;
            };
            Some((key(x, RelationIndex(0))?, key(y, RelationIndex(0))?))
        };
        let (a, b) = columns(rhs)?;
        let (x, y) = columns(lhs)?;
        if a != b || x == y {
            return None;
        }
        Some((Self(vec![(x, a)]), [x, y]))
    }

    pub(super) fn filter(test: &SubqueryTest, filters: &[Predicate]) -> Option<Self> {
        let SubqueryTest::Quantified {
            left,
            right,
            operator,
            any: true,
        } = test
        else {
            return None;
        };
        if access::key_comparison(*operator) != Some(Comparison::Eq) {
            return None;
        }
        Self::new(left, right, filters, RelationIndex(0), RelationIndex(0))
    }
}
fn on_keys(
    conditions: &[Predicate],
    probes: &[(usize, ScalarProbe<'_>)],
    relation: RelationIndex,
    tested: RelationIndex,
) -> Option<(Keys, bool)> {
    let [
        Predicate::Truth(Expr::Call {
            function: query::Function::ArrayMember,
            operands,
            ..
        }),
    ] = conditions
    else {
        return None;
    };
    let [Expr::Subquery { index, .. }, subject] = operands.as_ref() else {
        return None;
    };
    let [(id, ScalarProbe::Rows(probe))] = probes else {
        return None;
    };
    if id != index
        || !probe.children.is_empty()
        || probe.limit.count.is_some()
        || probe.limit.offset != 0
        || !probe.order.is_empty()
        || probe.distinct
        || !matches!(probe.input, LogicalOperator::Scan { lock: None, .. })
    {
        return None;
    }
    let (target, minimum) = match &probe.target.expression {
        Expr::Aggregate(agg)
            if relation == tested
                && agg.function?.oid == sql_types::postgres::builtins::procedure::MIN_INT4
                && agg.filter.is_none()
                && agg.order.is_empty()
                && probe.predicates.len() == 1 =>
        {
            let [e] = agg.arguments.as_slice() else {
                return None;
            };
            (e, true)
        }
        e => (e, false),
    };
    Some((
        Keys::new(subject, target, &probe.predicates, relation, tested)?,
        minimum,
    ))
}

/// Restrict the nullable input of a left join by a right-only EXISTS.
/// Preserve the join equality as ON, including its residual recheck.
/// A parameter gate applies before opening the membership scan and is
/// rebound for each execution of a prepared statement.
fn existence(
    conditions: &[Predicate],
    probes: &[(usize, ScalarProbe<'_>)],
    relation: RelationIndex,
) -> Option<(usize, usize)> {
    let [(id, ScalarProbe::Rows(probe))] = probes else {
        return None;
    };
    if probe.kind != query::SubqueryKind::Set
        || !probe.children.is_empty()
        || probe.limit.count.is_some()
        || probe.limit.offset != 0
        || !probe.order.is_empty()
        || probe.distinct
        || !matches!(&probe.input,LogicalOperator::Scan {table, lock:None,..} if table.sampling.is_none())
        || !matches!(
            probe.target.expression,
            Expr::SignedInteger { .. }
                | Expr::UnsignedInteger { .. }
                | Expr::Boolean(_)
                | Expr::Column(_)
                | Expr::Null
        )
        || conditions.len() != 2
    {
        return None;
    }
    let index = conditions.iter().position(|p| {
        matches!(p, Predicate::Exists {query:Expr::Subquery{index,..},negated:false}
        | Predicate::Truth(Expr::Subquery{index,..}) if index==id)
    })?;
    access::hash_equality(&conditions[1 - index], relation)?;
    let mut key = None;
    for (i, p) in probe.predicates.iter().enumerate() {
        match p {
            Predicate::Compare {
                left,
                right,
                operator,
                ..
            } if access::key_comparison(*operator) == Some(Comparison::Eq) => {
                let (outer, inner) = match (left, right) {
                    (
                        Expr::OuterColumn {
                            levels: 1,
                            value: ColumnRef::Column(v),
                        },
                        Expr::Column(ColumnRef::Column(w)),
                    )
                    | (
                        Expr::Column(ColumnRef::Column(w)),
                        Expr::OuterColumn {
                            levels: 1,
                            value: ColumnRef::Column(v),
                        },
                    ) => (v, w),
                    _ => return None,
                };
                if key.is_some()
                    || outer.relation != relation
                    || inner.relation.0 != 0
                    || !outer.column_type.sql_type.is_signed_integer()
                    || !inner.column_type.sql_type.is_signed_integer()
                {
                    return None;
                }
                key = Some(i);
            }
            Predicate::Truth(Expr::Parameter(_) | Expr::Boolean(_) | Expr::Null) => (),
            _ => return None,
        }
    }
    Some((index, key?))
}

#[derive(Clone, Copy)]
pub struct Split {
    pub subject: u64,
    pub correlated: u64,
    pub group: [u64; 2],
    pub build_left: bool,
}

/// An inner join may test a column of A against C correlated only to B.
/// Join A to distinct (correlation, selected) tuples first. The second
/// equality restores B; each (A,B) pair then has at most one match.
pub(crate) fn split<C: Statistics>(
    left: &query::RelationRef<'_>,
    right: &query::RelationRef<'_>,
    conditions: &[Predicate],
    probes: &[(usize, ScalarProbe<'_>)],
    filters: &[Predicate],
    catalog: &C,
) -> Result<Option<Split>, C::Error> {
    let Some((keys, false)) = on_keys(conditions, probes, RelationIndex(1), RelationIndex(0))
    else {
        return Ok(None);
    };
    let [(correlated, x), (subject, y)] = keys.0.as_slice() else {
        return Ok(None);
    };
    let ScalarProbe::Rows(probe) = &probes[0].1 else {
        return Ok(None);
    };
    let LogicalOperator::Scan { table, .. } = &probe.input else {
        return Ok(None);
    };
    let rows = catalog.estimated_rows(table)?.unwrap_or(1000.).max(1.);
    let estimate = |n: Option<f32>| n.unwrap_or(200.).clamp(1., rows);
    let distinct = estimate(catalog.estimated_groups(table, *y)?);
    let pairs = match catalog.estimated_groups(table, *x)? {
        Some(n) => (n * distinct).min(rows),
        None => 200f32.min(rows),
    };
    let selectivity = if filters
        .iter()
        .any(|p| crate::physical_planner::join::placement::prefix_filter(p, 1))
    {
        1. / 3.
    } else {
        1.
    };
    let matched = catalog.estimated_rows(left)?.unwrap_or(1000.) * selectivity * pairs / distinct;
    let build_left = matched < catalog.estimated_rows(right)?.unwrap_or(1000.);
    Ok(Some(Split {
        subject: *subject,
        correlated: *correlated,
        group: [*x, *y],
        build_left,
    }))
}

pub struct SemiJoin {
    pub keys: Keys,
    pub equal: Option<[u64; 2]>,
}

pub(super) fn select(
    test: &SubqueryTest,
    predicates: &[Predicate],
    group: bool,
) -> Option<SemiJoin> {
    if predicates.is_empty() && group {
        let (keys, equal) = Keys::repeated(test)?;
        return Some(SemiJoin {
            keys,
            equal: Some(equal),
        });
    }
    Some(SemiJoin {
        keys: Keys::filter(test, predicates)?,
        equal: None,
    })
}

pub enum Restriction {
    Exists {
        condition: usize,
        key: usize,
    },
    Member(Keys),
    Minimum {
        keys: Keys,
        index: Option<Oid>,
        memoize: bool,
    },
}

pub(in crate::physical_planner) fn restrict<C: Statistics>(
    catalog: &mut C,
    conditions: &[Predicate],
    probes: &[(usize, ScalarProbe<'_>)],
    right: &LogicalOperator<'_>,
) -> Result<Option<Box<Restriction>>, C::Error> {
    let LogicalOperator::Scan { relation, .. } = right else {
        return Ok(None);
    };
    if !catalog.join_methods().hash {
        return Ok(None);
    }
    if let Some((condition, key)) = existence(conditions, probes, *relation) {
        return Ok(Some(Box::new(Restriction::Exists { condition, key })));
    }
    let Some((keys, minimum)) = on_keys(conditions, probes, *relation, *relation) else {
        return Ok(None);
    };
    let choice = if minimum {
        let [(_, ScalarProbe::Rows(probe))] = probes else {
            return Ok(None);
        };
        let LogicalOperator::Scan { table, .. } = &probe.input else {
            return Ok(None);
        };
        let [_, (_, column)] = keys.0.as_slice() else {
            return Ok(None);
        };
        let index = if catalog.index_scans_enabled() {
            catalog.prepare_access(table, &[])?;
            catalog.positive_access(table, *column)?
        } else {
            None
        };
        Restriction::Minimum {
            keys,
            index,
            memoize: catalog.memoize_enabled(),
        }
    } else {
        Restriction::Member(keys)
    };
    Ok(Some(Box::new(choice)))
}
