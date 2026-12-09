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

use bound_statement::{BoundExpr, BoundQuery, SetInput};
use physical_plan::{PhysicalNode, PhysicalPlan, SortKey};
use row_data::{ColumnDesc, RowLayout};
use scalar::InputSlot;
use sql_types::{SqlType, query::SetOperator};

use super::{LoweredQuery, Lowering, LoweringError, limit_count, output_column};

pub(crate) fn generate_set_values<T, I>(
    mut query: BoundQuery<'_>,
) -> Result<LoweredQuery<'_, T, I>, LoweringError> {
    let set = query.set.take().ok_or(LoweringError::Unsupported)?;
    crate::optimizer::check_native_query(&query).map_err(|_| LoweringError::Unsupported)?;
    let SetInput::Values { rows, .. } = set.input else { return Err(LoweringError::Unsupported) };
    let distinct = match set.operator {
        SetOperator::Union => true,
        SetOperator::UnionAll => false,
        _ => return Err(LoweringError::Unsupported),
    };
    let output = query.projection.iter().map(|column| match &column.expression {
        BoundExpr::OutputColumn { ty: None, .. } => Ok(ColumnDesc { ty: SqlType::Null, nullable: true }),
        expression => output_column(expression),
    }).collect::<Result<Vec<_>, _>>()?;
    if output.is_empty() || !rows.len().is_multiple_of(output.len()) {
        return Err(LoweringError::Unsupported);
    }
    let mut lowering = Lowering::new(&[]);
    let rows = rows.chunks_exact(output.len()).map(|row| {
        row.iter().zip(&output).map(|(cell, target)| {
            if target.ty == SqlType::Null {
                lowering.expression(cell)
            } else {
                lowering.assignment(cell, target.ty)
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
    let count = limit_count(&query)?;
    if count != u64::MAX {
        root = PhysicalNode::Limit { input: Box::new(root), count };
    }
    Ok(LoweredQuery {
        plan: PhysicalPlan { root, output: RowLayout::new(output) }, parameter_types: lowering.parameter_types(), output_columns: query.projection,
    })
}
