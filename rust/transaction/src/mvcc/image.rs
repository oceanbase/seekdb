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

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use super::RowData;
use crate::column_row::{Fields, ProjectedRow, valid_update, visit_update};

const NO_CHANGES: &[u8] = &[0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0];

/// All versions referencing a base or a column share its allocation charge.
pub(crate) enum ResidentImage {
    Flat(RowData<Arc<[u8]>>),
    Base(Arc<Base>),
    Patch(Box<Patch>),
}

pub(crate) struct Base {
    bytes: Arc<[u8]>,
    retained: Arc<AtomicUsize>,
}

impl Base {
    fn new(bytes: Arc<[u8]>, retained: &Arc<AtomicUsize>, already_charged: bool) -> Arc<Self> {
        retained.fetch_add(
            size_of::<Base>() + if already_charged { 0 } else { bytes.len() },
            Ordering::Relaxed,
        );
        Arc::new(Self {
            bytes,
            retained: Arc::clone(retained),
        })
    }
}

impl Drop for Base {
    fn drop(&mut self) {
        self.retained
            .fetch_sub(size_of::<Self>() + self.bytes.len(), Ordering::Relaxed);
    }
}

struct Column {
    id: u32,
    field: Box<[u8]>,
    retained: Arc<AtomicUsize>,
}

impl Column {
    fn new(id: u32, field: &[u8], retained: &Arc<AtomicUsize>) -> Arc<Self> {
        retained.fetch_add(size_of::<Column>() + field.len(), Ordering::Relaxed);
        Arc::new(Self {
            id,
            field: Box::from(field),
            retained: Arc::clone(retained),
        })
    }
}

impl Drop for Column {
    fn drop(&mut self) {
        self.retained
            .fetch_sub(size_of::<Self>() + self.field.len(), Ordering::Relaxed);
    }
}

/// Overrides are relative to one complete base. An unchanged override is also
/// shared, even if it was introduced by an update several versions ago.
pub(crate) struct Patch {
    base: Arc<Base>,
    changes: Box<[Arc<Column>]>,
    materialized_bytes: usize,
}

impl Drop for Patch {
    fn drop(&mut self) {
        self.base.retained.fetch_sub(
            size_of::<Self>() + size_of_val(&*self.changes),
            Ordering::Relaxed,
        );
    }
}

impl Patch {
    fn materialize(&self, projection: &[u32]) -> Vec<u8> {
        crate::column_row::project(
            &self.base.bytes,
            self.changes.iter().map(|column| (column.id, column.field.as_ref())),
            projection,
            self.materialized_bytes,
        ).expect("resident row columns validated before installation")
    }
}

impl ResidentImage {
    /// A replacement is self-contained even when the CDC before-image is partial.
    /// Use the preceding version only to share allocations with equal contents.
    pub(super) fn replacement(
        data: RowData<&[u8]>, previous: Option<&mut Self>, retained: &Arc<AtomicUsize>,
    ) -> Self {
        if let (RowData::Value(full), Some(previous)) = (data, previous) {
            if valid_update(full, NO_CHANGES) {
                return Self::columns(full, NO_CHANGES, Some(previous), retained);
            }
        }
        retained.fetch_add(data.payload().map_or(0, <[u8]>::len), Ordering::Relaxed);
        Self::Flat(data.map(Arc::from))
    }

