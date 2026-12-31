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

//! What may survive an execution. A block needs a complete query snapshot
//! even when planning reduces it to a single physical scan.

use super::{
    dependency::{single_table, ReadDependency},
    shape::Candidate,
    snapshot::CachedRead,
};
use crate::{rows::Access, select::{AnalyzedSelect, ReadPlan}, PreparedMetadata};
use ::plan_cache::TemplateCost;
use physical_plan::{PrimaryKeyOperand, PrimaryKeySelection};
use std::sync::Arc;

pub(super) const MAX_BLOCK_PLAN_BYTES: usize = 256 * 1024;

/// An analyzed hit may add a template. It must never replace an existing
/// template with a custom execution's input.
pub(super) struct Admission {
    candidate: Candidate,
    query: Option<Arc<CachedRead>>,
    fresh: bool,
}

pub(super) enum Entry {
    Analyzed(ReadDependency, Arc<CachedRead>),
    Template(ReadDependency, Option<Arc<CachedRead>>, TemplateCost),
}

impl Admission {
    pub(super) fn capture(
        candidate: Candidate, read: &AnalyzedSelect<'_, &Access<'_>>, metadata: &PreparedMetadata, capture_query: bool,
    ) -> Self {
        let candidate = match candidate {
            Candidate::Bypass => Candidate::Bypass,
            _ if !read.ordinary_sources() => Candidate::Replan,
            other => other,
        };
        let query = match candidate {
            Candidate::Bypass => None,
            _ if !capture_query => None,
            _ => CachedRead::capture(read, metadata, candidate).map(Arc::new),
        };
        let candidate = match candidate {
            Candidate::Block | Candidate::Replan if query.is_none() => Candidate::Bypass,
            other => other,
        };
        Self { candidate, query, fresh: true }
    }

    pub(super) fn hit(dependency: &ReadDependency, query: &Arc<CachedRead>) -> Self {
        Self { candidate: dependency.candidate(), query: Some(query.clone()), fresh: false }
    }

    pub(super) fn candidate(&self) -> Candidate { self.candidate }

    pub(super) fn entry(
        self, access: &Access<'_>, plan: &ReadPlan, cost: Option<TemplateCost>,
    ) -> Option<Entry> {
        if !self.fresh && cost.is_none() { return None; }
        let (dependency, cost) = match self.candidate {
            Candidate::Bypass => return None,
            Candidate::Direct { qualified } => {
                let table = single_table(access)?;
                let cost = cost.filter(|_| plan.matches_table(&table));
                (ReadDependency::direct(&table, qualified), cost)
            }
            Candidate::Block | Candidate::Replan => {
                let dependency = self.query.as_ref()?.dependencies(access, self.candidate)?;
                let cost = cost.filter(|_| self.candidate == Candidate::Block && plan.reusable_block()
                    && plan.planning_memory().allocated_bytes <= MAX_BLOCK_PLAN_BYTES);
                (dependency, cost)
            }
        };
        match cost {
            Some(cost) => Some(Entry::Template(dependency, self.query, cost)),
            None if self.fresh => Some(Entry::Analyzed(dependency, self.query?)),
            None => None,
        }
    }
}

impl ReadPlan {
    pub(super) fn stable_path(&self, access: &Access<'_>, candidate: Candidate) -> bool {
        match candidate {
            Candidate::Bypass | Candidate::Replan => false,
            Candidate::Direct { .. } => parameterized_key(self)
                && single_table(access).is_some_and(|table| self.matches_table(&table)),
            Candidate::Block => self.reusable_block(),
        }
    }

    pub(super) fn reusable_block(&self) -> bool {
        !self.requires_transaction && !self.expanded && self.records.is_empty()
            && self.timeout_hint_us().is_none()
    }
}

// All seek bounds must still reference runtime parameters. In particular,
// a custom index probe may embed the first execution's value in its key.
pub(super) fn parameterized_key(plan: &ReadPlan) -> bool {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    let dynamic = |bound| matches!(bound, Included(PrimaryKeyOperand::Parameter(_))
        | Excluded(PrimaryKeyOperand::Parameter(_)) | Unbounded);
    match plan.template_scan().map(|(_, key)| key) {
        Some(PrimaryKeySelection::Point(PrimaryKeyOperand::Parameter(_))) => true,
        Some(PrimaryKeySelection::Range { lower, upper }) => dynamic(lower) && dynamic(upper),
        _ => false,
    }
}
