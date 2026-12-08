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

use crate::{Error, Result};
use std::sync::{
    atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering},
    Arc, PoisonError, RwLock,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ReadPath {
    Undecided = 0,
    SkipDelta = 1,
    ReadDelta = 2,
}

impl ReadPath {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::SkipDelta,
            2 => Self::ReadDelta,
            _ => Self::Undecided,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VidBound {
    pub minimum: i64,
    pub maximum: i64,
}

impl Default for VidBound {
    fn default() -> Self {
        Self {
            minimum: i64::MAX,
            maximum: 0,
        }
    }
}

#[derive(Clone)]
pub struct IndexMemData {
    inner: Arc<MemDataInner>,
}

struct MemDataInner {
    initialized: AtomicBool,
    read_base: AtomicBool,
    quantized_built: AtomicBool,
    snapshot_scn: AtomicU64,
    last_dml_scn: AtomicU64,
    last_read_scn: AtomicU64,
    minimum_vid: AtomicI64,
    maximum_vid: AtomicI64,
    read_path: AtomicU8,
    hnsw_sq: RwLock<HnswSqBuffers>,
}

#[derive(Default)]
struct HnswSqBuffers {
    vids: Option<Vec<i64>>,
    vectors: Option<Vec<f32>>,
    extra_info: Option<Vec<u8>>,
}

impl Default for IndexMemData {
    fn default() -> Self {
        Self {
            inner: Arc::new(MemDataInner {
                initialized: AtomicBool::new(false),
                read_base: AtomicBool::new(true),
                quantized_built: AtomicBool::new(false),
                snapshot_scn: AtomicU64::new(0),
                last_dml_scn: AtomicU64::new(0),
                last_read_scn: AtomicU64::new(0),
                minimum_vid: AtomicI64::new(i64::MAX),
                maximum_vid: AtomicI64::new(0),
                read_path: AtomicU8::new(ReadPath::Undecided as u8),
                hnsw_sq: RwLock::new(HnswSqBuffers::default()),
            }),
        }
    }
}

impl IndexMemData {
    pub fn same_owner(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn is_last_lease(&self) -> bool {
        Arc::strong_count(&self.inner) == 1
    }

    pub fn is_initialized(&self) -> bool {
        self.inner.initialized.load(Ordering::Acquire)
    }

    pub fn mark_initialized(&self) {
        self.inner.initialized.store(true, Ordering::Release);
    }

    pub fn reset_index(&self) {
        self.clear_hnsw_sq();
        self.inner.initialized.store(false, Ordering::Release);
    }

    pub fn read_base(&self) -> bool {
        self.inner.read_base.load(Ordering::Acquire)
    }

    pub fn set_read_base(&self, value: bool) {
        self.inner.read_base.store(value, Ordering::Release);
    }

    pub fn quantized_built(&self) -> bool {
        self.inner.quantized_built.load(Ordering::Acquire)
    }

    pub fn mark_quantized_built(&self) {
        self.inner.quantized_built.store(true, Ordering::Release);
    }

    pub fn snapshot_scn(&self) -> u64 {
        self.inner.snapshot_scn.load(Ordering::Acquire)
    }

    pub fn set_snapshot_scn(&self, scn: u64) {
        self.inner.snapshot_scn.store(scn, Ordering::Release);
    }

    pub fn observe_dml(&self, scn: u64) {
        self.inner.last_dml_scn.fetch_max(scn, Ordering::AcqRel);
    }

    pub fn observe_read(&self, scn: u64) {
        self.inner.last_read_scn.store(scn, Ordering::Release);
    }

    pub fn last_dml_scn(&self) -> u64 {
        self.inner.last_dml_scn.load(Ordering::Acquire)
    }

    pub fn last_read_scn(&self) -> u64 {
        self.inner.last_read_scn.load(Ordering::Acquire)
    }

    pub fn has_unread_dml(&self) -> bool {
        self.last_read_scn() > self.last_dml_scn()
    }

    pub fn inherit_watermarks(&self, source: &Self) {
        self.inner
            .last_dml_scn
            .fetch_max(source.last_dml_scn(), Ordering::AcqRel);
        self.inner
            .last_read_scn
            .fetch_max(source.last_read_scn(), Ordering::AcqRel);
    }

    pub fn update_vid_bound(&self, bound: VidBound) {
        self.inner
            .minimum_vid
            .fetch_min(bound.minimum, Ordering::AcqRel);
        self.inner
            .maximum_vid
            .fetch_max(bound.maximum, Ordering::AcqRel);
    }

    pub fn extend_read_bound(&self, bound: VidBound) -> VidBound {
        VidBound {
            minimum: bound
                .minimum
                .min(self.inner.minimum_vid.load(Ordering::Acquire)),
            maximum: bound
                .maximum
                .max(self.inner.maximum_vid.load(Ordering::Acquire)),
        }
    }

    pub fn read_path(&self) -> ReadPath {
        ReadPath::from_u8(self.inner.read_path.load(Ordering::Acquire))
    }

    pub fn set_read_path(&self, read_path: ReadPath) {
        self.inner
            .read_path
            .store(read_path as u8, Ordering::Release);
    }

    pub fn initialize_hnsw_sq(&self) {
        let mut buffers = self.write_buffers();
        if buffers.vids.is_none() {
            buffers.vids = Some(Vec::new());
            buffers.vectors = Some(Vec::new());
            buffers.extra_info = Some(Vec::new());
        }
        drop(buffers);
        self.mark_initialized();
    }

    pub fn hnsw_sq_initialized(&self) -> bool {
        let buffers = self.read_buffers();
        buffers.vids.is_some() && buffers.vectors.is_some() && buffers.extra_info.is_some()
    }

    pub fn hnsw_sq_len(&self) -> usize {
        self.read_buffers().vids.as_ref().map_or(0, Vec::len)
    }

    pub fn append_hnsw_sq(
        &self,
        vids: &[i64],
        vectors: &[f32],
        dim: usize,
        extra_info: &[u8],
        extra_info_size: usize,
    ) -> Result<()> {
        if dim == 0 || vectors.len() != vids.len().saturating_mul(dim) {
            return Err(Error::DimensionMismatch {
                expected: vids.len().saturating_mul(dim),
                actual: vectors.len(),
            });
        }
        if !extra_info.is_empty()
            && (extra_info_size == 0
                || extra_info.len() != vids.len().saturating_mul(extra_info_size))
        {
            return Err(Error::DimensionMismatch {
                expected: vids.len().saturating_mul(extra_info_size),
                actual: extra_info.len(),
            });
        }

        let mut buffers = self.write_buffers();
        let HnswSqBuffers {
            vids: stored_vids,
            vectors: stored_vectors,
            extra_info: stored_extra_info,
        } = &mut *buffers;
        let (Some(stored_vids), Some(stored_vectors), Some(stored_extra_info)) =
            (stored_vids, stored_vectors, stored_extra_info)
        else {
            return Err(Error::InvalidState("HNSW_SQ buffers are not initialized"));
        };
        stored_vids
            .try_reserve(vids.len())
            .map_err(|_| Error::OutOfMemory)?;
        stored_vectors
            .try_reserve(vectors.len())
            .map_err(|_| Error::OutOfMemory)?;
        stored_extra_info
            .try_reserve(extra_info.len())
            .map_err(|_| Error::OutOfMemory)?;
        stored_vids.extend_from_slice(vids);
        stored_vectors.extend_from_slice(vectors);
        stored_extra_info.extend_from_slice(extra_info);
        Ok(())
    }

    pub fn clear_hnsw_sq(&self) {
        let mut buffers = self.write_buffers();
        buffers.vids = None;
        buffers.vectors = None;
        buffers.extra_info = None;
    }

    pub fn read_hnsw_sq<R>(&self, read: impl FnOnce(&[i64], &[f32], &[u8]) -> R) -> R {
        let buffers = self.read_buffers();
        read(
            buffers.vids.as_deref().unwrap_or_default(),
            buffers.vectors.as_deref().unwrap_or_default(),
            buffers.extra_info.as_deref().unwrap_or_default(),
        )
    }

    pub(crate) unsafe fn hnsw_sq_slices(&self) -> (&[i64], &[f32], &[u8]) {
        let buffers = self.read_buffers();
        let vids = buffers.vids.as_deref().unwrap_or_default();
        let vectors = buffers.vectors.as_deref().unwrap_or_default();
        let extra_info = buffers.extra_info.as_deref().unwrap_or_default();
        let slices = (
            vids.as_ptr(),
            vids.len(),
            vectors.as_ptr(),
            vectors.len(),
            extra_info.as_ptr(),
            extra_info.len(),
        );
        drop(buffers);
        unsafe {
            (
                std::slice::from_raw_parts(slices.0, slices.1),
                std::slice::from_raw_parts(slices.2, slices.3),
                std::slice::from_raw_parts(slices.4, slices.5),
            )
        }
    }

    fn read_buffers(&self) -> std::sync::RwLockReadGuard<'_, HnswSqBuffers> {
        self.inner
            .hnsw_sq
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn write_buffers(&self) -> std::sync::RwLockWriteGuard<'_, HnswSqBuffers> {
        self.inner
            .hnsw_sq
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leases_share_watermarks_buffers_and_reset() {
        let first = IndexMemData::default();
        let second = first.clone();
        assert!(first.same_owner(&second));
        assert!(!first.is_last_lease());

        first.initialize_hnsw_sq();
        first
            .append_hnsw_sq(&[7, 11], &[1.0, 2.0, 3.0, 4.0], 2, &[5, 6], 1)
            .unwrap();
        second.observe_dml(19);
        second.observe_read(23);
        second.set_snapshot_scn(29);
        second.update_vid_bound(VidBound {
            minimum: 7,
            maximum: 11,
        });
        second.set_read_path(ReadPath::SkipDelta);
        second.set_read_base(false);

        assert!(first.is_initialized());
        assert!(first.has_unread_dml());
        assert_eq!(first.last_dml_scn(), 19);
        assert_eq!(first.snapshot_scn(), 29);
        assert_eq!(first.read_path(), ReadPath::SkipDelta);
        assert!(!first.read_base());
        assert_eq!(
            first.extend_read_bound(VidBound {
                minimum: 8,
                maximum: 10,
            }),
            VidBound {
                minimum: 7,
                maximum: 11,
            }
        );
        second.read_hnsw_sq(|vids, vectors, extra_info| {
            assert_eq!(vids, [7, 11]);
            assert_eq!(vectors, [1.0, 2.0, 3.0, 4.0]);
            assert_eq!(extra_info, [5, 6]);
        });

        first.reset_index();
        assert!(!second.is_initialized());
        assert!(!second.hnsw_sq_initialized());
        drop(second);
        assert!(first.is_last_lease());
    }

    #[test]
    fn hnsw_sq_append_is_validated_before_mutation() {
        let data = IndexMemData::default();
        assert!(matches!(
            data.append_hnsw_sq(&[1], &[2.0, 3.0], 2, &[], 0),
            Err(Error::InvalidState("HNSW_SQ buffers are not initialized"))
        ));
        data.initialize_hnsw_sq();
        assert!(data.append_hnsw_sq(&[1], &[2.0], 2, &[], 0).is_err());
        assert_eq!(data.hnsw_sq_len(), 0);
        assert!(data.append_hnsw_sq(&[1], &[2.0, 3.0], 2, &[4], 2).is_err());
        assert_eq!(data.hnsw_sq_len(), 0);
    }

    #[test]
    fn concurrent_bound_updates_preserve_the_full_range() {
        let data = IndexMemData::default();
        let mut workers = Vec::new();
        for worker in 0..8 {
            let data = data.clone();
            workers.push(std::thread::spawn(move || {
                for value in 0..1_000 {
                    let vid = worker * 1_000 + value + 1;
                    data.update_vid_bound(VidBound {
                        minimum: vid,
                        maximum: vid,
                    });
                }
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(
            data.extend_read_bound(VidBound::default()),
            VidBound {
                minimum: 1,
                maximum: 8_000,
            }
        );
    }
}