    pub(super) fn columns(
        before: &[u8],
        delta: &[u8],
        previous: Option<&mut Self>,
        retained: &Arc<AtomicUsize>,
    ) -> Self {
        // A narrow row costs less as a packed image than as an index and a
        // separately owned override. WAL can still use its sparse encoding.
        let override_overhead = size_of::<Patch>() + size_of::<Column>() + size_of::<Arc<Column>>();
        if before.len().saturating_sub(delta.len()) <= override_overhead {
            let bytes = crate::column_row::merge(before, delta).unwrap();
            retained.fetch_add(bytes.len(), Ordering::Relaxed);
            return Self::Flat(RowData::Value(Arc::from(bytes)));
        }
        // Borrowed scans may still point into the previous flat allocation.
        // Promotion transfers its charge and preserves that exact allocation.
        let (base, prior): (Arc<Base>, &[Arc<Column>]) = match previous {
            Some(image @ Self::Flat(RowData::Value(_)))
                if image
                    .flat_value()
                    .is_some_and(|v| v.as_ref() == before || valid_update(v, NO_CHANGES)) =>
            {
                let base = Base::new(Arc::clone(image.flat_value().unwrap()), retained, true);
                *image = Self::Base(Arc::clone(&base));
                (base, &[])
            }
            Some(Self::Base(base)) => (Arc::clone(base), &[]),
            Some(Self::Patch(patch)) => (Arc::clone(&patch.base), &patch.changes),
            _ => (Base::new(Arc::from(before), retained, false), &[]),
        };
        let mut fields = Fields::new(&base.bytes).unwrap();
        let mut same_layout = true;
        let mut replaced_bytes = 0;
        let mut materialized_bytes = 8;
        let mut changes = Vec::new();
        visit_update(before, delta, |field| {
            materialized_bytes += field.len();
            let id = u32::from_be_bytes(field[..4].try_into().unwrap());
            let Some((base_id, old)) = fields.next().flatten() else {
                same_layout = false;
                return;
            };
            if id != base_id {
                same_layout = false;
            } else if field != old {
                replaced_bytes += old.len();
                let col = prior
                    .binary_search_by_key(&id, |col| col.id)
                    .ok()
                    .map(|index| &prior[index])
                    .filter(|col| col.field.as_ref() == field);
                changes.push(col.map_or_else(|| Column::new(id, field, retained), Arc::clone));
            }
        })
        .expect("column update validated before MVCC installation");
        // An incompatible layout needs a fresh base. A mostly overwritten
        // base would otherwise keep large obsolete fields alive indefinitely.
        if !same_layout || fields.next() != Some(None) || replaced_bytes > base.bytes.len() / 2 {
            let bytes = crate::column_row::merge(before, delta).unwrap();
            return Self::Base(Base::new(Arc::from(bytes), retained, false));
        }
        if changes.is_empty() {
            return Self::Base(base);
        }
        let changes = changes.into_boxed_slice();
        retained.fetch_add(
            size_of::<Patch>() + size_of_val(&*changes),
            Ordering::Relaxed,
        );
        Self::Patch(Box::new(Patch {
            base,
            changes,
            materialized_bytes,
        }))
    }

    pub(super) fn present(&self) -> bool {
        !matches!(self, Self::Flat(RowData::Delete(_)))
    }

    pub(super) fn flat_value(&self) -> Option<&Arc<[u8]>> {
        match self {
            Self::Flat(RowData::Value(value)) => Some(value),
            Self::Base(base) => Some(&base.bytes),
            _ => None,
        }
    }

    pub(crate) fn delta(&self) -> Option<&[u8]> {
        match self {
            Self::Flat(RowData::Delta(value)) => Some(value),
            _ => None,
        }
    }

