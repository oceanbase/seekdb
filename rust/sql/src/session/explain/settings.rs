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

use super::Access;
use variables::Key;

// PostgreSQL 19's GUC_EXPLAIN entries supported by the session catalog.
// Keep this list explicit so new session variables stay private by default.
const PLANNING_SETTINGS: &[Key] = &[
    Key::ConstraintExclusion,
    Key::DebugParallelQuery,
    Key::EffectiveIoConcurrency,
    Key::EnableBitmapscan,
    Key::EnableEagerAggregate,
    Key::EnableHashagg,
    Key::EnableHashjoin,
    Key::EnableIncrementalSort,
    Key::EnableIndexonlyscan,
    Key::EnableIndexscan,
    Key::EnableMaterial,
    Key::EnableMemoize,
    Key::EnableMergejoin,
    Key::EnableNestloop,
    Key::EnableParallelAppend,
    Key::EnableParallelHash,
    Key::EnablePartitionPruning,
    Key::EnablePartitionwiseAggregate,
    Key::EnablePartitionwiseJoin,
    Key::EnablePresortedAggregate,
    Key::EnableSeqscan,
    Key::EnableSort,
    Key::FromCollapseLimit,
    Key::Geqo,
    Key::GeqoThreshold,
    Key::HashMemMultiplier,
    Key::JoinCollapseLimit,
    Key::MaxParallelWorkers,
    Key::MaxParallelWorkersPerGather,
    Key::MinParallelIndexScanSize,
    Key::MinParallelTableScanSize,
    Key::ParallelLeaderParticipation,
    Key::ParallelSetupCost,
    Key::ParallelTupleCost,
    Key::PlanCacheMode,
    Key::RandomPageCost,
    Key::SearchPath,
    Key::WorkMem,
];

pub(in crate::session) fn settings(access: &Access<'_>) -> Vec<(&'static str, String)> {
    let Some((_, session)) = access.settings else {
        return Vec::new();
    };
    // ANALYZE can run set_config(). Its changes are visible to this
    // statement before the caller publishes them at successful completion.
    let staged = access.statement_settings.map(|cell| cell.borrow());
    let session = staged
        .as_ref()
        .and_then(|state| state.as_deref())
        .unwrap_or(session);
    collect(session)
}

pub(in crate::session) fn collect(session: &variables::SessionSettings) -> Vec<(&'static str, String)> {
    PLANNING_SETTINGS
        .iter()
        .filter_map(|&key| {
            // Compare the effective value (including SET LOCAL) with the
            // built-in default. A role or database can override RESET.
            let value = session.get(key)?;
            (value != key.default_value()).then(|| (key.name(), key.show(value)))
        })
        .collect()
}
