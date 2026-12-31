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

use physical_plan::OperatorKind;
use std::sync::Arc;

use physical_plan::{Operator, PhysicalPlan, Projection, SortKey};
use query::Expr;
use physical_expr::{InputSlot, PhysicalExpr};
use values::ScalarValue;
use sql_types::{ColumnDesc, Oid, RowLayout, SqlType};

use super::{PlannedBlock, PhysicalExprBuilder, PlanBuildError, ProjectionSpec, target_column};

pub(crate) fn build_set_values<T, I>(
    query: ProjectionSpec<'_>,
    rows: Vec<Expr>,
    limit: crate::RowLimit,
) -> Result<PlannedBlock<'_, T, I>, PlanBuildError> {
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
        return Err(PlanBuildError::Unsupported);
    }
    let mut bindings = PhysicalExprBuilder::new(&[]);
    let rows = rows.chunks_exact(output.len()).map(|row| {
        row.iter().zip(&output).map(|(cell, target)| {
            super::check_projection(cell)?;
            if target.sql_type == SqlType::NULL {
                bindings.expression(cell)
            } else {
                bindings.assignment(cell, target.sql_type.clone())
            }
        }).collect::<Result<_, _>>().map(physical_expr::ExpressionGroup::values)
    }).collect::<Result<_, _>>()?;
    finish_set(query, Operator::draft(OperatorKind::Values { rows }), output, limit, bindings.parameter_types())
}

// Place all right rows before left rows within each key. The grouping
// operator consumes their count and removes the private source flag.
pub(crate) fn set_groups<T, I>(
    branches: Vec<Operator<T, I>>,
    output: &[ColumnDesc],
    operator: sql_types::query::SetOperator,
    hashed: bool,
) -> Result<Operator<T, I>, PlanBuildError> {
    if branches.len() != 2 {
        return Err(PlanBuildError::Unsupported);
    }
    use sql_types::query::SetOperator;
    // Hash intersection builds on the first (smaller) input. EXCEPT must
    // always probe with rows from its SQL left side. Sorted groups consume
    // the false tag first for each key regardless of branch order.
    let build_first = hashed && matches!(operator, SetOperator::Intersect | SetOperator::IntersectAll);
    let flag = Oid::BOOL.sql_type();
    let mut layout = output.to_vec();
    layout.push(ColumnDesc::new(flag.clone(), false));
    let mut children = Vec::with_capacity(branches.len());
    for (index, branch) in branches.into_iter().enumerate() {
        let mut fields = output.iter().enumerate()
            .map(|(i, column)| PhysicalExpr::input(InputSlot(i), column.sql_type.clone()))
            .collect::<Vec<_>>();
        fields.push(PhysicalExpr::constant(ScalarValue::boolean((index == 0) != build_first), flag.clone()));
        children.push(Operator::draft(OperatorKind::Projection {
            input: Box::new(branch),
            expressions: Projection::bind(fields, &layout, 0)?,
        }));
    }
    let keys: Vec<_> = (0..layout.len()).map(|i| SortKey {
        comparison: sql_types::query::SortComparison::Default,
        slot: InputSlot(i), descending: false, nulls_first: false,
    }).collect();
    let distinct = keys[..output.len()].to_vec();
    let input_layout = Arc::new(RowLayout::new(layout));
    let input = if hashed {
        if !build_first {
            children.reverse();
        }
        Operator::draft(OperatorKind::Append { children })
    } else {
        Operator::draft(OperatorKind::MergeAppend {
            children: Box::new(children.try_into().map_err(|_| PlanBuildError::Unsupported)?),
            input_layout: input_layout.clone(), keys,
        })
    };
    Ok(Operator::draft(OperatorKind::SetOp {
        input: Box::new(input), input_layout, keys: distinct, operator, hashed,
    }))
}

