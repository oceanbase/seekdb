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

//! Orchestrate each block. Keep eligibility and cost decisions in the owning modules.

mod best;
mod block;
pub mod cost;
pub mod join;
pub(crate) mod scan;
mod source;
mod subquery;
mod tree;

use self::block::{Block, ProjectionSpec};
use crate::{plan::OptimizedPlan, LogicalPlan, Optimizer, PlanCatalog};

pub(super) fn plan<'sql, C: PlanCatalog>(
    logical: LogicalPlan<'sql>,
    catalog: &mut C,
    parallel: bool,
    optimizer: &Optimizer,
) -> Result<OptimizedPlan<'sql, C::Table, C::Index>, C::Error> {
    let mode = if parallel {
        BlockMode::Parallel
    } else {
        BlockMode::Serial
    };
    Planner { catalog, optimizer }.block(logical, mode)
}

/// Only a top-level scan may be parallel. A correlated block needs outer bindings.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockMode {
    Serial,
    Parallel,
    Correlated,
}

struct Planner<'a, C> {
    catalog: &'a mut C,
    optimizer: &'a Optimizer,
}

impl<C: PlanCatalog> Planner<'_, C> {
    fn block<'sql>(
        &mut self,
        node: LogicalPlan<'sql>,
        mode: BlockMode,
    ) -> Result<OptimizedPlan<'sql, C::Table, C::Index>, C::Error> {
        let Block {
            source,
            mut spec,
            limit,
        } = Block::split(node)?;
        // Decline optional paths before consuming the source or its catalog
        // bindings. A missed optimization must not mask a planning error.
        let mode = match mode {
            BlockMode::Parallel if !matches!(source, LogicalPlan::Scan { .. }) => BlockMode::Serial,
            _ => mode,
        };
        let input = self.source(source, &mut spec, limit, mode)?;
        Ok(spec.finish(input, limit)?)
    }
}
