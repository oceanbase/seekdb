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

//! Select access paths and construct executable SQL plans.

mod access;
mod lower;
mod query;

pub use lower::{generate_insert_select, generate_joined_write, BoundJoinedTarget, ColumnDefault, LoweredInsertSelect, LoweredQuery, LoweredWrite, LoweringError, WriteColumn};
pub use query::{generate, ColumnOrigin, ColumnOrigins, PlanCatalog, ScanTable};
pub use logical_plan::Unsupported;

use bound_statement::BoundWrite;
use physical_plan::PrimaryKeySelection;

pub fn plan_write(
    write: BoundWrite, columns: &[WriteColumn], primary_key: Option<u64>, indexes: &[catalog_metadata::FulltextIndex],
) -> Result<LoweredWrite, LoweringError> {
    let selection = match &write {
        BoundWrite::Insert { .. } => PrimaryKeySelection::Full,
        BoundWrite::Update { filter, .. } | BoundWrite::Delete { filter } => {
            access::primary_access(filter, primary_key)
        }
    };
    lower::generate_write(write, columns, selection, indexes)
}
