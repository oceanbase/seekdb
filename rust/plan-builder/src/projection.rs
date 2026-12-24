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

//! Bind a target list to a single physical row.

use crate::{PlanBuildError, WriteColumn};
use executor::plan::PhysicalExpr;
use optimizer::physical_planner::{target_column, PhysicalExprBuilder};
use query::TargetEntry;
use sql_types::{ColumnDesc, SqlType};
use std::collections::BTreeMap;
use std::sync::Arc;

pub struct RowProjection {
    pub parameter_types: BTreeMap<usize, SqlType>,
    pub columns: Vec<ColumnDesc>,
    pub expressions: Vec<Arc<PhysicalExpr>>,
}

/// Bind the target list against one physical row, with ordinary statement parameters and calls.
pub fn build_row_projection(
    items: &[TargetEntry<'_>],
    columns: &[WriteColumn],
) -> Result<RowProjection, PlanBuildError> {
    let ids = columns.iter().map(|column| column.id).collect::<Vec<_>>();
    let mut builder = PhysicalExprBuilder::new(&ids);
    let columns = items.iter().map(target_column).collect::<Result<_, _>>()?;
    let expressions = items
        .iter()
        .map(|item| builder.expression(&item.expression))
        .collect::<Result<_, _>>()?;
    Ok(RowProjection {
        parameter_types: builder.parameter_types(),
        columns,
        expressions,
    })
}
