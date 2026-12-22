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

//! Choose how to probe an inner relation after join order is known.
use crate::planner::best::Best;
use crate::{
    access::Rank,
    plan::{Input, JoinMethod},
    PlanCatalog,
};

/// Primary points bypass enumeration. Equal scores use declaration order.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProbeKind {
    Index(Rank),
    Lookup,
    NestedLoop,
}

pub(super) fn join_method<C: PlanCatalog>(
    catalog: &mut C,
    estimate: crate::cost::ProbeCost,
    rows: Option<crate::cost::ProbeRows>,
    inner: &Input<'_, C::Table, C::Index>,
    kind: query::JoinKind,
    keys: impl Iterator<Item = (Vec<query::Var>, u64)>,
) -> Result<JoinMethod<C::Index>, C::Error> {
    let Input::Table { table, slots, origin } = inner else {
        return Ok(JoinMethod::NestedLoop);
    };
    let cost = |kind| estimate(kind, rows);
    let mut candidates = Vec::new();
    let mut best = Best::new();
    let mut lookup = None;
    for (outer, key) in keys {
        let ty = &outer[0].column_type.sql_type;
        // FULL must see unmatched inner rows. Only a single-key lookup
        // over a complete build side can replace a nested loop here.
        if kind == query::JoinKind::Full {
            if outer.len() == 1 && ty.is_signed_integer() {
                if let Some(inner) = slots.iter().position(|id| *id == key) {
                    return Ok(JoinMethod::Lookup { outer, inner });
                }
            }
            return Ok(JoinMethod::NestedLoop);
        }
        if let [var] = outer.as_slice() {
            if origin.primary_key == Some(key) && ty.is_integer() {
                return Ok(JoinMethod::Primary(var.clone()));
            }
            candidates.push((key, var.clone()));
        }
        if lookup.is_none() && ty.is_signed_integer() {
            if let Some(inner) = slots.iter().position(|id| *id == key) {
                lookup = Some(JoinMethod::Lookup { outer, inner });
            }
        }
    }
    best.offer(
        cost(ProbeKind::NestedLoop),
        ProbeKind::NestedLoop,
        0,
        JoinMethod::NestedLoop,
    );
    if let Some(plan) = lookup {
        best.offer(cost(ProbeKind::Lookup), ProbeKind::Lookup, 0, plan);
    }
    if origin.primary_key.is_some() && !candidates.is_empty() {
        catalog.visit_indexes(table, |index, meta| {
            if let Some((_, var)) = candidates.iter().find(|(key, _)| *key == meta.column.id) {
                let kind = ProbeKind::Index(meta.column.equality_rank());
                best.offer(
                    cost(kind),
                    kind,
                    meta.id,
                    JoinMethod::Index {
                        index,
                        key: var.clone(),
                    },
                );
            }
        })?;
    }
    Ok(best.finish().unwrap_or(JoinMethod::NestedLoop))
}
