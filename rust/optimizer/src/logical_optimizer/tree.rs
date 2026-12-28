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
        use LogicalOperator::*;
        if order == Traversal::TopDown {
            visit(self)?;
        }
        match self {
            Scope(_) | Scan { .. } | OneRow | Sample { .. } | Values { .. } => {}
            Recursive { anchor, .. } => anchor.input.walk(order, visit)?,
            FunctionScan { probes, .. } => walk_probes(probes, order, visit)?,
            Page { input, .. }
            | Inline { input, .. }
            | ScalarSubquery { input }
            | Filter { input, .. }
            | Project { input, .. }
            | Aggregate { input, .. }
            | Window { input, .. }
            | Distinct { input, .. }
            | Order { input, .. }
            | Limit { input, .. } => input.walk(order, visit)?,
            Join {
                left,
                right,
                on_probes,
                ..
            } => {
                left.walk(order, visit)?;
                right.walk(order, visit)?;
                walk_probes(on_probes, order, visit)?;
            }
            SubqueryFilter {
                outer: left,
                inner: right,
                ..
            } => {
                left.walk(order, visit)?;
                right.walk(order, visit)?;
            }
            Set { branches, .. } => {
                for (branch, _) in branches {
                    branch.walk(order, visit)?;
                }
            }
            ScalarApply { outer, probes } => {
                outer.walk(order, visit)?;
                walk_probes(probes, order, visit)?;
            }
        }
        if order == Traversal::BottomUp {
            visit(self)?;
        }
        Ok(())
    }
}

fn walk_probes<'sql, E>(
    probes: &mut [(usize, ScalarProbe<'sql>)],
    order: Traversal,
    visit: &mut impl FnMut(&mut LogicalOperator<'sql>) -> Result<(), E>,
) -> Result<(), E> {
    for (_, probe) in probes {
        match probe {
            ScalarProbe::Rows(rows) => {
                rows.input.walk(order, visit)?;
                walk_probes(&mut rows.children, order, visit)?;
            }
            ScalarProbe::RowTest { input, .. } | ScalarProbe::Query { input, .. } => {
                input.walk(order, visit)?;
            }
        }
    }
    Ok(())
}
