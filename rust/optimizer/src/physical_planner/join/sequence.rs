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

//! Restrictions spanning several consecutive joins. Proofs use the
//! original join kinds and predicates, before null extension or binding.
use crate::{LogicalOperator, Statistics, physical_planner::scan::choose::Demand};
pub mod bitmap;
pub use bitmap::Bitmap;
mod coalesced;
mod full;
mod movable;
mod probe;
pub use coalesced::Inherited;
pub use full::Step;
pub use movable::Movable;
pub use probe::{Key, Tail};

#[derive(Clone)]
pub enum Sequence {
    Bitmap(Bitmap),
    Constant(Vec<Option<Step>>),
    Movable(Movable),
    Inherited(Inherited),
    Probe(Tail),
}

pub(in crate::physical_planner) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    demand: Demand<'_>,
    right_rows: Option<f32>,
) -> Result<Option<Sequence>, C::Error> {
    let methods = catalog.join_methods();
    if methods.merge {
        if let Some(steps) = full::select(catalog, node, demand.filters)? {
            return Ok(Some(Sequence::Constant(steps)));
        }
    }
    if methods.nested_loop && catalog.index_scans_enabled() {
        if let Some(path) = movable::select(catalog, node, demand.filters)? {
            return Ok(Some(Sequence::Movable(path)));
        }
        if !demand.startup {
            if let Some(path) = coalesced::select(catalog, node, demand.filters)? {
                return Ok(Some(Sequence::Inherited(path)));
            }
            if let Some(tail) = probe::select(catalog, node, demand.filters)? {
                return Ok(Some(Sequence::Probe(tail)));
            }
        }
    }
    if methods.nested_loop && !catalog.seqscan_enabled() {
        return Ok(bitmap::select(catalog, node, demand.filters, right_rows)?.map(Sequence::Bitmap));
    }
    Ok(None)
}
