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

//! Choose storage access for bound predicates and join keys.

mod intervals;
pub use intervals::integer_intervals;
pub(super) use optimizer::physical_planner::scan::match_predicate;

use catalog_types::FulltextIndex;
use physical_plan::IndexSearch;
use physical_plan::PrimaryKeySelection;

pub(super) enum AccessStrategy<I> {
    Base(PrimaryKeySelection),
    Point(Vec<physical_plan::KeyArgument>),
    Index { storage: I, value: IndexSearch },
    ParallelScan,
    Fulltext { index: FulltextIndex, matched: query::FulltextMatch, output: u64 },
}

pub(super) use optimizer::access::search_keys;
use optimizer::access::SearchKey;
pub use optimizer::access::key_comparison;


use optimizer::physical_planner::scan::IndexKey;

pub(super) fn bind_key(key: IndexKey) -> IndexSearch {
    match key {
        IndexKey::Tuple(key) => IndexSearch::Tuple(key),
        IndexKey::Point(value) => IndexSearch::Point(value),
        IndexKey::SignedRange { lower, upper } => IndexSearch::SignedRange { lower, upper },
    }
}

pub(super) fn index_search_key(
    filter: &[SearchKey<'_>], column_id: u64, use_range: bool,
) -> Option<IndexSearch> {
    optimizer::access::index_search_key(filter, column_id, use_range).map(bind_key)
}

pub(super) use optimizer::physical_planner::join::placement::{prefix_filter, selective_outer, JoinPrefix};

pub(super) use optimizer::access::{hash_equality, join_equality, join_keys};
