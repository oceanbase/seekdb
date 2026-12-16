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

use super::{Error, LeafStorage, RowWriter};
use row_data::Value;

impl<W: storage_row::StatementWrite> RowWriter<W> {
    pub fn project_records(
        &self,
        table: &LeafStorage,
        read: &impl storage_row::RowRead,
        paths: &row_data::record::RecordPaths,
        width: usize,
        projection: &[Option<usize>],
    ) -> Result<(), Error> {
        let slots: Vec<_> = table
            .codec
            .columns()
            .iter()
            .enumerate()
            .filter_map(|(i, c)| Some((i, c.id, paths.get(&c.logical_type?.oid)?)))
            .collect();
        if slots.is_empty() {
            return Err(Error::InvalidRow);
        }
        let assigned: Vec<_> = slots.iter().map(|(_, id, _)| *id).collect();
        let mut rows = crate::scan(&table.codec, read, None, None)?;
        while let Some(row) = rows.advance()? {
            let before = row.values();
            let mut after = before.to_vec();
            for &(slot, _, paths) in &slots {
                match &mut after[slot] {
                    Value::Null => continue,
                    Value::Text(bytes, _) => {
                        for path in paths {
                            *bytes =
                                row_data::record::project_nested(bytes, path, width, projection)
                                    .map_err(|_| Error::InvalidRow)?
                                    .into();
                        }
                    }
                    _ => return Err(Error::InvalidRow),
                }
            }
            if before != after {
                self.update(table, before, &after, &assigned)?;
            }
        }
        Ok(())
    }
}
