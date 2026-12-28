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

//! Select the build side and the equality keys without referencing an
//! execution layout. Retain every ON term for the join recheck.
use super::{JoinStrategy, Side};
use crate::physical_planner::{cost, scan::choose::Demand};
use crate::{LogicalOperator, Statistics, access};
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate, RelationIndex, Var};
use sql_types::Oid;

fn variables(test: &Predicate, base: usize) -> Option<(Var, Var)> {
    let Predicate::Compare {
        operator,
        left: Expr::Column(ColumnRef::Column(left)),
        right: Expr::Column(ColumnRef::Column(right)),
        ..
    } = test
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(Comparison::Eq) {
        return None;
    }
    if left.relation.0 == base && right.relation.0 > base {
        Some((left.clone(), right.clone()))
    } else if right.relation.0 == base && left.relation.0 > base {
        Some((right.clone(), left.clone()))
    } else {
        None
    }
}

pub(in crate::physical_planner) fn select<C: Statistics>(
    catalog: &C,
    node: &LogicalOperator<'_>,
    demand: Demand<'_>,
) -> Result<Option<JoinStrategy>, C::Error> {
    use LogicalOperator::*;
    let Join {
        left,
        right,
        kind,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return Ok(None);
    };
    if !catalog.join_methods().hash || conditions.is_empty() {
        return Ok(None);
    }
    let mut combined;
    let (left, filters) = match left.as_ref() {
        Filter { input, predicates } => {
            combined = Vec::with_capacity(demand.filters.len() + predicates.len());
            combined.extend_from_slice(demand.filters);
            combined.extend_from_slice(predicates);
            (input.as_ref(), combined.as_slice())
        }
        other => (other, demand.filters),
    };
    let base = match left {
        Scan { relation, .. } => relation.0,
        Inline { lateral: false, .. } => 0,
        _ => return Ok(None),
    };
    let first_row = demand.startup;
    let grouped = demand.grouped;
    let binary = !demand.prefix;
    let direct = binary && base == 0;
    let right = right.as_ref();
    let build = match (left, right, kind) {
        (Scan { table: left, .. }, Scan { table: right, .. }, JoinKind::Inner)
            if direct && grouped && conditions.len() > 1 && filters.is_empty() =>
        {
            match (
                catalog.estimated_rows(left)?,
                catalog.estimated_rows(right)?,
            ) {
                (Some(l), Some(r)) if !cost::cheap_rescan(l.min(r)) => Some(l < r),
                _ => None,
            }
        }
        (Scan { table: left, .. }, Scan { table: right, .. }, JoinKind::Left)
            if binary && (base == 0 && grouped || base > 0 && !first_row) =>
        {
            match (
                catalog.estimated_rows(left)?,
                catalog.estimated_rows(right)?,
            ) {
                (Some(l), Some(r))
                    if base > 0 && l < r || base == 0 && l <= r && !cost::cheap_rescan(r) =>
                {
                    Some(true)
                }
                _ => None,
            }
        }
        (
            Inline {
                input,
                lateral: false,
                ..
            },
            Scan { table: right, .. },
            JoinKind::Full,
        ) if direct && on_probes.is_empty() && !first_row => {
            if let Project { input, columns, .. } = input.as_ref() {
                match input.as_ref() {
                    ScalarApply { outer, .. }
                        if columns
                            .iter()
                            .all(|t| !t.expression.contains_set_returning_call()) =>
                    {
                        match outer.as_ref() {
                            Scan { table: left, .. } => catalog
                                .estimated_rows(left)?
                                .zip(catalog.estimated_rows(right)?)
                                .map(|(a, b)| a < b),
                            _ => None,
                        }
                    }
                    _ => None,
                }
            } else {
                None
            }
        }
        (Scan { table: left, .. }, Scan { table: right, .. }, JoinKind::Full) if direct => {
            match (
                catalog.estimated_rows(left)?,
                catalog.estimated_rows(right)?,
            ) {
                (None, None) => None,
                (a, b) => Some(a.unwrap_or(f32::MAX) < b.unwrap_or(f32::MAX)),
            }
        }
        _ => None,
    };
    if let Some(build_left) = build {
        let keys: Vec<_> = conditions
            .iter()
            .filter_map(|test| {
                let (a, b) = variables(test, base)?;
                if a.column_type.sql_type.builtin() != Some(Oid::INT4) || b.relation.0 != base + 1 {
                    return None;
                }
                access::join_equality(test, b.relation)?;
                Some((a, b))
            })
            .collect();
        if !keys.is_empty() && (*kind != JoinKind::Inner || keys.len() > 1) {
            return Ok(Some(JoinStrategy::HashOn {
                keys,
                build: if build_left { Side::Left } else { Side::Right },
            }));
        }
    }
    if base != 0 || first_row || !on_probes.is_empty() {
        return Ok(None);
    }
    if direct && *kind == JoinKind::Inner && matches!(right, Scan { .. }) {
        let keys:Vec<_>=conditions.iter().filter_map(|test|{
            if !matches!(test,Predicate::Compare{operator:query::ComparisonOperator::Catalog(f),..}
                if f.oid==sql_types::postgres::builtins::procedure::NAMEEQ){return None}
            access::join_equality(test,RelationIndex(1))?;
            variables(test,base)
        }).collect();
        if !keys.is_empty() {
            return Ok(Some(JoinStrategy::HashOn {
                build: Side::Right,
                keys,
            }));
        }
    }
    let preserved = direct
        && *kind == JoinKind::Left
        && matches!(filters, [Predicate::NullTest { negated: false, .. }])
        && build_preserved(catalog, left, right, conditions)?;
    let fanout = if let Scan {
        table, lock: None, ..
    } = left
    {
        !grouped
            && *kind == JoinKind::Left
            && filters.is_empty()
            && conditions.len() == 1
            && filtered_fanout(catalog, right)?
                .zip(catalog.estimated_rows(table)?)
                .is_some_and(|(inner, outer)| outer < inner)
    } else {
        false
    };
    if preserved
        || fanout
        || direct
            && !grouped
            && prefer_left_build(catalog, left, right, *kind, filters, conditions)?
    {
        if let Some(key) = conditions
            .iter()
            .filter_map(|test| variables(test, base))
            .find(|(a, b)| {
                a.column_type.sql_type.is_signed_integer()
                    && b.column_type.sql_type.is_signed_integer()
            })
        {
            return Ok(Some(JoinStrategy::HashOn {
                build: Side::Left,
                keys: vec![key],
            }));
        }
    }
    Ok(None)
}

