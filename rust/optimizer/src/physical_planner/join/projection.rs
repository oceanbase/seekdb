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

//! Choose joins whose order or access depends on the surrounding query block.
use super::point::{self, Access};
use crate::{LogicalOperator, physical_planner::scan::choose::Demand};
use query::Predicate;

pub(super) mod product;
pub use product::Product;
mod dimensions;
mod lateral;
pub use lateral::{Append, Lateral, Restriction, append_source};
mod seek;
pub use seek::{Method as SeekMethod, Seek};
mod disjunction;
pub use disjunction::Disjunction;
mod indexed;
pub use indexed::Lookup as DimensionLookup;
mod projected;
mod propagate;
pub use dimensions::{Dimensions, Fixed, LoopQuals, join_key};
pub use projected::Pulled;
pub use propagate::Propagated;
mod foreign;
mod lookup;
pub use foreign::ForeignJoin;
pub use lookup::LookupOrder;

/// Decisions that depend on the consumer of the complete join, rather
/// than a single binary join in the left-deep input.
#[derive(Clone)]
pub struct Projected {
    pub outer:Option<std::sync::Arc<crate::physical_planner::partition::projected::Projected>>,
    pub global:Option<std::sync::Arc<crate::physical_planner::partition::global::Global>>,
    pub levels:Option<std::sync::Arc<crate::physical_planner::partition::levels::Plan>>,
    pub computed:Option<std::sync::Arc<crate::physical_planner::partition::computed::Computed>>,
    pub partitions:Option<std::sync::Arc<crate::physical_planner::partition::Aligned>>,
    pub lateral: Option<Lateral>,
    pub point: Option<Access>,
    pub reorder: Option<Reorder>,
}
#[derive(Clone)]
pub enum Reorder {
    Product(Product),
    SmallLoops(LoopQuals),
    Seek(Box<Seek>),
    Disjunction(Box<Disjunction>),
    Pulled(Box<Pulled>),
    Propagated(Propagated),
    Dimensions(Box<Dimensions>),
    Optional,
    Fixed(Fixed),
    Lookup(Box<LookupOrder>),
    Foreign(ForeignJoin),
}

pub(super) struct Requirements<'a> {
    pub(super) projection: &'a [query::TargetEntry<'a>],
    pub(super) filter: &'a [Predicate],
    pub(super) group_keys: &'a [query::SortKey],
    pub(super) group_sets: &'a [Vec<usize>],
    pub(super) having: &'a [Predicate],
    pub(super) order: &'a [query::SortKey],
    pub(super) distinct: bool,
    pub(super) fixed_distinct: bool,
    pub(super) nested_key: Option<(u64, i64)>,
}

pub(in crate::physical_planner) fn select<C: crate::Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    demand: Demand<'_>,
    nested_key: Option<(u64, i64)>,
) -> Result<Option<Projected>, C::Error> {
    use LogicalOperator::*;
    let (input, columns) = match node {
        Project { input, columns, .. }
        | Window { input, columns, .. }
        | Aggregate { input, columns, .. } => (input, columns),
        _ => return Ok(None),
    };
    let (join, filter) = match input.as_ref() {
        Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        input => (input, &[][..]),
    };
    let Join { lock: None, .. } = join else {
        return Ok(None);
    };
    let mut spec = Requirements {
        projection: columns,
        filter,
        group_keys: &[],
        group_sets: &[],
        having: &[],
        order: demand.order,
        distinct: demand.distinct.is_some(),
        fixed_distinct: demand.fixed_distinct,
        nested_key,
    };
    if let Aggregate {
        keys, sets, having, ..
    } = node
    {
        spec.group_keys = keys;
        spec.group_sets = sets;
        spec.having = having;
    }
    let point = point::choose(catalog, join, &spec)?;
    let startup = (demand.startup || demand.limit.count == Some(1) && demand.limit.offset == 0)
        && spec.order.is_empty()
        && !spec.distinct
        && spec.group_keys.is_empty()
        && filter.is_empty();
    let methods = catalog.join_methods();
    let independent = !demand.correlated;
    let loops = if independent && !demand.startup {
        dimensions::small_loops(join, &spec, catalog)?
    } else {
        None
    };
    let reorder = if let Some(plan) = loops {
        Some(Reorder::SmallLoops(plan))
    } else if let Some(path) = if independent
        && spec.filter.is_empty()
        && catalog.index_scans_enabled()
        && methods.nested_loop
        && !demand.startup
    {
        seek::request(catalog, join)?
    } else {
        None
    } {
        Some(Reorder::Seek(Box::new(path)))
    } else if let Some(path) = if independent {
        Disjunction::choose(catalog, join, &spec)?
    } else {
        None
    } {
        Some(Reorder::Disjunction(Box::new(path)))
    } else if let Some(path) =
        (independent && methods.hash && methods.nested_loop && !demand.startup)
            .then(|| Pulled::choose(join, spec.filter))
            .flatten()
    {
        Some(Reorder::Pulled(Box::new(path)))
    } else if matches!(point, Some(Access::Chain(_))) {
        None
    } else if let Some(path) =
        if independent && methods.hash && methods.nested_loop && catalog.index_scans_enabled() {
            Propagated::choose(join, &spec, catalog)?
        } else {
            None
        }
    {
        Some(Reorder::Propagated(path))
    } else if let Some(path) = Dimensions::choose(catalog, join, &spec)? {
        Some(Reorder::Dimensions(Box::new(path)))
    } else if independent
        && spec.filter.is_empty()
        && methods.nested_loop
        && dimensions::optional(join)
    {
        Some(Reorder::Optional)
    } else if methods.nested_loop && dimensions::fixed(join, spec.filter) {
        Some(Reorder::Fixed(dimensions::fixed_access(
            join,
            spec.filter,
            catalog,
        )?))
    } else if startup {
        None
    } else if let Some(path) = (demand.distinct == Some(0))
        .then(|| product::select(join, &spec, catalog))
        .flatten()
    {
        Some(Reorder::Product(path))
    } else if let Some(path) = lookup::request(catalog, join, &spec)? {
        Some(Reorder::Lookup(Box::new(path)))
    } else if !demand.correlated && catalog.join_methods().hash {
        foreign::estimate(catalog, join, &spec)?.map(Reorder::Foreign)
    } else {
        None
    };
    let lateral = lateral::select(catalog, join, spec.filter.len(), independent)?;
    let partitions=if independent && methods.partitionwise && methods.hash && !startup {
        crate::physical_planner::partition::Aligned::select(catalog,join,filter,!spec.group_keys.is_empty(),columns)?
    }else{None};
    let outer=if independent && methods.partitionwise{
        crate::physical_planner::partition::projected::select(catalog,join,filter,!spec.group_keys.is_empty())?
    }else{None};
    let global=if independent && methods.partitionwise && !startup{
        crate::physical_planner::partition::global::select(catalog,join,filter,columns)?
    }else{None};
    let levels=if independent && methods.partitionwise && methods.hash && !startup{
        crate::physical_planner::partition::levels::select(catalog,join,filter,columns)?
    }else{None};
    let computed=if independent && methods.partitionwise{
        crate::physical_planner::partition::computed::Computed::select(catalog,join,filter,!spec.group_keys.is_empty() && spec.group_sets.is_empty(),startup,partitions.is_some())?
    }else{None};
    Ok(
        (point.is_some() || reorder.is_some() || lateral.is_some() || partitions.is_some() || computed.is_some() || levels.is_some() || global.is_some() || outer.is_some()).then_some(Projected {
            outer,global,levels,computed,partitions,
            point,
            reorder,
            lateral,
        }),
    )
}
