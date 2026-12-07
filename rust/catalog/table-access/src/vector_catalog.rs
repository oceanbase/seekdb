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
    decode_vector_storage_mode, ChangeStreamCatalog, ChangeStreamCatalogState, VectorIndexFamily,
};
use crate::{checked, read_transaction, CatalogTable, Error, Result};
use std::pin::Pin;

const SCHEMA_EAGAIN: Error = Error::Engine(-5627);
const USER_INDEX: i64 = 5;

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

pub(crate) fn read_async_presence(version: i64) -> Result<bool> {
    if version <= 0 || version % FORMAL_SCHEMA_STEP != 0 {
        return Err(SCHEMA_EAGAIN);
    }

    let mut indexes = read_transaction(|statement| {
        if version < baseline_schema_version(statement)?
            || version > committed_schema_version(statement)?
        {
            return Err(SCHEMA_EAGAIN);
        }
        let mut indexes = Vec::new();
        visit_schema_revisions(
            statement,
            CatalogTable::TableHistory,
            &[
                "table_id",
                "schema_version",
                "is_deleted",
                "table_type",
                "index_type",
                "data_table_id",
                "index_params",
            ],
            version,
            None,
            |id, _, row, deleted, newest| {
                if newest && !deleted && row.integer(3)? == Some(USER_INDEX) {
                    if let Some(family) = vector_family(row.integer(4)?.ok_or(Error::NullValue)?) {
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
                    }
                }
                Ok(())
            },
        )?;
        Ok(indexes)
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
    } else if state.idle {
        *iter_ready = false;
        storage.activate(version);
    } else if *iter_ready {
        storage.publish_active(version);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