/// When an exclusion input contains long runs of the same key, probing
/// a unique build needs only one match bit per preserved row. Estimate a
/// nested left join's fanout before comparing the two hash inputs.
fn build_preserved<C: Statistics>(
    catalog: &C,
    left: &LogicalOperator<'_>,
    right: &LogicalOperator<'_>,
    on: &[Predicate],
) -> Result<bool, C::Error> {
    let LogicalOperator::Scan { table: l, .. } = left else {
        return Ok(false);
    };
    let [equality] = on else { return Ok(false) };
    let Some((outer, key)) = access::hash_equality(equality, RelationIndex(1)) else {
        return Ok(false);
    };
    let Some(id) = outer.catalog_id() else {
        return Ok(false);
    };
    let Some(n) = catalog.estimated_rows(l)? else {
        return Ok(false);
    };
    let (r, fanout) = match right {
        LogicalOperator::Scan { table, .. } => (table, 1.),
        LogicalOperator::Join {
            left,
            right,
            kind: JoinKind::Left,
            conditions,
            ..
        } => {
            let (
                LogicalOperator::Scan { table: l, .. },
                LogicalOperator::Scan {
                    table: r, relation, ..
                },
                [p],
            ) = (&**left, &**right, conditions.as_slice())
            else {
                return Ok(false);
            };
            let Some((_, k)) = access::hash_equality(p, *relation) else {
                return Ok(false);
            };
            let groups = catalog.estimated_groups(r, k)?.unwrap_or(200.).max(1.);
            (
                l,
                (catalog.estimated_rows(r)?.unwrap_or(1000.) / groups).max(1.),
            )
        }
        _ => return Ok(false),
    };
    let Some(rows) = catalog.estimated_rows(r)? else {
        return Ok(false);
    };
    let duplicates = rows / catalog.estimated_groups(r, key)?.unwrap_or(200.).max(1.);
    Ok(rows * fanout > n
        || (duplicates > 4. && catalog.estimated_groups(l, id.0)?.is_some_and(|d| d >= n)))
}

