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

use ::query::BoundWrite;
use executor::plan::PrimaryKeySelection;

pub fn plan_write<E: From<LoweringError>>(
    write: BoundWrite,
    columns: &[WriteColumn],
    strategy: impl Fn(::query::ComparisonOperator) -> Result<Option<::query::Comparison>, E>,
) -> Result<LoweredWrite, E> {
    let selection = match &write {
        BoundWrite::Insert(_) => PrimaryKeySelection::Full,
        BoundWrite::Update { filter, .. } | BoundWrite::Delete { filter } => {
            let keys = access::search_keys(filter, strategy)?;
            access::primary_access(&keys, columns.iter().find(|column| column.primary).map(|column| column.id))
        }
    };
    lower::generate_write(write, columns, selection).map_err(Into::into)
}
