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

mod record;
mod alteration;
pub use alteration::visit_altered_rows;
mod heap;
pub use heap::HeapPages;
mod mutations;
mod scan;

pub use mutations::RowWriter;
pub use storage_row::RowKey;
pub use row_format::{row_key, like_trigram, set_missing_value, equality_key, integer_array, not_distinct_key, KeyFormat, KeyOrder, KeyPart, RecordKey, UniqueProbe, RowCall, RowExpression, RowTransform, key, Error, IndexEncoding, IndexTarget, LeafStorage, RowCodec};
pub use scan::{prefix_end, signed_endpoint, packed_column, name_range, range_bitmap, tuple_before, tuple_range, index_backward, LocatorBitmap, scan, scan_bytes, scan_physical, scan_projected, primary_locators, lookup, signed_range, signed_partition, IndexCursor, RowCursor};

/// A statement's read handles for a referenced unique key. Each target can
/// use a different local index and column order.
pub struct ReferenceLookup<R> {
    targets: Vec<(UniqueProbe, R)>,
}

impl<R: storage_row::RowRead> ReferenceLookup<R> {
    pub fn open(
        probes: Vec<(storage_row::WriteTarget, UniqueProbe)>,
        mut read: impl FnMut(storage_row::TabletId) -> error::Result<R>,
    ) -> error::Result<Self> {
        let mut targets = Vec::with_capacity(probes.len());
        for (_, probe) in probes {
            let handle = read(probe.tablet)?;
            targets.push((probe, handle));
        }
        Ok(Self { targets })
    }

    pub fn contains(&self, values: &[values::ScalarValue]) -> Result<bool, Error> {
        for (probe, handle) in &self.targets {
            if probe.contains(handle, values)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
