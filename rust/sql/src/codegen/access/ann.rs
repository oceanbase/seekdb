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

//! Select a compatible vector index for a bound approximate ordering.

use catalog_metadata::AnnIndex;
use binding::bound::{AnnOrder, BoundExpr, OutputColumn, RelationId, BoundColumnRef};
use sql_types::column::ScalarType;
use sql_types::IntegerType;

use crate::logical_plan::Unsupported;
use super::AccessStrategy;

pub(crate) fn ann_search<I>(
    order: AnnOrder, projection: &[OutputColumn<'_>], relation: RelationId,
    indexes: impl IntoIterator<Item = AnnIndex>,
) -> Result<AccessStrategy<I>, Unsupported> {
    let [OutputColumn { expression: BoundExpr::Column(BoundColumnRef::Column(output)), .. }] =
        projection else { return Err(Unsupported) };
    if output.generated || output.relation != relation
        || !matches!(output.column_type.scalar, ScalarType::Integer(IntegerType::Signed(_))) {
        return Err(Unsupported);
    }
    let output = output.catalog_id().ok_or(Unsupported)?.0;
    if order.column.relation != relation {
        return Err(Unsupported);
    }
    let indexed_column = order.column.catalog_id().ok_or(Unsupported)?;
    let index = indexes.into_iter()
        .filter(|index| index.column == indexed_column.0 && usize::from(index.dimension) == order.vector.len())
        .min_by_key(|index| index.id)
        .ok_or(Unsupported)?;
    Ok(AccessStrategy::Ann { index, order, output })
}
