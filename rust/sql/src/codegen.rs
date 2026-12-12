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

pub use lower::{ColumnDefault, LoweredQuery, LoweredWrite, LoweringError, WriteColumn};
pub use query::{generate, ColumnOrigin, ColumnOrigins, PlanCatalog, ScanTable};
pub use crate::logical_plan::Unsupported;

use binding::bound::BoundWrite;
use executor::plan::PrimaryKeySelection;

pub fn lower_stored_expression(
    expression: &bound_statement::BoundExpr,
    columns: &[u64],
) -> Result<std::sync::Arc<scalar::PhysicalExpr>, LoweringError> {
    lower::Lowering::new(columns).expression(expression)
}

pub fn plan_write(write: BoundWrite, columns: &[WriteColumn], primary_key: Option<u64>) -> Result<LoweredWrite, LoweringError> {
    let selection = match &write {
        BoundWrite::Insert(_) => PrimaryKeySelection::Full,
        BoundWrite::Update { filter, .. } | BoundWrite::Delete { filter } => {
            access::primary_access(filter, primary_key)
        }
    };
    lower::generate_write(write, columns, selection)
}
