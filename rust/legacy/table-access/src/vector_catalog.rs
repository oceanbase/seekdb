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

use crate::catalog::{baseline_schema_version, committed_schema_version, visit_schema_revisions};
use crate::catalog_publication::FORMAL_SCHEMA_STEP;
use crate::ffi::{
    decode_vector_storage_mode, ChangeStreamCatalog, ChangeStreamCatalogState, VectorAuxColumn,
    VectorAuxLayout, VectorBaseColumn,
    VectorBaseProjection, VectorIndexColumn, VectorIndexFamily,
};
use crate::{checked, read_transaction, CatalogTable, Error, ProjectedRow, Result};
use std::pin::Pin;

const SCHEMA_EAGAIN: Error = Error::Engine(-5627);
const USER_INDEX: i64 = 5;

/// Build the tuple order expected by the vector index worker from one catalog snapshot.
pub(crate) fn base_projection(
    index_type: i64,
    base: &[VectorBaseColumn<'_>],
    index: &[VectorIndexColumn],
    rowkey: &[u64],
    need_vid: bool,
    extra_info: bool,
) -> Result<VectorBaseProjection> {
    if !matches!(index_type, 25..=38 | 40..=42) {
        return Err(Error::Unexpected);
    }
    let base_by_id: std::collections::BTreeMap<_, _> =
        base.iter().map(|column| (column.id, column)).collect();
    let mut vector = None;
    for column in index {
        if column.vector_source || (matches!(index_type, 32 | 36) && vector.is_none()) {
            let source = base_by_id.get(&column.id).ok_or(Error::Unexpected)?;
            for &dependency in source.dependencies {
                if !base_by_id.contains_key(&dependency) || vector.replace(dependency).is_some() {
                    return Err(Error::Unexpected);
                }
            }
        }
    }
    let mut columns = vec![vector.ok_or(Error::Unexpected)?];
    let mut extra_count = 0;
    if !need_vid {
        if extra_info {
            return Err(Error::Unexpected);
        }
        columns.extend_from_slice(rowkey);
    } else if extra_info {
        if !matches!(index_type, 25 | 41) {
            return Err(Error::Unexpected);
        }
        let mut partition = Vec::new();
        for column in index.iter().filter_map(|column| base_by_id.get(&column.id)) {
            if column.rowkey {
                columns.push(column.id);
            } else if column.partition_key {
                partition.push(column.id);
            }
        }
        if columns.len() > 1 && !partition.is_empty() {
            columns.extend(partition);
            columns[1..].sort_unstable();
        }
        extra_count = columns.len() - 1;
    }
    Ok(VectorBaseProjection { columns, extra_count })
}

/// Project the tuple consumed by the vector worker. Input order comes from
/// the auxiliary schema, except that mapping tables use the base rowkey.
pub(crate) fn aux_projection(
    layout: VectorAuxLayout,
    columns: &[VectorAuxColumn],
    rowkey: &[u64],
    need_all: bool,
    need_vid: bool,
    row_scn: u64,
) -> Result<Vec<u64>> {
    if matches!(layout, VectorAuxLayout::RowkeyVid | VectorAuxLayout::VidRowkey) {
        let mut vid = 0;
        for column in columns {
            if column.id == 0 {
                return Err(Error::Unexpected);
            }
            if column.vid {
                vid = column.id;
                break;
            }
        }
        // A missing VID is represented by zero for physical descriptor validation.
        let mut projection = Vec::with_capacity(rowkey.len() + 1);
        if layout == VectorAuxLayout::VidRowkey {
            projection.push(vid);
        }
        projection.extend_from_slice(rowkey);
        if layout == VectorAuxLayout::RowkeyVid {
            projection.push(vid);
        }
        return Ok(projection);
    }

    if (layout == VectorAuxLayout::Delta && columns.len() < 3)
        || (layout == VectorAuxLayout::Bitmap && columns.len() < 4)
    {
        return Err(Error::Unexpected);
    }

    let (mut vid, mut operation, mut vector, mut chunk, mut scn) = (0, 0, 0, 0, 0);
    let (mut snapshot_key, mut snapshot_data) = (0, 0);
    let mut extra = Vec::new();
    for column in columns {
        if column.id == 0 {
            return Err(Error::Unexpected);
        }
        if layout == VectorAuxLayout::Snapshot {
            if column.snapshot_key {
                snapshot_key = column.id;
            } else if column.snapshot_data {
                snapshot_data = column.id;
            }
        } else if layout == VectorAuxLayout::Bitmap && column.scn {
            scn = column.id;
        } else if column.vid || column.hidden_pk {
            if vid != 0 {
                return Err(Error::Unexpected);
            }
            vid = column.id;
        } else if matches!(layout, VectorAuxLayout::Delta | VectorAuxLayout::Bitmap) && column.operation {
            operation = column.id;
        } else if column.vector {
            vector = column.id;
        } else if layout == VectorAuxLayout::Delta && column.chunk {
            chunk = column.id;
        } else {
            extra.push(column.id);
        }
    }
    let mut projection = match layout {
        VectorAuxLayout::Snapshot if snapshot_key != 0 && snapshot_data != 0 => vec![snapshot_key, snapshot_data],
        VectorAuxLayout::Bitmap if scn != 0 && vid != 0 && operation != 0 && vector != 0 => {
            vec![scn, vid, operation, vector]
        }
        VectorAuxLayout::Delta if vid != 0 && operation != 0 && (vector != 0 || chunk != 0) => {
            let mut projection = vec![vid, operation];
            projection.extend([vector, chunk, row_scn].into_iter().filter(|id| *id != 0));
            projection
        }
        VectorAuxLayout::Embedded if vid != 0 && vector != 0 => {
            let mut projection = Vec::new();
            if need_all && need_vid {
                projection.extend_from_slice(rowkey);
            }
            projection.push(vid);
            if !need_vid {
                projection.extend(extra);
            }
            projection.push(vector);
            return Ok(projection);
        }
        _ => return Err(Error::Unexpected),
    };
    if need_all && matches!(layout, VectorAuxLayout::Delta | VectorAuxLayout::Bitmap) {
        projection.extend(extra);
    }
    Ok(projection)
}

struct VectorIndex {
    id: u64,
    base_table: u64,
    family: VectorIndexFamily,
    parameters: Vec<u8>,
}

// Persisted index types from ObIndexType. Sparse indexes can share the
// rowkey/document mapping tables that full-text indexes also use.
fn vector_family(kind: i64) -> Option<VectorIndexFamily> {
    match kind {
        23..=27 | 41..=42 => Some(VectorIndexFamily::Hnsw),
        28..=38 => Some(VectorIndexFamily::Ivf),
        11 | 12 | 15 | 18 | 40 => Some(VectorIndexFamily::Spiv),
        _ => None,
    }
}

fn visit_vector_indexes(
    version: i64,
    extra_fields: &[&str],
    mut visit: impl FnMut(u64, VectorIndexFamily, ProjectedRow<'_>) -> Result<()>,
) -> Result<()> {
    if version <= 0 {
        return Err(SCHEMA_EAGAIN);
    }

    let mut fields = vec![
        "table_id", "schema_version", "is_deleted", "table_type", "index_type", "data_table_id",
    ];
    fields.extend_from_slice(extra_fields);
    read_transaction(|statement| {
        if version < baseline_schema_version(statement)?
            || version > committed_schema_version(statement)?
        {
            return Err(SCHEMA_EAGAIN);
        }
        visit_schema_revisions(
            statement,
            CatalogTable::TableHistory,
            &fields,
            version,
            None,
            |id, _, row, deleted, newest| {
                if newest && !deleted && row.integer(3)? == Some(USER_INDEX) {
                    if let Some(family) = vector_family(row.integer(4)?.ok_or(Error::NullValue)?) {
                        visit(id, family, row)?;
                    }
                }
                Ok(())
            },
        )
    })
}

pub(crate) fn read_async_presence(version: i64) -> Result<bool> {
    if version % FORMAL_SCHEMA_STEP != 0 {
        return Err(SCHEMA_EAGAIN);
    }
    let mut indexes = Vec::new();
    visit_vector_indexes(version, &["index_params"], |id, family, row| {
        let parameters = row.bytes(6)?.unwrap_or_default();
        if !parameters.is_empty() {
            indexes.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
            indexes.push(VectorIndex {
                id,
                base_table: row.integer(5)?.ok_or(Error::NullValue)? as u64,
                family,
                parameters: crate::read::copy_text(parameters)?,
            });
        }
        Ok(())
    })?;

    // Stop at the first asynchronous index in catalog order, retaining
    // the diagnostic from an earlier malformed storage parameter.
    indexes.sort_unstable_by_key(|index| (index.base_table, index.id));
    for index in indexes {
        let mut asynchronous = false;
        checked(decode_vector_storage_mode(index.family, &index.parameters, &mut asynchronous))?;
        if asynchronous {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Indexes available at one explicit, refreshed catalog version.
#[derive(Default)]
pub(crate) struct VectorIndexInventory {
    version: Option<i64>,
    ids: Vec<u64>,
    has_ivf: bool,
}

impl VectorIndexInventory {
    pub(crate) fn refresh(&mut self, version: i64) -> Result<()> {
        if self.version == Some(version) {
            return Ok(());
        }
        let mut keys = Vec::new();
        let mut has_ivf = false;
        visit_vector_indexes(version, &[], |id, family, row| {
            keys.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
            let base_table = row.integer(5)?.ok_or(Error::NullValue)? as u64;
            keys.push((base_table, id));
            has_ivf |= family == VectorIndexFamily::Ivf;
            Ok(())
        })?;
        keys.sort_unstable();
        let mut ids = Vec::new();
        ids.try_reserve(keys.len()).map_err(|_| Error::OutOfMemory)?;
        ids.extend(keys.into_iter().map(|(_, id)| id));
        *self = Self { version: Some(version), ids, has_ivf };
        Ok(())
    }

    pub(crate) fn ids(&self) -> &[u64] {
        &self.ids
    }

    pub(crate) fn has_ivf(&self) -> bool {
        self.has_ivf
    }
}

pub(crate) fn refresh_consumer(
    mut storage: Pin<&mut ChangeStreamCatalog>,
    iter_ready: &mut bool,
) -> Result<()> {
    let mut version = 0;
    checked(storage.runtime_version(&mut version)).inspect_err(|error| {
        storage.as_mut().publish_error(error.code());
    })?;
    let mut state = ChangeStreamCatalogState { ready_version: 0, error: 0, idle: false };
    checked(storage.current_state(&mut state))?;
    if state.ready_version == version && state.error == 0 {
        return Ok(());
    }

    let asynchronous = read_async_presence(version).inspect_err(|error| {
        storage.as_mut().publish_error(error.code());
    })?;
    if !asynchronous {
        *iter_ready = false;
        checked(storage.drain_idle(version))?;
    } else {
        checked(storage.as_mut().prepare_active(version)).inspect_err(|error| {
            storage.as_mut().publish_error(error.code());
        })?;
        if state.idle {
            *iter_ready = false;
            storage.activate(version);
        } else if *iter_ready {
            storage.publish_active(version);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aux_projections_preserve_the_worker_tuple_contract() {
        let columns = [
            VectorAuxColumn { id: 1, vector: true, ..Default::default() },
            VectorAuxColumn { id: 2, snapshot_data: true, ..Default::default() },
            VectorAuxColumn { id: 3, vid: true, ..Default::default() },
            VectorAuxColumn { id: 4, operation: true, ..Default::default() },
            VectorAuxColumn { id: 5, snapshot_key: true, ..Default::default() },
            VectorAuxColumn { id: 6, scn: true, ..Default::default() },
            VectorAuxColumn { id: 7, chunk: true, ..Default::default() },
        ];
        let keys = [11, 10];
        let project = |layout, all, vid, scn| {
            aux_projection(layout, &columns, &keys, all, vid, scn).unwrap()
        };
        assert_eq!(project(VectorAuxLayout::Delta, true, true, 9), [3, 4, 1, 7, 9, 2, 5, 6]);
        assert_eq!(project(VectorAuxLayout::Delta, false, true, 0), [3, 4, 1, 7]);
        assert_eq!(project(VectorAuxLayout::Bitmap, true, true, 0), [6, 3, 4, 1, 2, 5, 7]);
        assert_eq!(project(VectorAuxLayout::Snapshot, true, true, 0), [5, 2]);
        assert_eq!(project(VectorAuxLayout::RowkeyVid, false, true, 0), [11, 10, 3]);
        assert_eq!(project(VectorAuxLayout::VidRowkey, false, true, 0), [3, 11, 10]);
        assert_eq!(project(VectorAuxLayout::Embedded, true, true, 0), [11, 10, 3, 1]);
        assert_eq!(project(VectorAuxLayout::Embedded, false, true, 0), [3, 1]);
        assert_eq!(project(VectorAuxLayout::Embedded, false, false, 0), [3, 2, 4, 5, 6, 7, 1]);
        assert!(aux_projection(VectorAuxLayout::Bitmap, &columns[..5], &[], true, true, 0).is_err());

        let duplicate_vid = [
            VectorAuxColumn { id: 2, hidden_pk: true, ..Default::default() },
            VectorAuxColumn { id: 3, vid: true, ..Default::default() },
            VectorAuxColumn { id: 4, operation: true, ..Default::default() },
            VectorAuxColumn { id: 7, chunk: true, ..Default::default() },
        ];
        assert!(aux_projection(VectorAuxLayout::Delta, &duplicate_vid, &[], false, true, 0).is_err());
        assert_eq!(aux_projection(VectorAuxLayout::Delta, &duplicate_vid[1..], &[], false, true, 0).unwrap(), [3, 4, 7]);
    }

    #[test]
    fn base_projection_preserves_vector_position_and_key_order() {
        let column = |id, rowkey, partition_key, dependencies| VectorBaseColumn {
            id, rowkey, partition_key, dependencies,
        };
        let base = [
            column(8, true, false, &[][..]),
            column(5, true, false, &[][..]),
            column(3, false, true, &[][..]),
            column(20, false, false, &[][..]),
            column(21, false, false, &[20][..]),
        ];
        let index = [21, 8, 3, 5].map(|id| VectorIndexColumn { id, vector_source: id == 21 });
        let scan = base_projection(25, &base, &index, &[8, 5], false, false).unwrap();
        assert_eq!(scan.columns, [20, 8, 5]);
        let scan = base_projection(25, &base, &index, &[], true, true).unwrap();
        assert_eq!(scan.columns, [20, 3, 5, 8]);
        assert_eq!(scan.extra_count, 3);
        assert!(base_projection(25, &base, &index, &[], false, true).is_err());
        assert!(base_projection(25, &base[..4], &index, &[], true, false).is_err());
    }

    #[test]
    fn classifies_vector_and_shared_document_index_types() {
        for kind in [23, 26, 27, 41, 42] {
            assert!(vector_family(kind) == Some(VectorIndexFamily::Hnsw));
        }
        for kind in 28..=38 {
            assert!(vector_family(kind) == Some(VectorIndexFamily::Ivf));
        }
        for kind in [11, 12, 15, 18, 40] {
            assert!(vector_family(kind) == Some(VectorIndexFamily::Spiv));
        }
        for kind in [0, 1, 13, 14, 17, 19, 20, 21, 22, 39, 43] {
            assert!(vector_family(kind).is_none());
        }
    }
}
