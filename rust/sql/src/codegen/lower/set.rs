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

use binding::bound::{BoundExpr};
use executor::plan::{PhysicalNode, PhysicalPlan, SortKey};
use row_data::{ColumnDesc, RowLayout};
use scalar::InputSlot;
use sql_types::LogicalType;

use super::{LoweredQuery, Lowering, LoweringError, ProjectionSpec, output_column};

pub(crate) fn generate_set_values<T, I>(
    query: ProjectionSpec<'_>, rows: Vec<BoundExpr>, count: u64,
) -> Result<LoweredQuery<'_, T, I>, LoweringError> {
    let distinct = query.distinct;
    let output = query
        .projection
        .iter()
        .map(|column| match &column.expression {
            BoundExpr::OutputColumn {
                result_column_type: None,
                ..
            } => Ok(ColumnDesc {
                logical_type: LogicalType::NULL,
                nullable: true,
            }),
            expression => output_column(expression),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if output.is_empty() || !rows.len().is_multiple_of(output.len()) {
        return Err(LoweringError::Unsupported);
    }
    let mut lowering = Lowering::new(&[]);
    let rows = rows.chunks_exact(output.len()).map(|row| {
        row.iter().zip(&output).map(|(cell, target)| {
            super::check_projection(cell)?;
            if target.logical_type == LogicalType::NULL {
                lowering.expression(cell)
            } else {
                lowering.assignment(cell, target.logical_type.clone())
            }
        }).collect::<Result<_, _>>()
    }).collect::<Result<_, _>>()?;
    let mut root = PhysicalNode::Values { rows };
    let mut keys = Vec::new();
    for order in &query.order {
        let BoundExpr::OutputColumn { index, .. } = order.expression else { return Err(LoweringError::Unsupported) };
        keys.push(SortKey { slot: InputSlot(index.0), descending: order.descending, nulls_first: order.nulls_first });
    }
    if distinct {
        for slot in 0..output.len() {
            if !keys.iter().any(|key| key.slot.0 == slot) {
                keys.push(SortKey { slot: InputSlot(slot), descending: false, nulls_first: true });
            }
        }
    }
    if !keys.is_empty() {
        let distinct_keys = distinct.then(|| keys.clone());
        root = PhysicalNode::Sort { input: Box::new(root), keys };
        if let Some(keys) = distinct_keys {
            root = PhysicalNode::Distinct { input: Box::new(root), keys };
        }
    }
    if count != u64::MAX {
        root = PhysicalNode::Limit { input: Box::new(root), count };
    }
    Ok(LoweredQuery {
        plan: PhysicalPlan { root, output: RowLayout::new(output) }, parameter_types: lowering.parameter_types(), output_columns: query.projection,
    })
}