    pub(super) fn fill_projection<'a>(&'a self, requested: &mut ProjectedRow<'a>) -> Option<()> {
        match self {
            Self::Flat(RowData::Value(row) | RowData::Delta(row)) => requested.fill_row(row),
            Self::Base(base) => requested.fill_row(&base.bytes),
            Self::Patch(patch) => {
                for column in &patch.changes {
                    requested.fill(column.id, &column.field);
                }
                requested.fill_row(&patch.base.bytes)
            }
            Self::Flat(RowData::Delete(_)) => None,
        }
    }

    pub(super) fn patched_value(&self, projection: &[u32]) -> Option<Vec<u8>> {
        match self {
            Self::Patch(patch) => Some(patch.materialize(projection)),
            _ => None,
        }
    }

    pub(crate) fn copy_value(&self) -> Option<Vec<u8>> {
        self.copy_projected_value(&[])
    }

    pub(crate) fn copy_projected_value(&self, projection: &[u32]) -> Option<Vec<u8>> {
        if let Some(value) = self.flat_value() {
            Some(value.to_vec())
        } else {
            self.patched_value(projection)
        }
    }

    pub(super) fn export(&self) -> RowData<Arc<[u8]>> {
        match self {
            Self::Flat(row) => row.clone(),
            Self::Base(base) => RowData::Value(Arc::clone(&base.bytes)),
            Self::Patch(patch) => RowData::Value(Arc::from(patch.materialize(&[]))),
        }
    }

    pub(super) fn flat_bytes(&self) -> usize {
        match self {
            Self::Flat(row) => row.as_deref().payload().map_or(0, <[u8]>::len),
            _ => 0,
        }
    }

    pub(super) fn materialized_bytes(&self) -> usize {
        match self {
            Self::Flat(_) => self.flat_bytes(),
            Self::Base(base) => base.bytes.len(),
            Self::Patch(patch) => patch.materialized_bytes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mvcc::Rows;
    use crate::txn::{ReadView, TxVisibility};
    use crate::{Mutation, Outcome, TabletId, TxId};

    fn columns(fields: &[(u32, Option<&[u8]>)]) -> Vec<u8> {
        let mut row = (-1_i32).to_be_bytes().to_vec();
        row.extend((fields.len() as u32).to_be_bytes());
        for &(id, value) in fields {
            row.extend(id.to_be_bytes());
            row.extend(
                value
                    .map_or(0, |bytes| bytes.len() as u32 + 1)
                    .to_be_bytes(),
            );
            row.extend(value.unwrap_or_default());
        }
        row
    }

    #[test]
    fn full_replacements_with_partial_old_images_share_resident_columns() {
        let tablet = TabletId(1);
        let pad = [0x91; 4096];
        let mut rows = Rows::default();
        let mut size_after_first = 0;
        for version in 1..=10_u8 {
            let full = columns(&[(1, Some(&[version])), (2, Some(&pad))]);
            let partial = columns(&[(1, Some(&[version - 1]))]);
            let change = Mutation::update(b"k", &full, &partial);
            let visibility = Arc::new(TxVisibility::default());
            let id = u64::from(version);
            rows.install(tablet, TxId(id), 1, &[change], &visibility);
            visibility.publish(Outcome::Committed { version: id });
            if version == 1 { size_after_first = rows.retained_bytes(); }
        }
        assert!(rows.retained_bytes() - size_after_first < 9 * 512);
        for version in 1..=10_u8 {
            let view = ReadView { version: u64::from(version), transaction: None };
            assert_eq!(rows.get(tablet, view, b"k").unwrap(),
                Some(columns(&[(1, Some(&[version])), (2, Some(&pad))])));
        }
    }

    #[test]
    fn historical_versions_share_the_original_pad_and_a_later_large_assignment() {
        const TABLET: TabletId = TabletId(1);
        const KEY: &[u8] = b"k";
        let pad = [0xa5; 4096];
        let middle = [0x66; 1024];
        let mut rows = Rows::default();
        let mut restored = Rows::default();
        let mut before = columns(&[(1, Some(&pad)), (2, None), (3, Some(&[0]))]);
        let mut samples = Vec::new();
        for version in 1..=22_u64 {
            let visibility = Arc::new(TxVisibility::default());
            let scalar = [version as u8];
            let after = columns(&[
                (1, Some(&pad)),
                (2, (version >= 2).then_some(&middle[..])),
                (3, Some(if version <= 2 { &[0] } else { &scalar })),
            ]);
            let delta = if version == 2 {
                columns(&[(2, Some(&middle))])
            } else {
                columns(&[(3, Some(&scalar))])
            };
            let row = if version == 1 {
                Mutation::insert(KEY, &after)
            } else {
                Mutation::update_columns(KEY, &delta, &before)
            };
            rows.install(TABLET, TxId(version), 1, &[row], &visibility);
            restored.install_version(
                TABLET,
                TxId(version),
                1,
                KEY,
                RowData::Value(&after),
                Some(version != 1),
                &visibility,
            );
            visibility.publish(Outcome::Committed { version });
            samples.push((
                version,
                after.clone(),
                rows.retained_bytes(),
                restored.retained_bytes(),
            ));
            before = after;
        }
        // One 4 KiB base, one 1 KiB assignment. The twenty later scalar
        // updates add only version metadata and their small column values.
        for (version, expected, _, _) in &samples {
            let view = ReadView {
                version: *version,
                transaction: None,
            };
            assert_eq!(
                rows.get(TABLET, view, KEY).unwrap().as_deref(),
                Some(expected.as_slice())
            );
            assert_eq!(
                restored.get(TABLET, view, KEY).unwrap().as_deref(),
                Some(expected.as_slice())
            );
        }
        let (_, _, baseline, restored_baseline) = samples[1];
        assert!(baseline < 7 * 1024);
        assert!(restored_baseline < 7 * 1024);
        assert!(rows.retained_bytes() - baseline < 20 * 512);
        assert!(restored.retained_bytes() - restored_baseline < 20 * 512);
        // Release versions independently of the order in which their columns
        // were first charged. The final base and field owners release all bytes.
        for version in (1..=22).rev() {
            for table in [&mut rows, &mut restored] {
                table.remove_staged(TABLET, TxId(version), 1, &[Mutation::insert(KEY, &[])]);
            }
        }
        assert_eq!(rows.retained_bytes(), 0);
        assert_eq!(restored.retained_bytes(), 0);
    }
}
