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

use std::sync::Arc;

use executor::plan::{PhysicalNode, PhysicalPlan, SortKey};
use query::Expr;
use scalar::InputSlot;
use sql_types::{ColumnDesc, RowLayout, SqlType};

use super::{LoweredQuery, Lowering, LoweringError, ProjectionSpec, target_column};

pub(crate) fn generate_set_values<T, I>(
    query: ProjectionSpec<'_>,
    rows: Vec<Expr>,
    count: u64,
) -> Result<LoweredQuery<'_, T, I>, LoweringError> {
    let output = query
        .projection
        .iter()
        .map(|column| match &column.expression {
            Expr::OutputRef {
                return_type: None, ..
            } if column.sql_type.is_none() => Ok(ColumnDesc {
                sql_type: SqlType::NULL,
                nullable: true,
            }),
            _ => target_column(column),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if output.is_empty() || !rows.len().is_multiple_of(output.len()) {
        return Err(LoweringError::Unsupported);
    }
    let mut lowering = Lowering::new(&[]);
    let rows = rows.chunks_exact(output.len()).map(|row| {
        row.iter().zip(&output).map(|(cell, target)| {
            super::check_projection(cell)?;
            if target.sql_type == SqlType::NULL {
                lowering.expression(cell)
            } else {
                lowering.assignment(cell, target.sql_type.clone())
            }
        }).collect::<Result<_, _>>()
    }).collect::<Result<_, _>>()?;
    finish_set(query, PhysicalNode::Values { rows }, output, count, lowering.parameter_types())
}

pub(crate) fn finish_set<T, I>(
    query: ProjectionSpec<'_>,
    mut root: PhysicalNode<T, I>,
    output: Vec<ColumnDesc>,
    count: u64,
    parameter_types: std::collections::BTreeMap<usize, sql_types::SqlType>,
) -> Result<LoweredQuery<'_, T, I>, LoweringError> {
    let distinct = query.distinct;
    let mut keys = Vec::new();
    for order in &query.order {
        let Expr::OutputRef { index, .. } = order.expression else { return Err(LoweringError::Unsupported) };
        keys.push(SortKey { slot: InputSlot(index.0), descending: order.descending, nulls_first: order.nulls_first });
    }
    if distinct {
        for slot in 0..output.len() {
            if !keys.iter().any(|key| key.slot.0 == slot) {
                keys.push(SortKey { slot: InputSlot(slot), descending: false, nulls_first: true });
            }
        }
    }
    let output = RowLayout::new(output);
    if !keys.is_empty() {
        let distinct_keys = distinct.then(|| keys.clone());
        let input_layout = Arc::new(output.clone());
        root = PhysicalNode::Sort { input: Box::new(root), input_layout: input_layout.clone(), keys };
        if let Some(keys) = distinct_keys {
            root = PhysicalNode::Distinct { input: Box::new(root), input_layout, keys };
        }
    }
    if count != u64::MAX {
        root = PhysicalNode::Limit { input: Box::new(root), count };
    }
    Ok(LoweredQuery {
        plan: PhysicalPlan { root, output }, parameter_types, output_columns: query.projection,
    })
}
