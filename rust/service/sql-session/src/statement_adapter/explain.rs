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

//! Describe the planned access and operators without opening a statement.

use sql_engine::ExplainFormat;

use crate::native_bridge::ffi::{NativeColumnType, NativePointColumn, NativeTextCell, NativeTextColumn, NativeTextResult, NativeTextRow};
use super::StatementError;
use super::select::Plan;

pub(crate) fn explain(plan: &Plan, format: ExplainFormat, out: &mut NativeTextResult) -> Result<(), StatementError> {
    if format == ExplainFormat::Extended {
        let description = plan.explain_extended(|table| table.names().1, |index| &index.fact.name);
        let bytes = description.into_bytes();
        let size = u32::try_from(bytes.len()).map_err(|_| StatementError::Unsupported)?;
        out.columns.push(column(b"plan", size, false));
        out.rows.push(NativeTextRow { cells: vec![NativeTextCell { is_null: false, bytes }] });
        return Ok(());
    }
    let sql_engine::SelectExplanation { table, access, key } = plan.explain(|index| &index.fact.name)
        .ok_or(StatementError::Unsupported)?;
    out.columns.extend([column(b"access", 256, false), column(b"table", 256, false), column(b"key", 256, true)]);
    out.rows.push(NativeTextRow { cells: [Some(access), Some(table.names().1), key].into_iter().map(|value| {
        NativeTextCell { is_null: value.is_none(), bytes: value.unwrap_or_default().to_vec() }
    }).collect() });
    Ok(())
}

fn column(name: &[u8], size: u32, nullable: bool) -> NativeTextColumn {
    NativeTextColumn {
        kind: NativeColumnType::Utf8mb4GeneralCi, is_unsigned: false, is_binary: false, is_primary_key: false, collation: 0, decimals: 0,
        field: NativePointColumn {
            database: Vec::new(), table: Vec::new(), original_table: Vec::new(),
            name: name.to_vec(), original_name: Vec::new(), size, nullable,
        },
    }
}
