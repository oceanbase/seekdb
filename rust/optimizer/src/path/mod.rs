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

//! Physical access choices. The binding layer supplies metadata only.

mod best;
mod fulltext;
mod index;
mod keys;
mod probe;
mod properties;
mod scan;

pub(crate) use best::valid_cost;
use crate::catalog::FulltextIndex;
use crate::access::{IndexSearch, PrimaryKeySelection};
pub(crate) use fulltext::match_predicate;
pub use index::{equality, range, IndexRule};
pub(crate) use keys::join_keys;
pub(crate) use probe::join_method;
pub use probe::ProbeKind;
pub(crate) use scan::plan_scan;

pub enum AccessStrategy<I> {
    Base(PrimaryKeySelection),
    Index {
        storage: I,
        value: IndexSearch,
    },
    ParallelScan,
    Fulltext {
        index: FulltextIndex,
        matched: query::FulltextMatch,
        output: u64,
    },
}
