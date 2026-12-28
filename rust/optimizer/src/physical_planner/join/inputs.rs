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

//! Join choices which depend on the shape of a prefix or its consumer.
//! No physical slots, bound expressions or table handles enter these choices.
use crate::{LogicalOperator, Statistics, physical_planner::scan::choose::Demand};
use LogicalOperator::*;
use query::{Expr, JoinKind, Predicate};

#[derive(Clone, Copy)]
pub enum Product {
    FunctionRight,
    Startup,
    LateralDriver,
    Inject,
    Buffer,
    PreserveUnits,
}

fn driver(right: &LogicalOperator<'_>) -> Option<Product> {
    let LogicalOperator::Inline {
        input,
        lateral: true,
        ..
    } = right
    else {
        return None;
    };
    let LogicalOperator::Project { input, .. } = input.as_ref() else {
        return None;
    };
    let LogicalOperator::Filter { input, .. } = input.as_ref() else {
        return None;
    };
    let LogicalOperator::Join {
        left,
        right,
        kind: query::JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
        ..
    } = input.as_ref()
    else {
        return None;
    };
    if !matches!(**right, LogicalOperator::Inline { lateral: true, .. })
        || !conditions.is_empty()
        || !on_probes.is_empty()
    {
        return None;
    }

    matches!(left.as_ref(), Scan { lock: None, .. }).then_some(Product::LateralDriver)
}

pub(super) fn product<C: Statistics>(
    catalog: &C,
    first: &LogicalOperator<'_>,
    operands: &[(&LogicalOperator<'_>, JoinKind, &[Predicate], bool)],
    filters: &[Predicate],
    demand: Demand<'_>,
) -> Option<Product> {
    if demand.correlated {
        return None;
    }
    let methods = catalog.join_methods();
    if methods.nested_loop {
        if matches!(first, FunctionScan { .. })
            && matches!(
                operands.last(),
                Some((Inline { lateral: false, .. }, JoinKind::Right, ..))
            )
        {
            return Some(Product::FunctionRight);
        }
        if matches!(
            operands,
            [(
                Scan { .. },
                JoinKind::Right,
                [Predicate::Truth(Expr::Boolean(true))],
                true
            )]
        ) && matches!(filters,[p] if !p.any_child(|e|e.depends_on_row()||e.references_outer()||e.uses_parameter()))
        {
            return Some(Product::Startup);
        }
        if !demand.startup && !demand.grouped && filters.is_empty() {
            if let [(right, JoinKind::Inner, [], true)] = operands {
                return driver(right);
            }
        }
    }
    if demand.startup {
        return None;
    }
    match operands {
        [
            (Inline { lateral: true, .. }, JoinKind::Left, ..),
            (Scan { lock: None, .. }, JoinKind::Inner, ..),
        ] if filters.is_empty() && methods.hash => Some(Product::Inject),
        [
            (Join { .. }, JoinKind::Left, ..),
            (Scan { lock: None, .. }, JoinKind::Left, ..),
        ] if filters.is_empty() => Some(Product::Buffer),
        [
            (Inline { lateral: true, .. }, JoinKind::Left, ..),
            (Inline { lateral: false, .. }, JoinKind::Inner, ..),
        ] => Some(Product::PreserveUnits),
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub enum Outer {
    FullHash,
    RightMerge,
    PullKey,
}

#[derive(Clone, Copy)]
pub enum Build {
    Literal,
    Projection { left: bool },
    Parameter,
    Subtree,
}

#[derive(Default, Clone, Copy)]
pub struct Edge {
    pub build: Option<Build>,
    pub outer: Option<Outer>,
    pub ordered: bool,
    pub projected_scan: bool,
    pub restrict_preserved: bool,
    pub tiny_loop: bool,
    pub forward_cache: bool,
    pub cache_missing: bool,
}
pub(super) struct Inputs<'a, 's> {
    pub first: &'a LogicalOperator<'s>,
    pub right: &'a LogicalOperator<'s>,
    pub kind: JoinKind,
    pub conditions: &'a [Predicate],
    pub width: usize,
    pub base: usize,
    pub binary: bool,
    pub small: bool,
    pub simple: bool,
    pub pushed: bool,
}
impl Inputs<'_, '_> {
    pub(super) fn select<C: Statistics>(&self, catalog: &C, demand: Demand<'_>) -> Edge {
        let methods = catalog.join_methods();
        let simple = !demand.correlated && !demand.startup;
        let local = self.base == 0 && self.width == 1;
        let outer = if self.binary && simple {
            match self.kind {
                JoinKind::Full
                    if methods.hash && self.conditions.iter().all(Predicate::is_immutable) =>
                {
                    Some(Outer::FullHash)
                }
                JoinKind::Left
                    if methods.hash && matches!(self.right, Inline { lateral: true, .. }) =>
                {
                    Some(Outer::PullKey)
                }
                JoinKind::Left
                    if methods.merge
                        && !methods.hash
                        && !methods.nested_loop
                        && !matches!(self.right, Join { .. })
                        && self.conditions.iter().all(Predicate::is_immutable) =>
                {
                    Some(Outer::RightMerge)
                }
                _ => None,
            }
        } else {
            None
        };
        let build = if methods.hash && self.simple {
            match (self.kind, self.right) {
                (JoinKind::Inner | JoinKind::Full, Scan { .. })
                    if matches!(self.first, Inline { lateral: true, .. })
                        && self.width == self.base + 1 =>
                {
                    Some(Build::Parameter)
                }
                (JoinKind::Left, Inline { input, .. })
                    if simple && local && !self.binary && self.conditions.len() == 1 =>
                {
                    match input.as_ref() {
                        Project { input, .. }
                            if matches!(input.as_ref(), Scan { .. } | ScalarApply { .. }) =>
                        {
                            Some(Build::Projection {
                                left: matches!(input.as_ref(), ScalarApply { .. }),
                            })
                        }
                        _ if !demand.grouped => Some(Build::Literal),
                        _ => None,
                    }
                }
                (JoinKind::Left, Inline { .. } | Values { .. })
                    if simple && local && !demand.grouped =>
                {
                    Some(Build::Literal)
                }
                (_, Join { .. }) if simple => Some(Build::Subtree),
                _ if simple && self.pushed => Some(Build::Subtree),
                _ => None,
            }
        } else {
            None
        };
        Edge {
            build,
            outer,
            ordered: methods.merge
                && simple
                && self.simple
                && !matches!(self.kind, JoinKind::Full | JoinKind::Right | JoinKind::Anti)
                && matches!(self.right, Inline { .. }),
            // A simple immutable projection shares the buffering policy
            // of a base scan. Keep volatile and parameterized inputs local.
            projected_scan: matches!(self.right, Inline {input,lateral:false,..}
                if matches!(&**input,Project{input,columns,..}
                    if matches!(&**input, Scan{lock:None,..})
                        && columns.iter().all(|p|p.expression.is_immutable()
                            && !p.expression.contains_set_returning_call()))),
            restrict_preserved: self.binary
                && !demand.correlated
                && self.kind == JoinKind::Left
                && matches!(self.right, Join { .. })
                && self.conditions.iter().all(Predicate::is_immutable),
            tiny_loop: self.base > 0
                && self.small
                && methods.nested_loop
                && self.kind == JoinKind::Left,
            forward_cache: self.width >= 2
                && !demand.correlated
                && catalog.memoize_enabled()
                && matches!(
                    self.right,
                    Inline { lateral: true, .. } | FunctionScan { .. }
                ),
            cache_missing: !demand.correlated && catalog.memoize_enabled() && self.width >= 2,
        }
    }
}
