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

//! Translate the executor's actual tuple layout into the planner's memory budget.
use catalog_types::{Column, ColumnVisibility};
use optimizer::physical_planner::cost;
pub(super) use optimizer::physical_planner::cost::{cheap_rescan, heap_pages, index_pages_cost};

pub(super) fn prefer_covering(rows: f32, payload: i64, columns: &[Column], keys: &[u64]) -> bool {
    let width = |c: &Column| i64::from(c.column_type.sql_type.oid().len_bytes());
    let mut key_bytes = 0;
    for key in keys {
        let Some(column) = columns.iter().find(|c| c.id == *key) else {
            return false;
        };
        if width(column) <= 0 {
            // No estimate for the variable-length part of this index.
            return false;
        }
        key_bytes += width(column);
    }
    let fixed: i64 = columns
        .iter()
        .filter(|c| c.visibility != ColumnVisibility::Hidden)
        .map(|c| width(c).max(0))
        .sum();
    cost::prefer_covering(rows, payload.max(fixed), key_bytes)
}
