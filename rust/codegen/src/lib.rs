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

//! Translate selected operators and bind output columns for the SQL service.

mod output;
mod write;
use query::TargetEntry;
pub use optimizer::physical_planner::{row_expression, LoweringError};
use optimizer::physical_planner::{target_column, Lowering};
pub use output::{generate, generate_init, LoweredQuery, OutputColumn};
use sql_types::{ColumnDesc, SqlType};
use std::collections::BTreeMap;
use std::sync::Arc;
pub use write::{generate_write, ColumnDefault, LoweredWrite, WriteColumn};

pub struct RowProjection {
    pub parameter_types: BTreeMap<usize, SqlType>,
    pub columns: Vec<ColumnDesc>,
    pub expressions: Vec<Arc<scalar::PhysicalExpr>>,
}

/// Lower the target list against one physical row, with ordinary statement parameters and calls.
pub fn project_row(
    items: &[TargetEntry<'_>],
    columns: &[WriteColumn],
) -> Result<RowProjection, LoweringError> {
    let ids = columns.iter().map(|column| column.id).collect::<Vec<_>>();
    let mut lowering = Lowering::new(&ids);
    let columns = items.iter().map(target_column).collect::<Result<_, _>>()?;
    let expressions = items
        .iter()
        .map(|item| lowering.expression(&item.expression))
        .collect::<Result<_, _>>()?;
    Ok(RowProjection {
        parameter_types: lowering.parameter_types(),
        columns,
        expressions,
    })
}

/// Compile an expression whose caller supplies session services, including
/// RETURNING projections and user-defined aggregate callbacks.
pub fn session_expression(
    expr: &::query::Expr,
    columns: &[u64],
) -> Result<std::sync::Arc<scalar::PhysicalExpr>, LoweringError> {
    Lowering::new(columns).expression(expr)
}

/// Compile a DEFAULT evaluated with session services, including stored routines.
pub fn default_assignment(
    expr: &::query::Expr,
    target: sql_types::SqlType,
) -> Result<std::sync::Arc<scalar::PhysicalExpr>, LoweringError> {
    Lowering::new(&[]).assignment(expr, target)
}

/// Use the same destination assignment as INSERT and UPDATE during a rewrite.
pub fn row_assignment(
    expr: &::query::Expr,
    columns: &[u64],
    target: sql_types::SqlType,
) -> Result<std::sync::Arc<scalar::PhysicalExpr>, LoweringError> {
    Lowering::standalone(columns).assignment(expr, target)
}
