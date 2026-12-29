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

//! Build alternatives against the same logical tree. Only extraction may
//! install a strategy. The arena and its result identities die here.

use super::{
    Statistics,
    join::{self, JoinStrategy},
    scan::{self, ScanStrategy},
};
use crate::path::{Cost, Inputs, OrderId, Path, PathId, Paths, Request, ResultId};
use crate::{LogicalOperator, Unsupported};

#[derive(Default)]
pub(crate) enum Step {
    #[default]
    Operator,
    Materialize,
    PartitionedDelete(Box<super::partition_exists::DeleteProbe>),
    Subquery(Box<super::subquery::SubqueryStrategy>),
    Apply(Box<super::apply::ApplyPlan>),
    Membership(super::cte::Membership),
    Order(super::OrderStrategy),
    Recursive(super::recursive::Strategy),
    Scan(Box<ScanStrategy>),
    Distinct(super::distinct::DistinctStrategy),
    // Keep the path table compact. Only join and aggregate candidates
    // carry the larger method-specific payloads until extraction.
    Join(Box<join::JoinPlan>),
    Aggregate(Box<super::aggregate::AggregateStrategy>),
    Window(super::window::WindowStrategy),
    Set(Box<super::set::SetStrategy>),
}

impl Step {
    pub(crate) fn join(method:JoinStrategy)->Self {
        Self::Join(Box::new(join::JoinPlan {
            method,
            probe: join::Probe::default(),
            projected: None,
            sequence: None,
            lookups: None,
        }))
    }
}

pub(crate) enum Alternatives {
    One((Step, Cost)),
    Pair {
        first: (Step, Cost),
        second: (Step, Cost),
        tolerance: f64,
    },
}

impl Alternatives {
    pub fn rule(step: Step) -> Self {
        Self::One((step, Cost::Rule))
    }
}

struct Search<'a, C> {
    grouping:Option<Box<super::aggregate::partition::Grouping>>,
    catalog: &'a mut C,
    paths: Paths<Step>,
    results: usize,
    sample: Option<f64>,
}

// Keep only the local choices live while visiting the inputs. In
// particular, aggregate and join selection can use large temporaries.
struct NodeChoices {
    selected: Option<Alternatives>,
    child: Option<Alternatives>,
    chain: Vec<join::nested::Candidate>,
    candidate: Option<join::nested::Candidate>,
    projected: Option<Box<join::projection::Projected>>,
    sequence: Option<Box<join::sequence::Sequence>>,
    lookups: Option<Box<join::point::lookup::Lookups>>,
}

