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

//! Traverse each owned logical input, including nested scalar probes.
//! A rule is responsible for respecting query scopes and binding identities.

use crate::{LogicalOperator, ScalarProbe, Unsupported};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Traversal {
    TopDown,
    BottomUp,
}

/// A single bounded pass. Mutations may replace a node, but must preserve
/// its output and the number and identity of authorized table references.
pub trait PlanRule: Sync {
    fn traversal(&self) -> Traversal {
        Traversal::BottomUp
    }
    fn rewrite(&self, node: &mut LogicalOperator<'_>) -> Result<(), Unsupported>;
}

/// How an input is bound when its parent executes. Crossing a query
/// boundary need not bind any parent row (e.g. a statement InitPlan).
#[derive(Clone, Copy)]
pub(crate) enum InputBinding {
    Inherit,
    Independent,
    Parents(usize),
}

impl InputBinding {
    pub(crate) fn correlated(self, inherited: bool) -> bool {
        match self {
            Self::Inherit => inherited,
            Self::Independent => false,
            Self::Parents(_) => true,
        }
    }
}

impl LogicalOperator<'_> {
    pub fn apply_rule(&mut self, rule: &dyn PlanRule) -> Result<(), Unsupported> {
        self.walk(rule.traversal(), &mut |node| rule.rewrite(node))
    }
}

impl<'sql> LogicalOperator<'sql> {
    /// Top-down visits the replacement's children. Bottom-up visits the
    /// original children first and does not revisit the replacement.
    pub fn walk<E>(
        &mut self,
        order: Traversal,
        visit: &mut impl FnMut(&mut Self) -> Result<(), E>,
    ) -> Result<(), E> {
        if order == Traversal::TopDown {
            visit(self)?;
        }
        self.visit_inputs(&mut |input| input.walk(order, visit))?;
        if order == Traversal::BottomUp {
            visit(self)?;
        }
        Ok(())
    }

    /// Visit direct relational inputs in binding order, including probe
    /// roots. Search and extraction must consume exactly the same edges.
    pub(crate) fn visit_inputs<E>(
        &mut self,
        visit: &mut impl FnMut(&mut Self) -> Result<(), E>,
    ) -> Result<(), E> {
        self.visit_scoped_inputs(&mut |node, _| visit(node))
    }

    /// A probe input can be nested inside another row probe. Its edge
    /// then crosses every intervening row scope, not just the first one.
    pub(crate) fn visit_scoped_inputs<E>(
        &mut self,
        visit: &mut impl FnMut(&mut Self, InputBinding) -> Result<(), E>,
    ) -> Result<(), E> {
        use InputBinding::*;
        use LogicalOperator::*;
        match self {
            Scope(_) | Modify { .. } | Scan { .. } | OneRow | Sample { .. } | Values { .. } => {}
            Recursive { anchor, .. } => visit(&mut anchor.input, Inherit)?,
            FunctionScan { probes, .. } => walk_probes(probes, 1, visit)?,
            Inline { input, lateral, .. } => visit(input, if *lateral { Parents(1) } else { Inherit })?,
            ScalarSubquery { input } => visit(input, Independent)?,
            Page { input, .. }
            | Filter { input, .. }
            | Project { input, .. }
            | Aggregate { input, .. }
            | Window { input, .. }
            | Distinct { input, .. }
            | Order { input, .. }
            | Limit { input, .. } => visit(input, Inherit)?,
            Join {
                left,
                right,
                on_probes,
                ..
            } => {
                visit(left, Inherit)?;
                visit(right, Inherit)?;
                walk_probes(on_probes, 1, visit)?;
            }
            SubqueryFilter {
                outer: left,
                inner: right,
                ..
            } => {
                visit(left, Inherit)?;
                // The test and its correlated predicates belong to this
                // operator. Its relational input is built on its own.
                visit(right, Independent)?;
            }
            Set { branches, .. } => {
                for (branch, _) in branches {
                    visit(branch, Inherit)?;
                }
            }
            ScalarApply { outer, probes, .. } => {
                visit(outer, Inherit)?;
                walk_probes(probes, 1, visit)?;
            }
        }
        Ok(())
    }
}

pub(crate) fn walk_probes<'sql, E>(
    probes: &mut [(usize, ScalarProbe<'sql>)],
    depth: usize,
    visit: &mut impl FnMut(&mut LogicalOperator<'sql>, InputBinding) -> Result<(), E>,
) -> Result<(), E> {
    use InputBinding::*;
    for (_, probe) in probes {
        match probe {
            ScalarProbe::Rows(rows) => {
                // Row probes bind the parent prefix even when the result
                // can be reused. Complete query probes can omit it.
                visit(&mut rows.input, Parents(depth))?;
                walk_probes(&mut rows.children, depth + 1, visit)?;
            }
            ScalarProbe::RowTest { input, correlated, .. } => {
                visit(input, if *correlated { Parents(depth) } else { Independent })?;
            }
            ScalarProbe::Query { input, independent, .. } => {
                visit(input, if *independent { Independent } else { Parents(depth) })?;
            }
        }
    }
    Ok(())
}
