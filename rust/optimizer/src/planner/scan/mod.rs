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

//! Choose a scan and its output layout from the query block's requirements.

pub mod access;
mod index;

pub use index::{equality, range, IndexRule};

use self::access::{IndexSearch, PrimaryKeySelection};
use crate::catalog::FulltextIndex;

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