impl<C: Statistics> Search<'_, C> {
    fn indexed_driver(&self, mut id: PathId) -> bool {
        loop {
            let path = self.paths.get(id);
            match (&path.strategy, &path.inputs) {
                (Step::Operator, Inputs::One(child)) => id = *child,
                (Step::Join(plan), _) => return matches!(&plan.method,
                    JoinStrategy::Equality(keys)
                        if matches!(keys.method, join::equality::Method::Lookup { index: Some(_), .. })),
                _ => return false,
            }
        }
    }

    /// A buffered loop fixes a rewindable input. The consumer owns
    /// the physical spool so extraction records it in the join strategy.
    fn rewind(&mut self, child: PathId) -> Result<PathId, Unsupported> {
        let input = self.paths.get(child);
        let mut request = Request::serial(input.result);
        request.rewindable = true;
        if input.satisfies(&request) {
            return Ok(child);
        }
        let mut properties = input.properties.clone();
        properties.rewindable = true;
        let buffered = self.paths.add(Path {
            result: input.result,
            inputs: Inputs::One(child),
            strategy: Step::Materialize,
            properties,
            cost: Cost::Rule,
        });
        self.paths
            .choose(&request, [child, buffered])
            .ok_or(Unsupported)
    }

    fn prepare(
        &mut self,
        node: &mut LogicalOperator<'_>,
        parent: Option<Alternatives>,
        preceding_ranges: usize,
        demand: scan::choose::Demand<'_>,
        request: &Request<'_>,
    ) -> Result<NodeChoices, C::Error> {
        use LogicalOperator::*;
        let order = demand.order;
        let result = request.result;
        let goal = request.row_goal;
        let mut selected = parent;
        let mut child = match node {
            Project { .. } | Aggregate { .. } | Window { .. } if !demand.correlated && !matches!(node,Aggregate{keys,..} if !keys.is_empty()) => join::select(self.catalog, node)?,
            Filter { .. } | Order { .. } => selected.take(),
            Scope(_) | Modify { .. } => return Err(Unsupported.into()),
            _ => None,
        };
        if matches!(node, Project { .. } | Aggregate { .. }) && selected.is_some() {
            child = selected.take();
        }

        if result == ResultId(0) {
            if let Some(join) = join::catalog::select(self.catalog,node)? {
                child = Some(Alternatives::rule(Step::join(JoinStrategy::Catalog(Box::new(join)))));
            }
        }
        if let Some(window)=join::window::select(self.catalog,node,demand)?{
            child=Some(Alternatives::rule(Step::join(JoinStrategy::Window(window))));
        }
        if let Some(partitions) = join::fractional::select(self.catalog,node,demand)? {
            child = Some(Alternatives::rule(Step::join(JoinStrategy::Partitioned(Box::new(partitions)))));
        } else if let Some(probe) = join::parameterized::select(self.catalog,node,demand)? {
            child = Some(Alternatives::rule(Step::join(JoinStrategy::Parameterized(Box::new(probe)))));
        }
        if child.is_none() {
            if let Some(plan) = super::apply::select(self.catalog, node, demand)? {
                child = Some(Alternatives::rule(Step::Apply(Box::new(plan))));
            }
        }
        if child.is_none() {
            let pairs=super::membership::select(self.catalog,node,order,demand.distinct.is_some())?;
            if let Some(strategy)=super::subquery::select(self.catalog,node,demand,pairs.map(Box::new))? {
                child=Some(Alternatives::rule(Step::Subquery(Box::new(strategy))));
            }
        }
        if let Project { input, columns, .. } = node {
            if let Some(set) =
                super::set::strategy(self.catalog, input, columns, !order.is_empty(), goal)?
            {
                child = Some(Alternatives::rule(Step::Set(Box::new(set))));
            }
        }
        if matches!(node, Aggregate { .. }) {
            let mut strategy = super::aggregate::select(self.catalog, node, order)?;
            strategy.partition=self.grouping.take();
            if !demand.correlated&&!self.catalog.forced_parallel(){
                strategy.parallel=super::aggregate::collections::select(self.catalog,node)?;
            }
            if result==ResultId(0)&&!self.catalog.forced_parallel()&&self.catalog.partition_aggregation_enabled(){
                strategy.scalar=super::aggregate::partition::scalar(self.catalog,node)?.map(Box::new);
            }
            strategy.windows=super::window::select(node,order);
            if child.is_none() {
                if let Some(merge)=super::aggregate::input::select(self.catalog,node,demand.distinct.is_some(),&mut strategy)? {
                    child=Some(Alternatives::rule(Step::join(JoinStrategy::GroupMerge(Box::new(merge)))));
                }
            }
            strategy.order=super::aggregate::order::select(
                node,order,self.catalog.presorted_aggregate_enabled(),&strategy.dependent_keys,
            );
            if demand.distinct.is_none() {
                strategy.order.output_prefix=super::aggregate::input::output_prefix(node,order,&strategy.dependent_keys);
            }
            selected = Some(Alternatives::rule(Step::Aggregate(Box::new(strategy))));
        }
        if let Recursive{joined,filter,projection,..}=node{
            let position=joined.as_ref().map(|(position,_)|*position).filter(|_|self.catalog.join_methods().merge);
            let strategy=super::recursive::select(position,filter,projection.len());
            selected=Some(Alternatives::rule(Step::Recursive(strategy)));
        }
        if matches!(node,Window{..}) {
            let mut plan = super::window::select(node,order);
            super::window::condition::select(self.catalog, node, demand.window_filters, &mut plan)?;
            selected=Some(Alternatives::rule(Step::Window(plan)));
        }
        if child.is_none() {
            let group = match &selected {
                Some(Alternatives::One((Step::Aggregate(strategy), _))) => Some(strategy.as_ref()),
                _ => None,
            };
            if let Some(strategy) = scan::choose::select(self.catalog, node, demand, group)? {
                child = Some(Alternatives::rule(Step::Scan(Box::new(strategy))));
            }
        }
        let mut owned = if matches!(node, Join { .. }) && demand.chain.is_empty() {
            join::nested::chain(self.catalog, node, demand, preceding_ranges)?
        } else {
            Vec::new()
        };
        let candidate = owned.last().or_else(|| demand.chain.last()).copied();
        let projected=match (candidate,demand.projected) {
            (Some(info),Some(plan)) if !demand.prefix => {
                let point=join::point::resolve(self.catalog,node,demand,info)?;
                let mut projected=plan.clone();
                projected.point=point;
                Some(Box::new(projected))
            }
            _=>None
        };
        let sequence=match candidate {
            Some(info) if !demand.prefix && info.base==0 && !demand.correlated =>
                join::sequence::select(self.catalog,node,demand,info.probe.right_rows)?.map(Box::new),
            _=>None,
        };
        let lookups=match candidate{
            Some(info)=>join::point::lookup::select(self.catalog,node,demand,info,
                projected.as_ref().and_then(|plan|plan.point.as_ref()),sequence.as_deref())?,
            None=>None,
        };
        if lookups.is_some() || sequence.is_some() {
            join::nested::apply_lookups(&mut owned, lookups.as_deref(), sequence.as_deref());
        }
        let chain = if owned.is_empty() { demand.chain } else { &owned };
        let mut candidate = chain.last().copied();
        if let Some(probe)=&mut candidate{
            probe.probe.unmatched=join::preserve::unmatched(self.catalog,node,demand,*probe)?;
        }
        if matches!(node,Join{kind:query::JoinKind::Right,..}) && selected.is_none()
            && !demand.prefix && !demand.correlated && demand.filters.is_empty()
            && self.catalog.join_methods().nested_loop {
            if let Some(plan)=join::singleton::select(node,self.catalog)? {
                selected=Some(Alternatives::rule(Step::join(JoinStrategy::Singleton(Box::new(plan)))));
            }
        }
        if !demand.prefix && !demand.correlated && self.catalog.join_methods().hash
            && join::restriction::unused_extension(node,demand.filters) {
            selected=Some(Alternatives::rule(Step::join(JoinStrategy::AntiExtension)));
        }
        if !demand.prefix && selected.is_none() && matches!(node, Join{..}) {
            if let Some(index)=super::subquery::values::direct(self.catalog,node,demand.filters)? {
                selected=Some(Alternatives::rule(Step::join(JoinStrategy::Values(index))));
            }
        }
        if matches!(node, Join { .. }) && selected.is_none(){
            let hash=if demand.ranges.is_empty(){join::hash::select(self.catalog,node,demand)?}else{None};
            let candidate=candidate.ok_or(Unsupported)?;
            let method=match hash.or_else(||join::preserve::select(self.catalog,node,demand,candidate))
                .or_else(||join::preserve::record(self.catalog,node,candidate)) {
                Some(strategy)=>Some(strategy),
                None=>join::equality::select(self.catalog,node,demand,candidate.probe)?,
            };
            let method = match &method {
                Some(JoinStrategy::Equality(keys))
                    if matches!(keys.method, join::equality::Method::Lookup { .. }) => method,
                _ if self.catalog.join_methods().hash =>
                    join::preserve::parameter_hash(node, candidate).or(method),
                _ => method,
            };
            selected=Some(Alternatives::rule(Step::join(method.unwrap_or(JoinStrategy::Loop{
                driver:candidate.driver,inner:candidate.inner,
            }))));
        }
        if matches!(node, Scan { .. }) && selected.is_none() {
            let mut access = ScanStrategy::primary(values::PrimaryKeySelection::Full);
            if demand.correlated{
                if let Some(index)=scan::lateral::lateral_key(self.catalog,node,demand.filters)?{
                    access.access=scan::AccessMethod::Outer(index);
                }
            }
            selected = Some(Alternatives::rule(Step::Scan(Box::new(access))));
        }
        Ok(NodeChoices {
            selected, child, chain: owned, candidate, projected, sequence, lookups,
        })
    }

    fn enumerate<'sql>(
        &mut self,
        node: &mut LogicalOperator<'sql>,
        parent: Option<Alternatives>,
        context: super::properties::Context<'_, 'sql>,
        demand: scan::choose::Demand<'_>,
    ) -> Result<PathId, C::Error> {
        use LogicalOperator::*;
        use scan::choose::Demand;
        let order = demand.order;
        let goal = demand
            .limit
            .count
            .map(|count| count.saturating_add(demand.limit.offset));
        let result = ResultId(self.results);
        self.results += 1;
        let mut request = Request::serial(result);
        request.available = context.available.map(std::rc::Rc::as_ref);
        request.row_goal = goal;
        let NodeChoices {
            mut selected, mut child, chain: owned, candidate, projected, sequence, lookups,
        } = self.prepare(node, parent, context.preceding_ranges(), demand, &request)?;
        let chain = if owned.is_empty() { demand.chain } else { &owned };
        let mut required = Vec::new();
        let inherited = match node {
            Project { columns, .. } | Aggregate { columns, .. } | Window { columns, .. } => context.project(columns.len()),
            Inline { .. } | Set { .. } => context.block(),
            _ => context,
        };
        let mut inputs = Inputs::None;
        let mut requested = demand.order_id.map(|id| (id, order.len()));
        if let (Set { branches, .. }, Some(Alternatives::One((Step::Set(set), _)))) =
            (&mut *node, &mut selected)
        {
            if branches.len() != set.arms.len() {
                return Err(Unsupported.into());
            }
            for ((branch, _), required) in branches.iter_mut().zip(&mut set.arms) {
                if let super::set::ArmOrder::Request(keys) = required {
                    let input = Box::new(std::mem::replace(branch, OneRow));
                    *branch = Order {
                        strategy: None,
                        input,
                        keys: std::mem::take(keys),
                    };
                }
                // Merge has already chosen each ordered leaf or local sort.
                // Bind its plain scan without competing covering access.
                let access = demand.merge_union.then(|| {
                    let scan = ScanStrategy::primary(values::PrimaryKeySelection::Full);
                    Alternatives::rule(Step::Scan(Box::new(scan)))
                });
                inputs.push(self.enumerate(
                    branch,
                    access,
                    inherited,
                    Demand {
                        // UNION and other set arms see the same enclosing
                        // bindings as their LATERAL parent.
                        correlated: demand.correlated,
                        set_member: set.full_input,
                        startup: set.startup,
                        ..Default::default()
                    },
                )?);
            }
        } else if let Filter{input,predicates}=node {
            inputs.push(self.enumerate(input,child,inherited,Demand{filters:predicates,startup:false,..demand})?);
        } else if let Project{input,join_scope:crate::JoinScope::Ordered(ranges),..}=node {
            inputs.push(self.enumerate(input,child,inherited,Demand{ranges,..demand})?);
        } else if let Join{left,right,kind,conditions,..}=node {
            let pushed=if candidate.is_some_and(|choice|choice.probe.push_right) {
                conditions.clone()
            } else {Vec::new()};
            let nullable=demand.nullable || matches!(kind,query::JoinKind::Full|query::JoinKind::Right);
            let prefix=matches!(left.as_ref(),Join{..});
            let singleton = match &selected {
                Some(Alternatives::One((Step::Join(join), _))) => match &join.method {
                    JoinStrategy::Singleton(plan) => Some(std::slice::from_ref(&plan.restriction)),
                    _ => None,
                },
                _ => None,
            };
            let driver = if !prefix {
                Demand { correlated: demand.correlated, ..Default::default() }
            } else if let Some(filters) = singleton {
                // Estimate the preserved row's independent child without null extension.
                Demand { filters, ..Default::default() }
            } else {
                Demand { prefix: true, nullable, chain: &chain[..chain.len()-1], ..demand }
            };
            inputs.push(self.enumerate(left, None, inherited, driver)?);
            let preceding = context.append(left, candidate.ok_or(Unsupported)?.split);
            let buffer_product = candidate.is_some_and(|choice| choice.buffer_product);
            let next = Demand { correlated: demand.correlated, filters: &pushed, buffer_product, ..Default::default() };
            inputs.push(self.enumerate(right, None, context.after(&preceding), next)?);

            // Materialize the ON scope only after both operands have been planned.
            let mut bindings = context.inputs(self.catalog, node)?;
            let Join { on_probes, .. } = node else { unreachable!() };
            crate::logical_optimizer::walk_probes(on_probes, 1, &mut |input, binding| {
                let next = Demand { correlated: binding.correlated(demand.correlated), ..Default::default() };
                let scope = bindings.child(inherited, binding)?;
                inputs.push(self.enumerate(input, None, scope, next)?);
                Ok::<_, C::Error>(())
            })?;
            required = bindings.required;
        } else if let Order { input, keys, .. } = node {
            let id = OrderId(result);
            requested = Some((id, keys.len()));
            let merge = super::order::merge(self.catalog, input, keys)?;
            let path = self.enumerate(
                input,
                child,
                inherited,
                Demand {
                    order: keys,
                    order_id: Some(id),
                    merge_union: merge.is_some(),
                    ..demand
                },
            )?;
            inputs.push(path);
            // Retain the preferred input if it actually supplies the requested
            // order. Otherwise select its sort enforcer on the same concrete child.
            let enforcer = match merge {
                Some(plan) => super::OrderStrategy::Merge(plan),
                None => super::OrderStrategy::Sort,
            };
            selected = Some(Alternatives::Pair {
                first: (Step::Order(super::OrderStrategy::Input), Cost::Rule),
                second: (Step::Order(enforcer), Cost::Rule),
                tolerance: 1.,
            });
            request.order = Some(id);
        } else {
            let mut bindings = context.inputs(self.catalog, node)?;
            let projected;
            let next = match node {
                Inline { input, lateral, .. } => Demand {
                    correlated: demand.correlated,
                    merge_union: demand.merge_union,
                    buffer_product: demand.buffer_product,
                    // A limit, set, distinct or grouping between the windows
                    // and their consumer changes which rows may be discarded.
                    window_filters: if !*lateral && matches!(input.as_ref(), Window{..}) {
                        demand.filters
                    } else { &[] },
                    ..Default::default()
                },
                Limit { limit, .. } => Demand {
                    limit: *limit,
                    ..demand
                },
                Distinct {
                    input,
                    prefix,
                    requested_order,
                    unordered_consumer,
                    ..
                } => {
                    let strategy = super::distinct::select(
                        self.catalog,
                        input,
                        *prefix,
                        order,
                        *unordered_consumer,
                    )?;
                    let hash_distinct = strategy.hash;
                    let fixed_distinct = strategy.fixed.is_some();
                    selected = Some(Alternatives::rule(Step::Distinct(strategy)));
                    Demand {
                        distinct: Some(*prefix),
                        fixed_distinct,
                        hash_distinct,
                        requested_order: *requested_order,
                        ..demand
                    }
                }
                Project { input, .. } | Window { input, .. } | Aggregate { input, .. }
                    if matches!(input.as_ref(), Scan { .. } | Filter { .. } | Join { .. }) =>
                {
                    projected = join::projection::select(self.catalog,node,demand,if demand.order.is_empty() {
                        join::restriction::nested_key(node)
                    } else { None })?;
                    Demand {
                        projected: projected.as_ref(),
                        buffer_product: demand.buffer_product,
                        correlated:demand.correlated,
                        root_projection:result==ResultId(0)&&matches!(node,Project{..}),
                        grouped:matches!(node,Aggregate{keys,..} if !keys.is_empty()),
                        startup:(demand.startup||demand.limit.count==Some(1)&&demand.limit.offset==0)
                            && demand.order.is_empty()&&demand.distinct.is_none()
                            && !matches!(node,Aggregate{keys,..} if !keys.is_empty()),
                        order: demand.order,
                        order_id: demand.order_id,
                        limit: demand.limit,
                        parallel: demand.parallel,
                        ..Default::default()
                    }
                }
                Project { .. } if demand.merge_union => Demand {
                    correlated: demand.correlated,
                    merge_union: true,
                    ..Default::default()
                },
                _ => Demand{correlated:demand.correlated,..Default::default()},
            };
            // Membership owns its residual WHERE. Only restrictions applied
            // to the first range before the join constrain its orientation.
            let membership = matches!(node, SubqueryFilter { .. });
            node.visit_scoped_inputs(&mut |input, binding| {
                let mut next = Demand { correlated: binding.correlated(next.correlated), ..next };
                if membership && matches!(binding, crate::logical_optimizer::InputBinding::Inherit)
                    && matches!(input, Join { .. })
                {
                    next.fixed_driver = demand.filters.iter()
                        .any(|test| join::placement::prefix_filter(test, 1));
                }
                let scope = bindings.child(inherited, binding)?;
                inputs.push(self.enumerate(input, child.take(), scope, next)?);
                Ok::<_, C::Error>(())
            })?;
            required = bindings.required;
        }

        let outer = super::properties::required(node, &self.paths, required, &inputs)?;
        // An outer lookup retains the original filter. If its parameter
        // cannot be supplied, the unparameterized leaf can still compete.
        if matches!(&selected, Some(Alternatives::One((Step::Scan(scan), _)))
            if matches!(scan.access, scan::AccessMethod::Outer(_))) {
            if let Some(Alternatives::One(first)) = selected.take() {
                let plain = ScanStrategy::primary(values::PrimaryKeySelection::Full);
                selected = Some(Alternatives::Pair {
                    first, second: (Step::Scan(Box::new(plain)), Cost::Rule), tolerance: 1.,
                });
            }
        }
        request.allow_parallel = demand.parallel;
        let mut path = |mut strategy: Step, cost, mut inputs: Inputs| -> Result<PathId, Unsupported> {
            if demand.root_projection {
                if let Step::Scan(scan)=&mut strategy{scan.specialize(self.catalog);}
            }
            if let Step::Join(plan)=&mut strategy {
                plan.projected=projected.clone();
                plan.sequence=sequence.clone();
                plan.lookups=lookups.clone();
                let choice = candidate.ok_or(Unsupported)?;
                plan.probe = choice.probe;
                // A parent can supply a costed loop directly. Apply the access
                // constraints to that choice as well as to the default loop.
                if let JoinStrategy::Loop { driver: join::Side::Left, inner } = &mut plan.method {
                    use join::Rescan;
                    if choice.reopen && matches!(inner, Rescan::Materialize | Rescan::Filtered) {
                        *inner = Rescan::Scan;
                    } else if choice.buffer_after_lookup && !choice.reopen && *inner == Rescan::Scan
                        && self.indexed_driver(inputs.get(0).ok_or(Unsupported)?)
                    {
                        *inner = Rescan::Materialize;
                    }
                }
                if matches!(plan.method, JoinStrategy::Loop { driver: join::Side::Right, .. })
                    && !plan.can_drive_right(node, demand)
                {
                    plan.method = JoinStrategy::Loop { driver: join::Side::Left, inner: join::Rescan::Scan };
                }
                if let JoinStrategy::Loop {
                    driver,
                    inner: join::Rescan::Materialize,
                } = &plan.method {
                    let inner = match (&mut inputs, driver) {
                        (Inputs::Pair(_, right), join::Side::Left) => right,
                        (Inputs::Pair(left, _), join::Side::Right) => left,
                        (Inputs::Many(inputs), side) => inputs
                            .get_mut(usize::from(*side == join::Side::Left))
                            .ok_or(Unsupported)?,
                        _ => return Err(Unsupported),
                    };
                    let properties = &self.paths.get(*inner).properties;
                    // A parameterized scan cannot be replayed across outer rows.
                    if !properties.outer.is_empty() || properties.parallel {
                        plan.method = JoinStrategy::Loop { driver: *driver, inner: join::Rescan::Scan };
                    } else {
                        *inner = self.rewind(*inner)?;
                    }
                }
            }
            let first = inputs.get(0).map(|id| &self.paths.get(id).properties);
            let properties =
                super::properties::delivered(node, &strategy, first, outer.clone(), requested);
            Ok(self.paths.add(Path {
                result,
                inputs,
                strategy,
                properties,
                cost,
            }))
        };
        let winner = match selected.unwrap_or_else(|| Alternatives::rule(Step::Operator)) {
            Alternatives::One((step, cost)) => {
                let only = path(step, cost, inputs)?;
                self.paths.choose(&request, [only]).ok_or(Unsupported)?
            }
            Alternatives::Pair {
                first,
                second,
                tolerance,
            } => {
                let a = path(first.0, first.1, inputs.clone())?;
                let b = path(second.0, second.1, inputs)?;
                request.tolerance = tolerance;
                self.paths.choose(&request, [a, b]).ok_or(Unsupported)?
            }
        };
        if matches!(node, Scan { .. }) {
            if let Some(estimate) = self.paths.get(winner).cost.estimate() {
                self.sample = Some(estimate.cost);
            }
        }
        Ok(winner)
    }

    fn extract(&mut self, node: &mut LogicalOperator<'_>, path: PathId) -> Result<(), Unsupported> {
        let mut selected = self.paths.take_strategy(path);
        // The chosen child determines whether the consumer actually needs
        // a spool. Consume an enforcer only on that loop's inner edge.
        let mut buffered = match &mut selected {
            Step::Join(plan) => match &mut plan.method {
                JoinStrategy::Loop { driver, inner } if *inner == join::Rescan::Materialize => {
                    Some((usize::from(*driver == join::Side::Left), inner))
                }
                _ => None,
            },
            _ => None,
        };
        let mut next = 0;
        node.visit_inputs(&mut |input| {
            let mut child = self.paths.get(path).inputs.get(next).ok_or(Unsupported)?;
            if buffered.as_ref().is_some_and(|(index, _)| *index == next) {
                let (_, inner) = buffered.take().ok_or(Unsupported)?;
                let chosen = self.paths.get(child);
                if !chosen.properties.rewindable { return Err(Unsupported); }
                if matches!(chosen.strategy, Step::Materialize) {
                    child = chosen.inputs.get(0).ok_or(Unsupported)?;
                } else {
                    *inner = join::Rescan::Scan;
                }
            }
            next += 1;
            self.extract(input, child)
        })?;
        if buffered.is_some() || self.paths.get(path).inputs.get(next).is_some() {
            return Err(Unsupported);
        }
        match (node, selected) {
            (LogicalOperator::Scan { strategy, .. }, Step::Scan(access)) => {
                *strategy = Some(access)
            }
            (LogicalOperator::Distinct { strategy, .. }, Step::Distinct(method)) => {
                *strategy = Some(method)
            }
            (LogicalOperator::Join { strategy, .. }, Step::Join(plan)) => {
                *strategy = Some(*plan)
            }
            (LogicalOperator::Window{strategy,..},Step::Window(plan))=> *strategy=Some(plan),
            (node @ LogicalOperator::Aggregate { .. }, Step::Aggregate(mut method)) => {
                super::aggregate::input::extract(node,&mut method);
                let LogicalOperator::Aggregate{strategy,..}=node else {unreachable!()};
                *strategy = Some(*method)
            }
            (LogicalOperator::Recursive{anchor,..},Step::Recursive(choice))=>{
                anchor.strategy=Some(choice);
            }
            (LogicalOperator::Set { strategy, .. }, Step::Set(selected)) => {
                *strategy = Some(selected);
            }
            (LogicalOperator::Order { strategy, .. }, Step::Order(method)) => {
                *strategy = Some(method)
            }
            (LogicalOperator::Filter { input, predicates }, Step::Operator) => {
                super::window::condition::residual(input, predicates);
                // An index recheck references positions in the original predicate list.
                // Only base scans may discard redundant comparison bounds.
                use scan::AccessMethod;
                if let LogicalOperator::Scan {
                    strategy: Some(chosen),
                    ..
                } = input.as_ref()
                {
                    if matches!(
                        chosen.access,
                        AccessMethod::Base(_) | AccessMethod::ParallelScan
                    ) {
                        crate::logical_optimizer::PruneRanges::apply(predicates)?;
                    }
                }
            }
            (LogicalOperator::SubqueryFilter { strategy, .. }, Step::Membership(plan)) => {
                *strategy=Some(Box::new(super::subquery::SubqueryStrategy::Common(plan)));
            }
            (LogicalOperator::SubqueryFilter { strategy, .. }, Step::Subquery(plan)) => {
                *strategy = Some(plan)
            }
            (LogicalOperator::ScalarApply { strategy, .. }, Step::Apply(plan)) => {
                *strategy = Some(plan)
            }
            (LogicalOperator::ScalarApply { probes, strategy, .. }, Step::PartitionedDelete(choice)) => {
                *strategy = Some(Box::default());
                let [(_,crate::ScalarProbe::Rows(probe))] = probes.as_mut_slice() else {return Err(Unsupported)};
                probe.strategy.as_mut().ok_or(Unsupported)?.method = super::probe::ProbeMethod::PartitionedDelete(choice);
            }
            (_, Step::Operator) => {}
            _ => return Err(Unsupported),
        }
        Ok(())
    }
}

