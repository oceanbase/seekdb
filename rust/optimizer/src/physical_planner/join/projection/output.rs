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

//! Final join requirements derived from the logical consumer, including
//! an ordering reused after expanding a set-returning projection.
use super::{super::Side, Requirements};
use crate::{LogicalOperator, Statistics, physical_planner::scan::choose::Demand};
use query::{ColumnRef, Expr, JoinKind};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Output {
    pub placement: Option<Placement>,
    pub ordered_set: Option<u64>,
    pub local_group: Option<LocalGroup>,
    pub group: Option<Group>,
    pub reduce_lateral: bool,
    pub flatten: bool,
    pub forward_cache: bool,
    pub cache_marker: bool,
    pub buffer_key: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LocalGroup {
    Hash,
    Sort,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Forward,
    Hash,
}

/// The filtered side of a hash join supplies the probe stream. Its
/// original range index is retained until the scan layout is bound.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    HashProbe(Side),
    Function,
    LateralKey,
}

fn placement(join: &LogicalOperator<'_>, filters: &[query::Predicate]) -> Option<Placement> {
    use LogicalOperator::*;
    use query::Predicate;
    let Join {
        left, right, kind, ..
    } = join
    else {
        return None;
    };
    match (*kind, left.as_ref(), right.as_ref()) {
        (JoinKind::Inner, Scan { .. }, Scan { .. }) => {
            let [
                test @ Predicate::Truth(Expr::Call {
                    function: query::Function::ArrayComparison { .. },
                    operands,
                    ..
                }),
            ] = filters
            else {
                return None;
            };
            let [Expr::Column(ColumnRef::Column(key)), Expr::Literal(_)] = operands.as_ref() else {
                return None;
            };
            let probe = match key.relation.0 {
                0 => Side::Left,
                1 => Side::Right,
                _ => return None,
            };
            test.is_immutable().then_some(Placement::HashProbe(probe))
        }
        (JoinKind::Inner, _, FunctionScan { .. }) => {
            let [
                test @ Predicate::Compare {
                    left: Expr::Column(ColumnRef::Column(a)),
                    right: Expr::Column(ColumnRef::Column(b)),
                    ..
                },
            ] = filters
            else {
                return None;
            };
            (a.relation != b.relation && test.is_immutable()).then_some(Placement::Function)
        }
        (JoinKind::Left, Scan { .. }, Inline { lateral: true, .. }) => Some(Placement::LateralKey),
        _ => None,
    }
}

fn ordered_set(spec: &Requirements<'_>) -> Option<u64> {
    let [order] = spec.order else {
        return None;
    };
    if order.descending
        || order.nulls_first
        || order.comparison != sql_types::query::SortComparison::Default
        || spec.distinct
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || spec
            .projection
            .iter()
            .any(|p| p.expression.contains_window() || p.expression.contains_aggregate())
    {
        return None;
    }
    let expr = match &order.expression {
        Expr::OutputRef { index, .. } => &spec.projection.get(index.0)?.expression,
        e => e,
    };
    let Expr::Column(ColumnRef::Column(key)) = expr else {
        return None;
    };

    (key.relation.0 == 0).then_some(key.catalog_id()?.0)
}

pub(super) fn select<C: Statistics>(
    catalog: &C,
    join: &LogicalOperator<'_>,
    spec: &Requirements<'_>,
    demand: Demand<'_>,
    aggregate: bool,
) -> Output {
    use LogicalOperator::*;
    let Join {
        left, right, kind, ..
    } = join
    else {
        return Output::default();
    };
    let chain = matches!(left.as_ref(), Join { .. });
    let derived = matches!(right.as_ref(), Inline { .. });
    let lateral = matches!(right.as_ref(), Inline { lateral: true, .. });
    let methods = catalog.join_methods();
    let cache = catalog.memoize_enabled();
    let ordered_set =
        if *kind == JoinKind::Left && derived && methods.merge && catalog.sort_enabled() {
            ordered_set(spec)
        } else {
            None
        };
    let local_group = if aggregate
        && !demand.correlated
        && methods.partitionwise
        && catalog.partition_aggregation_enabled()
    {
        Some(if catalog.hash_aggregation_enabled() {
            LocalGroup::Hash
        } else {
            LocalGroup::Sort
        })
    } else {
        None
    };
    let group = if aggregate && chain && lateral {
        Some(if methods.hash {
            Group::Hash
        } else {
            Group::Forward
        })
    } else {
        None
    };
    Output {
        placement: placement(join, spec.filter),
        ordered_set,
        local_group,
        group,
        reduce_lateral: methods.hash
            && (derived || chain || matches!(right.as_ref(), Join { .. } | FunctionScan { .. })),
        flatten: lateral
            && *kind == JoinKind::Inner
            && !demand.startup
            && demand.limit.count.is_none()
            && methods.nested_loop,
        forward_cache: cache && !demand.correlated && chain && lateral,
        cache_marker: cache && (derived || chain),
        buffer_key: !demand.correlated
            && !methods.hash
            && !methods.merge
            && methods.nested_loop
            && *kind == JoinKind::Inner
            && !chain
            && matches!(right.as_ref(), Scan { .. })
            && matches!(spec.projection, [item]
                if matches!(&item.expression, Expr::Column(ColumnRef::Column(key)) if key.relation.0 == 0)),
    }
}
