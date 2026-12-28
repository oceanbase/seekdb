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
use crate::path::{Cost, Inputs, Path, PathId, Paths, Properties, Request, ResultId};
use crate::{LogicalOperator, Unsupported};

#[derive(Default)]
pub(crate) enum Step {
    #[default]
    Operator,
    Scan(Box<ScanStrategy>),
    Distinct(super::distinct::DistinctStrategy),
    Join(JoinStrategy),
    Aggregate(super::aggregate::AggregateStrategy),
    Set(Box<super::set::SetStrategy>),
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
    catalog: &'a C,
    paths: Paths<Step>,
    results: usize,
    sample: Option<f64>,
}

impl<C: Statistics> Search<'_, C> {
    fn enumerate(
        &mut self,
        node: &mut LogicalOperator<'_>,
        parent: Option<Alternatives>,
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
        request.row_goal = goal;
        let mut selected = parent;
        let mut child = match node {
            Project { .. } | Aggregate { .. } | Window { .. } => join::select(self.catalog, node)?,
            Filter { .. } => selected.take(),
            Scope(_) => return Err(Unsupported.into()),
            _ => None,
        };
        if matches!(node, Project { .. } | Aggregate { .. }) && selected.is_some() {
            child = selected.take();
        }

        if let Project { input, columns, .. } = node {
            if let Some(set) =
                super::set::strategy(self.catalog, input, columns, !order.is_empty(), goal)?
            {
                child = Some(Alternatives::rule(Step::Set(Box::new(set))));
            }
        }
        if matches!(node, Aggregate { .. }) {
            let strategy = super::aggregate::select(self.catalog, node, order)?;
            selected = Some(Alternatives::rule(Step::Aggregate(strategy)));
        }
        if child.is_none() {
            let group = match &selected {
                Some(Alternatives::One((Step::Aggregate(strategy), _))) => Some(strategy),
                _ => None,
            };
            if let Some(strategy) = scan::choose::select(self.catalog, node, demand, group)? {
                child = Some(Alternatives::rule(Step::Scan(Box::new(strategy))));
            }
        }
        if matches!(node, Scan { .. }) && selected.is_none() {
            let access = ScanStrategy::primary(values::PrimaryKeySelection::Full);
            selected = Some(Alternatives::rule(Step::Scan(Box::new(access))));
        }
        let mut inputs = Inputs::None;
        if let (Set { branches, .. }, Some(Alternatives::One((Step::Set(set), _)))) =
            (&mut *node, &selected)
        {
            for ((branch, _), required) in branches.iter_mut().zip(&set.arms) {
                let keys = match required {
                    super::set::ArmOrder::Request(keys) => keys.as_slice(),
                    _ => &[],
                };
                inputs.push(self.enumerate(
                    branch,
                    None,
                    Demand {
                        order: keys,
                        set_member: set.full_input,
                        ..Default::default()
                    },
                )?);
            }
        } else if let Order { input, keys } = node {
            inputs.push(self.enumerate(
                input,
                child,
                Demand {
                    order: keys,
                    ..demand
                },
            )?);
        } else {
            let next = match node {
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
                    selected = Some(Alternatives::rule(Step::Distinct(strategy)));
                    Demand {
                        distinct: Some(*prefix),
                        hash_distinct,
                        requested_order: *requested_order,
                        ..demand
                    }
                }
                Filter { .. } => demand,
                _ => Demand::default(),
            };
            node.visit_inputs(&mut |input| {
                inputs.push(self.enumerate(input, child.take(), next)?);
                Ok::<_, C::Error>(())
            })?;
        }

        let mut path = |strategy, cost, inputs| {
            self.paths.add(Path {
                result,
                inputs,
                strategy,
                properties: Properties::default(),
                cost,
            })
        };
        let winner = match selected.unwrap_or_else(|| Alternatives::rule(Step::Operator)) {
            Alternatives::One((step, cost)) => path(step, cost, inputs),
            Alternatives::Pair {
                first,
                second,
                tolerance,
            } => {
                let a = path(first.0, first.1, inputs.clone());
                let b = path(second.0, second.1, inputs);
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
        let mut next = 0;
        node.visit_inputs(&mut |input| {
            let child = self.paths.get(path).inputs.get(next).ok_or(Unsupported)?;
            next += 1;
            self.extract(input, child)
        })?;
        if self.paths.get(path).inputs.get(next).is_some() {
            return Err(Unsupported);
        }
        match (node, self.paths.take_strategy(path)) {
            (LogicalOperator::Scan { strategy, .. }, Step::Scan(access)) => {
                *strategy = Some(access)
            }
            (LogicalOperator::Distinct { strategy, .. }, Step::Distinct(method)) => {
                *strategy = Some(method)
            }
            (LogicalOperator::Join { strategy, .. }, Step::Join(method)) => {
                *strategy = Some(method)
            }
            (LogicalOperator::Aggregate { strategy, .. }, Step::Aggregate(method)) => {
                *strategy = Some(method)
            }
            (
                LogicalOperator::Set {
                    strategy, branches, ..
                },
                Step::Set(mut selected),
            ) => {
                for ((branch, _), order) in branches.iter_mut().zip(&mut selected.arms) {
                    if let super::set::ArmOrder::Request(keys) = order {
                        let input = Box::new(std::mem::replace(branch, LogicalOperator::OneRow));
                        *branch = LogicalOperator::Order {
                            input,
                            keys: std::mem::take(keys),
                        };
                    }
                }
                *strategy = Some(selected);
            }
            (LogicalOperator::Filter { input, predicates }, Step::Operator) => {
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
            (_, Step::Operator) => {}
            _ => return Err(Unsupported),
        }
        Ok(())
    }
}

pub(crate) fn select<C: Statistics>(
    catalog: &mut C,
    root: &mut LogicalOperator<'_>,
    sample: bool,
) -> Result<Option<f64>, C::Error> {
    if !catalog.hash_aggregation_enabled() {
        root.walk(crate::logical_optimizer::Traversal::TopDown, &mut |node| {
            super::distinct::complete_order(node);
            Ok::<_, C::Error>(())
        })?;
    }
    let access = scan::select(catalog, root, sample)?;
    scan::choose::prepare(catalog, root)?;
    let mut search = Search {
        catalog,
        paths: Paths::new(4),
        results: 0,
        sample: None,
    };
    let winner = search.enumerate(
        root,
        access,
        scan::choose::Demand {
            parallel: catalog.forced_parallel(),
            ..Default::default()
        },
    )?;
    search.extract(root, winner)?;
    Ok(search.sample)
}
