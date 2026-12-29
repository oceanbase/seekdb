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

mod product;
pub use product::{Factor, Product};
pub mod branches;
mod dimensions;
pub mod driver;
pub mod group;
pub mod inner;
mod lateral;
pub mod output;
pub use lateral::{Append, Lateral, Restriction, append_source};
mod seek;
pub use seek::{Method as SeekMethod, Seek};
mod prefix;
pub use prefix::Prefix;
mod disjunction;
pub(in crate::physical_planner) use disjunction::scan as bitmap_scan;
pub use disjunction::{BitmapKey, Disjunction};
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
pub use lookup::{Keys as LookupKeys, LookupOrder};

/// Decisions that depend on the consumer of the complete join, rather
/// than a single binary join in the left-deep input.
#[derive(Clone)]
pub struct Projected {
    pub prefix: Option<Prefix>,
    pub output: output::Output,
    pub values: Option<driver::ValuesPath>,
    pub nested: Option<driver::Projection>,
    pub group: Option<Box<group::Group>>,
    pub inner: Option<inner::Inner>,
    pub filtered: Option<inner::Filtered>,
    pub branches: Option<branches::Branches>,
    pub partition_lateral:
        Option<std::sync::Arc<crate::physical_planner::partition::lateral::Lateral>>,
    pub partitions: Option<Box<crate::physical_planner::partition::join::JoinPaths>>,
    pub lateral: Option<Lateral>,
    pub point: Option<Access>,
    pub reorder: Option<Reorder>,
}
#[derive(Clone)]
pub enum Reorder {
    Product(Product),
    FilteredProduct,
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

pub(in crate::physical_planner) struct Requirements<'a> {
    pub(in crate::physical_planner) projection: &'a [query::TargetEntry<'a>],
    pub(in crate::physical_planner) filter: &'a [Predicate],
    pub(in crate::physical_planner) group_keys: &'a [query::SortKey],
    pub(in crate::physical_planner) group_sets: &'a [Vec<usize>],
    pub(in crate::physical_planner) having: &'a [Predicate],
    pub(in crate::physical_planner) order: &'a [query::SortKey],
    pub(in crate::physical_planner) distinct: bool,
    pub(in crate::physical_planner) fixed_distinct: bool,
    pub(in crate::physical_planner) nested_key: Option<(u64, i64)>,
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
    } else if product::filtered_self_join(join, filter) {
        Some(Reorder::FilteredProduct)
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
    let output = output::select(
        catalog,
        join,
        &spec,
        demand,
        matches!(node, Aggregate { .. }),
    );
    let values = if matches!(node, Aggregate { .. }) {
        driver::values(catalog, join)?
    } else {
        None
    };
    let nested = if methods.hash && methods.nested_loop && filter.is_empty() {
        driver::projected(catalog, join)?
    } else {
        None
    };
    let group = group::select(catalog, join, &spec, independent, startup)?;
    let inner = if !startup {
        inner::select(catalog, join, &spec, independent)?
    } else {
        None
    };
    let filtered = if independent && methods.nested_loop && !methods.hash && !methods.merge {
        inner::filtered(catalog, join)?
    } else {
        None
    };
    let branches = if independent && !startup {
        branches::select(
            catalog,
            join,
            &spec,
            matches!(reorder, Some(Reorder::Lookup(_))),
        )?
    } else {
        None
    };
    let lateral = lateral::select(catalog, join, spec.filter.len(), independent)?;
    let partition_lateral = if independent {
        crate::physical_planner::partition::lateral::select(catalog, join, filter, startup)?
            .map(std::sync::Arc::new)
    } else {
        None
    };
    let partitions = if independent {
        crate::physical_planner::partition::join::select(catalog, join, &spec, startup)?
    } else {
        None
    };
    let prefix = if independent && !demand.parallel && matches!(node, Project { .. })
        && reorder.is_none() && point.is_none() && partitions.is_none() && lateral.is_none() {
        Prefix::choose(catalog, join, &spec, demand.limit)?
    } else {
        None
    };
    Ok((output != output::Output::default()
        || prefix.is_some()
        || values.is_some()
        || nested.is_some()
        || group.is_some()
        || inner.is_some()
        || filtered.is_some()
        || branches.is_some()
        || point.is_some()
        || reorder.is_some()
        || lateral.is_some()
        || partitions.is_some()
        || partition_lateral.is_some())
    .then_some(Projected {
        prefix,
        output,
        values,
        nested,
        group,
        inner,
        filtered,
        branches,
        partition_lateral,
        partitions,
        point,
        reorder,
        lateral,
    }))
}
