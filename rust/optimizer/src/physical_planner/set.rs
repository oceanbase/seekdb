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

//! INTERSECT can build on either input, including for bag intersection.
//! Only the children move. The parent keeps the original names and types.
use crate::{LogicalOperator, Statistics};
use crate::SetBranchExecution;
use query::{ColumnRef, Expr};
use sql_types::query::SetOperator;

// For a plain column, ANALYZE gives a group estimate directly. Do not
// extrapolate through predicates, sampling or row-count restrictions.
fn projected_groups<C: Statistics>(
    catalog: &C,
    input: &LogicalOperator<'_>,
) -> Result<Option<f32>, C::Error> {
    use LogicalOperator::*;
    let projection = match input {
        Distinct { input, .. } => input.as_ref(),
        input => input,
    };
    let Project { columns, input, .. } = projection else {
        return Ok(None);
    };
    let Scan {
        table, lock: None, ..
    } = input.as_ref()
    else {
        return Ok(None);
    };
    let [target] = columns.as_slice() else {
        return Ok(None);
    };
    let Expr::Column(ColumnRef::Column(var)) = &target.expression else {
        return Ok(None);
    };
    let Some(column) = var.catalog_id() else {
        return Ok(None);
    };
    if table.sampling.is_some()
        || table.partitions.is_some()
        || table.snapshot.is_some()
        || !var.column_type.sql_type.is_signed_integer()
    {
        return Ok(None);
    }
    catalog.estimated_groups(table, column.0)
}

pub(crate) fn select<C: Statistics>(
    catalog: &C,
    node: &mut LogicalOperator<'_>,
) -> Result<(), C::Error> {
    use SetBranchExecution::Read;
    let LogicalOperator::Set {
        operator: SetOperator::Intersect | SetOperator::IntersectAll,
        branches,
        ..
    } = node
    else {
        return Ok(());
    };
    let [(left, Read), (right, Read)] = branches.as_slice() else {
        return Ok(());
    };
    let estimates = (
        projected_groups(catalog, left)?,
        projected_groups(catalog, right)?,
    );
    if matches!(estimates, (Some(left), Some(right)) if left > right) {
        branches.swap(0, 1);
    }
    Ok(())
}
