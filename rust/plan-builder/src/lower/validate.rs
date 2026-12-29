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

//! Check every input before the first destructive binding. A missing
//! strategy is a planner error and cannot be repaired by the slot binder.

use super::PlanCatalog;
use optimizer::{LogicalOperator, ScalarProbe, ScanBinding};

#[derive(Debug)]
pub enum InvalidPlan {
    MissingStrategy(&'static str),
    MissingBinding(usize),
    DuplicateBinding(usize),
    OutputWidth {expected:usize,actual:usize},
    UnexpandedScope,
    SetArity,
    InvalidLoop,
    UnboundColumn,
}

impl From<InvalidPlan> for error::Error {
    fn from(error: InvalidPlan) -> Self {
        use InvalidPlan::*;
        let detail = match error {
            OutputWidth{expected,actual}=>format!("expected {expected} output columns, received {actual}"),
            MissingStrategy(operator) => format!("{operator} has no implementation strategy"),
            MissingBinding(index) => format!("scan {index} has no matching authorized binding"),
            DuplicateBinding(index) => format!("scan {index} consumes a binding more than once"),
            UnexpandedScope => "a query scope has not been expanded".into(),
            SetArity => "set strategy and operand counts differ".into(),
            InvalidLoop => "nested loop inputs do not match the selected strategy".into(),
            UnboundColumn => "a required input column is missing from the layout".into(),
        };
        sql_error::Diagnostic::error(
            sql_error::SqlState::INTERNAL_ERROR,
            format!("invalid logical plan: {detail}"),
        )
        .into()
    }
}

fn probes(list: &[(usize, ScalarProbe<'_>)]) -> Result<(), InvalidPlan> {
    for (_, probe) in list {
        if let ScalarProbe::Rows(row) = probe {
            if row.strategy.is_none() {
                return Err(InvalidPlan::MissingStrategy("row probe"));
            }
            probes(&row.children)?;
        }
    }
    Ok(())
}

pub(super) fn check<C: PlanCatalog>(
    root: &mut LogicalOperator<'_>,
    discarded: &[ScanBinding<'_>],
    catalog: &C,
) -> Result<(), InvalidPlan> {
    use LogicalOperator::*;
    // Most blocks fit in a single machine word. Keep outer instance
    // numbers intact when checking an initializer by itself.
    let mut seen = 0u64;
    let mut overflow = std::collections::BTreeSet::new();
    let mut check = |source: &ScanBinding<'_>| {
        let instance = source.instance();
        if !catalog.has_binding(source) {
            return Err(InvalidPlan::MissingBinding(instance));
        }
        let unique = if instance < 64 {
            let mask = 1 << instance;
            let unused = seen & mask == 0;
            seen |= mask;
            unused
        } else {
            overflow.insert(instance)
        };
        if !unique {
            return Err(InvalidPlan::DuplicateBinding(instance));
        }
        Ok(())
    };
    for source in discarded {
        check(source)?;
    }
    root.walk(
        optimizer::logical_optimizer::Traversal::TopDown,
        &mut |node| {
            match node {
                Scope(_) => return Err(InvalidPlan::UnexpandedScope),
                ScalarApply { strategy: None, .. } => return Err(InvalidPlan::MissingStrategy("scalar apply")),
                SubqueryFilter { strategy: None, .. } => return Err(InvalidPlan::MissingStrategy("subquery filter")),
                Window { strategy: None, .. } => return Err(InvalidPlan::MissingStrategy("window")),
                Recursive { anchor, .. } if anchor.strategy.is_none() => {
                    return Err(InvalidPlan::MissingStrategy("recursive term"));
                }
                Join { strategy: None, .. } => return Err(InvalidPlan::MissingStrategy("join")),
                Scan { strategy: None, .. } => return Err(InvalidPlan::MissingStrategy("scan")),
                Aggregate { strategy: None, .. } => {
                    return Err(InvalidPlan::MissingStrategy("aggregate"));
                }
                Distinct { strategy: None, .. } => {
                    return Err(InvalidPlan::MissingStrategy("distinct"));
                }
                Order { strategy: None, .. } => return Err(InvalidPlan::MissingStrategy("order")),
                Set { strategy: None, .. } => {
                    return Err(InvalidPlan::MissingStrategy("set operation"));
                }
                Set {
                    strategy: Some(strategy),
                    branches,
                    ..
                } if branches.len() != strategy.arms.len() => return Err(InvalidPlan::SetArity),
                Scan { table, .. }
                | Sample { table, .. }
                | Recursive {
                    joined: Some((_, table)),
                    ..
                } => check(table)?,
                ScalarApply { probes: list, .. }
                | Join {
                    on_probes: list, ..
                }
                | FunctionScan { probes: list, .. } => probes(list)?,
                _ => {}
            }
            Ok(())
        },
    )
}