/// Estimate a projected left join with an outer-only range gate. Each
/// successful gate contributes the full inner scan. Apply the post-join
/// restriction before costing any additional gated scan.
pub fn filtered_fanout<C: Statistics>(
    catalog: &C,
    right: &LogicalOperator<'_>,
) -> Result<Option<f32>, C::Error> {
    let (branch, fanout) = match right {
        LogicalOperator::Join {
            left,
            right,
            kind: JoinKind::Left,
            conditions,
            on_probes,
            lock: None,
            ..
        } if on_probes.is_empty()
            && matches!(conditions.as_slice(),[p] if local_filter(p).is_some()) =>
        {
            let LogicalOperator::Scan { table, .. } = &**right else {
                return Ok(None);
            };
            let Some(rows) = catalog.estimated_rows(table)? else {
                return Ok(None);
            };
            (&**left, (rows / 3.).max(1.))
        }
        _ => (right, 1.),
    };
    let LogicalOperator::Inline {
        input,
        lateral: false,
        ..
    } = branch
    else {
        return Ok(None);
    };
    let LogicalOperator::Project { input, .. } = &**input else {
        return Ok(None);
    };
    let LogicalOperator::Filter { input, predicates } = &**input else {
        return Ok(None);
    };
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
        ..
    } = &**input
    else {
        return Ok(None);
    };
    let (LogicalOperator::Scan { table: a, .. }, LogicalOperator::Scan { table: b, .. }, [on]) =
        (&**left, &**right, conditions.as_slice())
    else {
        return Ok(None);
    };
    if !on_probes.is_empty() || local_filter(on) != Some(0) {
        return Ok(None);
    }
    let fraction = match predicates.as_slice() {
        [Predicate::NullTest { negated: false, .. }] => 1. / 200.,
        [Predicate::Compare { operator, .. }]
            if access::key_comparison(*operator) == Some(query::Comparison::Ne) =>
        {
            199. / 200.
        }
        _ => return Ok(None),
    };
    let (Some(a), Some(b)) = (catalog.estimated_rows(a)?, catalog.estimated_rows(b)?) else {
        return Ok(None);
    };
    let rows = (a * (b / 3.).max(1.) * fraction).max(1.);
    Ok(Some(rows * fanout))
}