pub(crate) fn project_set_output<T, I>(
    spec: &ProjectionSpec<'_>, input: Operator<T, I>, output: &[ColumnDesc],
) -> Result<Operator<T, I>, PlanBuildError> {
    let mut bindings = PhysicalExprBuilder::set_output(output.len());
    let expressions = spec.projection.iter().map(|item| bindings.expression(&item.expression))
        .collect::<Result<_, _>>()?;
    let expressions = super::share_projection(expressions, output)?;
    Ok(Operator::draft(OperatorKind::Projection { input: Box::new(input), expressions }))
}

/// Keep one complete comparison sequence for branch scans, merging and
/// adjacent duplicate removal. SQL ordering takes precedence over tie keys.
pub(crate) fn set_order(query: &ProjectionSpec<'_>, width: usize) -> Result<Vec<SortKey>, PlanBuildError> {
    let mut keys = Vec::new();
    for order in &query.order {
        let Expr::OutputRef { index, .. } = order.expression else { return Err(PlanBuildError::Unsupported) };
        keys.push(SortKey { comparison: order.comparison, slot: InputSlot(index.0), descending: order.descending, nulls_first: order.nulls_first });
    }
    if query.distinct {
        for slot in 0..width {
            if !keys.iter().any(|key| key.slot.0 == slot) {
                keys.push(SortKey { comparison: sql_types::query::SortComparison::Default, slot: InputSlot(slot), descending: false, nulls_first: false });
            }
        }
    }
    Ok(keys)
}

pub(crate) fn finish_set<T, I>(
    query: ProjectionSpec<'_>,
    mut root: Operator<T, I>,
    output: Vec<ColumnDesc>,
    limit: crate::RowLimit,
    parameter_types: std::collections::BTreeMap<usize, sql_types::SqlType>,
) -> Result<PlannedBlock<'_, T, I>, PlanBuildError> {
    let distinct = query.distinct;
    let keys = set_order(&query, output.len())?;
    let hash = distinct && query.hash_distinct && !output.is_empty()
        && output.iter().all(|c| physical_plan::hashable_group_column(&c.sql_type)
            || query.hash_record && c.sql_type.is_composite());
    let output = RowLayout::new(output);
    if hash {
        let order = keys[..query.order.len()].to_vec();
        let expressions = (0..output.len()).map(|i| physical_plan::AggregateExpr::GroupKey(InputSlot(i))).collect();
        let sets = if query.hash_record { Vec::new() } else {
            vec![physical_plan::GroupingSet { key_count: keys.len(), order: keys.clone() }]
        };
        root = Operator::draft(OperatorKind::Aggregate { hashed: query.hash_record,
            input: Box::new(root), input_layout: Arc::new(output.clone()), keys, sets, expressions,
        });
        if !order.is_empty() {
            root = Operator::draft(OperatorKind::Sort {
                input: Box::new(root), input_layout: Arc::new(output.clone()), keys: order, presorted: 0, window_order: false,
            });
        }
    } else if distinct && keys.is_empty() {
        // All zero-column tuples are peers, even without an input sort.
        root = Operator::draft(OperatorKind::Distinct { input: Box::new(root), input_layout: Arc::new(output.clone()), keys });
    } else if !keys.is_empty() {
        let distinct_keys = distinct.then(|| keys.clone());
        let input_layout = Arc::new(output.clone());
        if !matches!(&root, Operator { kind: OperatorKind::MergeAppend { keys: order, .. }, .. } if super::matching_order(order, &keys) == keys.len()) {
            root = Operator::draft(OperatorKind::Sort { presorted: 0, window_order: false, input: Box::new(root), input_layout: input_layout.clone(), keys });
        }
        if let Some(keys) = distinct_keys {
            root = Operator::draft(OperatorKind::Distinct { input: Box::new(root), input_layout, keys });
        }
    }
    root = super::apply_limit(root, limit);
    Ok(PlannedBlock {
        hidden_order: None,
        plan: PhysicalPlan { root, output }, parameter_types, output_columns: query.projection,
    })
}
