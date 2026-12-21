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
    limit: optimizer::RowLimit,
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
    finish_set(query, PhysicalNode::Values { rows }, output, limit, lowering.parameter_types())
}

pub(crate) fn combine_branches<T, I>(
    operator: sql_types::query::SetOperator,
    children: Vec<PhysicalNode<T, I>>,
    output: &[ColumnDesc],
) -> Result<PhysicalNode<T, I>, LoweringError> {
    use sql_types::query::SetOperator;
    let intersect = match operator {
        SetOperator::Union | SetOperator::UnionAll => return Ok(PhysicalNode::Append { children }),
        SetOperator::Intersect => true,
        SetOperator::Except => false,
        SetOperator::None => return Err(LoweringError::Unsupported),
    };
    let [left, right] = children.try_into().map_err(|_| LoweringError::Unsupported)?;
    let layout = Arc::new(RowLayout::new(output.to_vec()));
    let keys: Vec<_> = (0..output.len()).map(|slot| SortKey {
        slot: InputSlot(slot), descending: false, nulls_first: true,
    }).collect();
    let sorted = |input| Box::new(PhysicalNode::Sort {
        input: Box::new(input), input_layout: layout.clone(), keys: keys.clone(),
    });
    let left = Box::new(PhysicalNode::Distinct {
        input: sorted(left), input_layout: layout.clone(), keys: keys.clone(),
    });
    Ok(PhysicalNode::MergeSet { left, right: sorted(right), layout, intersect })
}

pub(crate) fn finish_set<T, I>(
    query: ProjectionSpec<'_>,
    mut root: PhysicalNode<T, I>,
    output: Vec<ColumnDesc>,
    limit: optimizer::RowLimit,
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
    root = super::apply_limit(root, limit);
    Ok(LoweredQuery {
        plan: PhysicalPlan { root, output }, parameter_types, output_columns: query.projection,
    })
}
