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

//! Physical projections for inserting one catalog row and its ordinary local indexes.
//! Column IDs and index membership come from the same published catalog.

use crate::{Error, Result};
use std::collections::{HashMap, HashSet};

pub struct IndexColumns<'a> {
    pub table: u64,
    pub ordinary_local: bool,
    pub columns: &'a [u64],
}

pub struct RowProjection {
    pub table: u64,
    pub slots: Vec<usize>,
}

/// Bind every target before the caller makes the first write. A projection
/// indexes the already encoded data row, including its primary key columns.
pub fn insert_projections<'a>(
    table: u64,
    columns: &[u64],
    indexes: impl IntoIterator<Item = IndexColumns<'a>>,
) -> Result<Vec<RowProjection>> {
    let source: HashMap<_, _> = columns.iter().copied().zip(0..).collect();
    if table == 0 || columns.is_empty() || source.len() != columns.len() {
        return Err(Error::InvalidData);
    }
    let mut targets = HashSet::from([table]);
    let mut writes = vec![RowProjection {
        table,
        slots: (0..columns.len()).collect(),
    }];
    for index in indexes {
        if !index.ordinary_local {
            return Err(Error::Unsupported);
        }
        if index.table == 0 || !targets.insert(index.table) || index.columns.is_empty() {
            return Err(Error::InvalidData);
        }
        let mut slots = Vec::with_capacity(index.columns.len());
        for column in index.columns {
            let slot = *source.get(column).ok_or(Error::InvalidData)?;
            if slots.contains(&slot) {
                return Err(Error::InvalidData);
            }
            slots.push(slot);
        }
        writes.push(RowProjection {
            table: index.table,
            slots,
        });
    }
    Ok(writes)
}
