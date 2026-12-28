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
        visit: &mut impl FnMut(&mut Self, usize) -> Result<(), E>,
    ) -> Result<(), E> {
        use LogicalOperator::*;
        match self {
            Scope(_) | Modify { .. } | Scan { .. } | OneRow | Sample { .. } | Values { .. } => {}
            Recursive { anchor, .. } => visit(&mut anchor.input, 0)?,
            FunctionScan { probes, .. } => walk_probes(probes, 1, visit)?,
            Inline { input, lateral, .. } => visit(input, usize::from(*lateral))?,
            ScalarSubquery { input } => visit(input, 1)?,
            Page { input, .. }
            | Filter { input, .. }
            | Project { input, .. }
            | Aggregate { input, .. }
            | Window { input, .. }
            | Distinct { input, .. }
            | Order { input, .. }
            | Limit { input, .. } => visit(input, 0)?,
            Join {
                left,
                right,
                on_probes,
                ..
            } => {
                visit(left, 0)?;
                visit(right, 0)?;
                walk_probes(on_probes, 1, visit)?;
            }
            SubqueryFilter {
                outer: left,
                inner: right,
                ..
            } => {
                visit(left, 0)?;
                visit(right, 1)?;
            }
            Set { branches, .. } => {
                for (branch, _) in branches {
                    visit(branch, 0)?;
                }
            }
            ScalarApply { outer, probes, .. } => {
                visit(outer, 0)?;
                walk_probes(probes, 1, visit)?;
            }
        }
        Ok(())
    }
}

fn walk_probes<'sql, E>(
    probes: &mut [(usize, ScalarProbe<'sql>)],
    depth: usize,
    visit: &mut impl FnMut(&mut LogicalOperator<'sql>, usize) -> Result<(), E>,
) -> Result<(), E> {
    for (_, probe) in probes {
        match probe {
            ScalarProbe::Rows(rows) => {
                visit(&mut rows.input, depth)?;
                walk_probes(&mut rows.children, depth + 1, visit)?;
            }
            ScalarProbe::RowTest { input, .. } | ScalarProbe::Query { input, .. } => {
                visit(input, depth)?;
            }
        }
    }
    Ok(())
}
