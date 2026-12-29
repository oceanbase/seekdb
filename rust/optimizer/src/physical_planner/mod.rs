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

//! Physical choices on logical inputs. Search has no access to execution state.

mod properties;
pub mod probe;
pub mod apply;
pub mod membership;
pub mod subquery;
pub mod cte;
pub mod partition;
pub mod partition_exists;
pub mod write;

pub mod order;
pub mod recursive;

#[derive(Clone, PartialEq, Eq)]
pub enum OrderStrategy {
    /// Merge ordered append arms, sorting only leaves with no usable index.
    Merge(Box<order::Merge>),
    /// All requested keys are supplied by the selected child.
    Input,
    /// The consumer must establish the missing order, reusing any prefix.
    Sort,
}

pub mod aggregate;
pub mod window;
pub mod distinct;
pub mod cost;
pub mod join;
pub mod scan;
pub(crate) mod search;
pub mod set;
mod statement;
pub use statement::Statement;
mod statistics;
pub use statistics::{JoinMethods, Statistics};