pub(crate) fn select<C: Statistics>(
    catalog: &mut C,
    root: &mut LogicalOperator<'_>,
    linked: Option<Alternatives>,
    sample: bool,
    partition_delete: bool,
    empty: bool,
    allow_worker: bool,
) -> Result<(Option<f64>,super::Statement), C::Error> {
    if !catalog.hash_aggregation_enabled() {
        root.walk(crate::logical_optimizer::Traversal::TopDown, &mut |node| {
            super::distinct::complete_order(node);
            Ok::<_, C::Error>(())
        })?;
    }
    let mut access = match linked {
        Some(path)=>Some(path),
        None=>scan::select(catalog, root, sample)?,
    };
    if partition_delete {
        if let Some(probe) = super::partition_exists::select(catalog,root)? {
            access = Some(Alternatives::rule(Step::PartitionedDelete(Box::new(probe))));
        }
    }
    scan::choose::prepare(catalog, root)?;
    let parallel = catalog.forced_parallel();
    let grouping=if !parallel&&catalog.partition_aggregation_enabled(){
        super::aggregate::partition::select(catalog,root)?.map(Box::new)
    }else{None};
    let mut search = Search {
        grouping,
        catalog,
        paths: Paths::new(4),
        results: 0,
        sample: None,
    };
    let winner = search.enumerate(
        root,
        access,
        Default::default(),
        scan::choose::Demand {
            parallel,
            ..Default::default()
        },
    )?;
    let statement=super::statement::choose(search.catalog,root,&search.paths,winner,empty,allow_worker);
    search.extract(root, winner)?;
    Ok((search.sample,statement))
}
