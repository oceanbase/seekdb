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

use executor::plan::PhysicalNode;
use query::Expr;
use sql_types::{ColumnDesc, SqlType};

use super::{target_column, Lowering, LoweringError};

pub(crate) fn generate_set_values<T, I>(
    lowering: &mut Lowering<'_>,
    targets: &[query::TargetEntry<'_>],
    rows: Vec<Expr>,
) -> Result<(PhysicalNode<T, I>, Vec<ColumnDesc>), LoweringError> {
    let output = targets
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
    let rows = rows
        .chunks_exact(output.len())
        .map(|row| {
            row.iter()
                .zip(&output)
                .map(|(cell, target)| {
                    super::check_projection(cell)?;
                    if target.sql_type == SqlType::NULL {
                        lowering.expression(cell)
                    } else {
                        lowering.assignment(cell, target.sql_type.clone())
                    }
                })
                .collect::<Result<_, _>>()
        })
        .collect::<Result<_, _>>()?;
    Ok((PhysicalNode::Values { rows }, output))
}