/// Cost a binary build after applying restrictions that run below the
/// join. Do not let post-join tests on a nullable input shrink its build.
fn prefer_left_build<C: Statistics>(
    catalog: &C,
    left: &LogicalOperator<'_>,
    right: &LogicalOperator<'_>,
    kind: JoinKind,
    filters: &[Predicate],
    conditions: &[Predicate],
) -> Result<bool, C::Error> {
    let LogicalOperator::Scan {
        table, lock: None, ..
    } = left
    else {
        return Ok(false);
    };
    let Some(mut outer) = catalog.estimated_rows(table)? else {
        return Ok(false);
    };
    match right {
        LogicalOperator::Scan {
            table: rhs,
            lock: None,
            ..
        } if kind == JoinKind::Inner => {
            let mut restricted = false;
            for p in filters {
                if !super::placement::prefix_filter(p, 1) {
                    continue;
                }
                let Predicate::Compare {
                    left: Expr::Column(query::ColumnRef::Column(v)),
                    operator,
                    right,
                    ..
                } = p
                else {
                    continue;
                };
                if right.depends_on_row() || !p.is_immutable() {
                    continue;
                }
                if access::key_comparison(*operator) == Some(query::Comparison::Eq) {
                    let Some(column) = v.catalog_id() else {
                        continue;
                    };
                    let Some(groups) = catalog.estimated_groups(table, column.0)? else {
                        continue;
                    };
                    outer = (outer / groups.max(1.)).max(1.);
                    restricted = true;
                }
            }
            Ok(restricted && catalog.estimated_rows(rhs)?.is_some_and(|r| outer < r))
        }
        LogicalOperator::Inline {
            lateral: false,
            input,
            ..
        } if kind == JoinKind::Left => {
            // A projected left join has at least its preserved input's
            // cardinality before local restrictions. Use a conservative
            // estimate for expressions with no column statistics.
            let LogicalOperator::Project { input, .. } = input.as_ref() else {
                return Ok(false);
            };
            let mut source = input.as_ref();
            let mut scale = 1.;
            if let LogicalOperator::Filter { input, predicates } = source {
                for p in predicates {
                    let Predicate::Compare { operator, .. } = p else {
                        return Ok(false);
                    };
                    scale *= match access::key_comparison(*operator) {
                        Some(query::Comparison::Eq) => 1. / 200.,
                        Some(query::Comparison::Ne) => 199. / 200.,
                        _ => 1. / 3.,
                    };
                }
                source = input;
            }
            if let LogicalOperator::Join {
                left,
                right,
                kind: JoinKind::Inner,
                conditions: on,
                on_probes,
                lock: None,
                ..
            } = source
            {
                let (
                    LogicalOperator::Scan { table: a, .. },
                    LogicalOperator::Scan { table: b, .. },
                    [test],
                ) = (&**left, &**right, conditions)
                else {
                    return Ok(false);
                };
                if !on.is_empty() || !on_probes.is_empty() {
                    return Ok(false);
                }
                let (Some(a), Some(b)) = (catalog.product_rows(a)?, catalog.product_rows(b)?)
                else {
                    return Ok(false);
                };
                let product = (a * b * scale).max(1.);
                // When sizes are close, a unique build key avoids chains
                // of duplicate matches from a projected cross product.
                if outer < product {
                    return Ok(true);
                }
                let Predicate::Compare {
                    left: Expr::Column(query::ColumnRef::Column(x)),
                    right: Expr::Column(query::ColumnRef::Column(y)),
                    ..
                } = test
                else {
                    return Ok(false);
                };
                let v = if x.relation.0 == 0 { x } else { y };
                let Some(id) = v.catalog_id() else {
                    return Ok(false);
                };
                return Ok(outer <= product * 2.
                    && v.relation.0 == 0
                    && catalog.grouping_key(table, &[id.0])?.is_some());
            }
            let LogicalOperator::Join {
                left,
                kind: JoinKind::Left,
                ..
            } = source
            else {
                return Ok(false);
            };
            let LogicalOperator::Scan { table: rhs, .. } = left.as_ref() else {
                return Ok(false);
            };
            Ok(catalog
                .estimated_rows(rhs)?
                .is_some_and(|r| outer < (r * scale).max(1.)))
        }
        _ => Ok(false),
    }
}

pub fn local_filter(p: &Predicate) -> Option<usize> {
    let Predicate::Compare { left, right, .. } = p else {
        return None;
    };
    match (left, right) {
        (Expr::Column(ColumnRef::Column(v)), Expr::SignedInteger { .. })
        | (Expr::SignedInteger { .. }, Expr::Column(ColumnRef::Column(v)))
            if p.is_immutable() =>
        {
            Some(v.relation.0)
        }
        _ => None,
    }
}
