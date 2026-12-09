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

//! Native EXPLAIN renders a physical access description without opening a statement.

use crate::native_bridge::ffi::{NativeColumnType, NativePointColumn, NativeTextCell, NativeTextColumn, NativeTextResult, NativeTextRow};
use super::StatementError;
use super::select::Plan;

pub(crate) fn explain(plan: Plan, out: &mut NativeTextResult) -> Result<(), StatementError> {
        let sql_engine::SelectExplanation { table, access, key } = plan.explain(|index| &index.fact.name)
            .ok_or(StatementError::Unsupported)?;
        let (_, table) = table.names();
        for name in [b"access".as_slice(), b"table", b"key"] {
            out.columns.push(NativeTextColumn {
                kind: NativeColumnType::Utf8mb4GeneralCi, is_unsigned: false, collation: 0, decimals: 0,
                field: NativePointColumn {
                    database: Vec::new(), table: Vec::new(), original_table: Vec::new(),
                    name: name.to_vec(), original_name: Vec::new(), size: 256, nullable: name == b"key",
                },
            });
        }
        out.rows.push(NativeTextRow { cells: [Some(access), Some(table), key].into_iter().map(|value| {
            NativeTextCell { is_null: value.is_none(), bytes: value.unwrap_or_default().to_vec() }
        }).collect() });
        Ok(())
    }
