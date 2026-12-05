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

use crate::{
    CacheConfig, CacheKind, CacheStatus, CancellationToken, CenterConfig, Distance, Error,
    IndexConfig, IndexMemData, IndexType, IvfCentroidCache, PqConfig, ReadPath, RefineType,
    ResourceManager, Result, SearchFilter, SearchOptions, SparseBatch, SparseSearchOptions,
    Sq8Metadata, Sq8Trainer, Trainer, TrainingOutput, TrainingSpec, VidBound, VsagErrorKind,
    VsagIndex, VsagResult,
    build_helper::{BuildHelperRegistry, VectorBuildHelper},
    runtime::{HostLease, IndexRegistry, RegistryKind, RegistrySnapshot},
};
use std::sync::Arc;

#[cxx::bridge(namespace = "oceanbase::vector_engine")]
pub(crate) mod ffi {
    #[derive(Clone, Copy)]
    enum Code {
        Ok,
        InvalidConfiguration,
        DimensionMismatch,
        EmptySamples,
        OutOfMemory,
        Cancelled,
        NotBuilt,
        InvalidState,
        IndexOutOfBounds,
    }

    #[derive(Clone, Copy)]
    struct Status {
        code: Code,
    }

    #[derive(Clone, Copy)]
    enum VsagCode {
        Ok,
        InvalidArgument,
        NotSupported,
        IndexEmpty,
        OutOfMemory,
        Backend,
    }

    #[derive(Clone, Copy)]
    struct VsagStatus {
        code: VsagCode,
    }

    enum VsagIndexType {
        Hnsw,
        HnswSq,
        HnswBq,
        Hgraph,
        Sindi,
    }

    enum VsagRefineType {
        Fp32,
        Sq8,
    }

    struct VsagIndexConfig {
        index_type: VsagIndexType,
        dtype: String,
        metric: String,
        dim: usize,
        max_degree: u32,
        ef_construction: u32,
        ef_search: u32,
        extra_info_size: usize,
        refine_type: VsagRefineType,
        bq_bits_query: u32,
        bq_use_fht: bool,
        use_reorder: bool,
        doc_prune_ratio: f32,
        window_size: u32,
    }

    enum BridgeDistance {
        L2,
        InnerProduct,
        Cosine,
    }

    #[derive(Clone, Copy)]
    struct CenterTrainerConfig {
        resource_group: u64,
        dim: usize,
        lists: usize,
        samples_per_list: usize,
        distance: BridgeDistance,
        memory_limit: u64,
        seed: u64,
    }

    #[derive(Clone, Copy)]
    struct PqTrainerConfig {
        resource_group: u64,
        dim: usize,
        subspaces: usize,
        nbits: u32,
        samples_per_list: usize,
        max_threads: usize,
        memory_limit: u64,
        seed: u64,
    }

    enum BridgeCacheKind {
        Centroid,
        PqCentroid,
        PqPrecomputeTable,
    }

    enum RegistryCode {
        Ok,
        AlreadyExists,
    }

    #[derive(Clone, Copy)]
    struct IvfCacheConfig {
        resource_group: u64,
        memory_limit: u64,
        host_bytes: u64,
        kind: BridgeCacheKind,
        lists: usize,
        dim: usize,
        subspaces: usize,
        nbits: u32,
    }

    unsafe extern "C++" {
        include!("rust/vector-engine/include/vsag_backend.h");
        include!("rust/vector-engine/include/vector_adapter_host.h");

        type VsagBackend;
        type VsagStream;
        fn release_vector_adapter(adapter: usize);
        fn release_vector_build_helper(helper: usize);
        fn initialize_vector_build_helper(helper: usize, dim: usize) -> i32;

        fn new_vsag_backend(
            name: &str,
            parameters: &str,
            allocator: usize,
            status: &mut VsagStatus,
        ) -> UniquePtr<VsagBackend>;
        #[allow(dead_code)]
        fn initialize_vsag(logger: usize, level: i32) -> bool;
        #[allow(dead_code)]
        fn delete_vsag_iterator(iterator: usize);
        fn build_dense(
            self: Pin<&mut VsagBackend>,
            dim: usize,
            vectors: &[f32],
            ids: &[i64],
            extra_info: &[u8],
        ) -> VsagStatus;
        fn build_sparse(
            self: Pin<&mut VsagBackend>,
            lens: &[u32],
            dims: &[u32],
            vals: &[f32],
            ids: &[i64],
            extra_info: &[u8],
        ) -> VsagStatus;
        fn add_sparse(
            self: Pin<&mut VsagBackend>,
            lens: &[u32],
            dims: &[u32],
            vals: &[f32],
            ids: &[i64],
            extra_info: &[u8],
        ) -> VsagStatus;
        fn add_dense(
            self: Pin<&mut VsagBackend>,
            dim: usize,
            vectors: &[f32],
            ids: &[i64],
            extra_info: &[u8],
        ) -> VsagStatus;
        #[allow(clippy::too_many_arguments)]
        fn search_sparse(
            self: Pin<&mut VsagBackend>,
            len: u32,
            dims: &[u32],
            vals: &[f32],
            topk: i64,
            parameters: &str,
            filter: usize,
            reverse_filter: bool,
            valid_ratio: f32,
            need_extra_info: bool,
        ) -> VsagStatus;
        fn clear_search_result(self: Pin<&mut VsagBackend>) -> VsagStatus;
        fn element_count(self: &VsagBackend) -> i64;
        fn estimate_memory(self: &VsagBackend, rows: u64) -> u64;
        #[allow(clippy::too_many_arguments)]
        fn search_dense(
            self: Pin<&mut VsagBackend>,
            query: &[f32],
            topk: i64,
            parameters: &str,
            filter: usize,
            reverse_filter: bool,
            valid_ratio: f32,
            need_extra_info: bool,
            result_allocator: usize,
            iterator: usize,
            result_iterator: &mut usize,
            iterative: bool,
            last_search: bool,
        ) -> VsagStatus;
        fn calculate_sparse_distances(
            self: Pin<&mut VsagBackend>,
            len: u32,
            dims: &[u32],
            vals: &[f32],
            count: usize,
        ) -> VsagStatus;
        fn calculate_distances(
            self: Pin<&mut VsagBackend>,
            query: &[f32],
            ids: &[i64],
        ) -> VsagStatus;
        fn get_extra_info(self: &VsagBackend, ids: &[i64], output: &mut [u8]) -> VsagStatus;
        fn vid_bound(self: &VsagBackend, minimum: &mut i64, maximum: &mut i64) -> VsagStatus;
        fn set_immutable(self: Pin<&mut VsagBackend>) -> VsagStatus;
        fn serialize(self: &VsagBackend, stream: Pin<&mut VsagStream>) -> VsagStatus;
        fn deserialize(self: Pin<&mut VsagBackend>, stream: Pin<&mut VsagStream>) -> VsagStatus;
        fn serialize_to_bytes(self: &VsagBackend) -> VsagStatus;
        fn deserialize_from_bytes(self: Pin<&mut VsagBackend>, bytes: &[u8]) -> VsagStatus;
        fn serialized_bytes(self: &VsagBackend) -> &[u8];
        fn search_distances(self: &VsagBackend) -> &[f32];
        fn search_ids(self: &VsagBackend) -> &[i64];
        fn search_extra_info(self: &VsagBackend, bytes: usize) -> &[u8];
        fn search_size(self: &VsagBackend) -> i64;
        fn calculated_distances(self: &VsagBackend) -> &[f32];
        fn error_message(self: &VsagBackend) -> String;
    }

    extern "Rust" {
        type TrainerHandle;
        type IvfCacheHandle;
        type VsagIndexHandle;
        type VectorRuntime;
        type VectorAdapterLease;
        type VectorBuildHelper;
        type VectorBuildHelperLease;
        type VectorAdapterSnapshot;
        type VectorMemData;

        fn new_vector_mem_data(backend: usize) -> Box<VectorMemData>;
        fn clone_mem_data(self: &VectorMemData) -> Box<VectorMemData>;
        fn same_owner(self: &VectorMemData, other: &VectorMemData) -> bool;
        fn is_last_lease(self: &VectorMemData) -> bool;
        fn backend(self: &VectorMemData) -> usize;
        fn is_initialized(self: &VectorMemData) -> bool;
        fn mark_initialized(self: &VectorMemData);
        fn reset_index(self: &VectorMemData);
        fn read_base(self: &VectorMemData) -> bool;
        fn set_read_base(self: &VectorMemData, value: bool);
        fn quantized_built(self: &VectorMemData) -> bool;
        fn mark_quantized_built(self: &VectorMemData);
        fn snapshot_scn(self: &VectorMemData) -> u64;
        fn set_snapshot_scn(self: &VectorMemData, scn: u64);
        fn observe_dml(self: &VectorMemData, scn: u64);
        fn observe_read(self: &VectorMemData, scn: u64);
        fn last_dml_scn(self: &VectorMemData) -> u64;
        fn last_read_scn(self: &VectorMemData) -> u64;
        fn has_unread_dml(self: &VectorMemData) -> bool;
        fn inherit_watermarks(self: &VectorMemData, source: &VectorMemData);
        fn update_vid_bound(self: &VectorMemData, minimum: i64, maximum: i64);
        fn extend_read_bound(self: &VectorMemData, minimum: &mut i64, maximum: &mut i64);
        fn read_path(self: &VectorMemData) -> u8;
        fn set_read_path(self: &VectorMemData, read_path: u8);
        fn initialize_hnsw_sq(self: &VectorMemData);
        fn hnsw_sq_initialized(self: &VectorMemData) -> bool;
        fn hnsw_sq_len(self: &VectorMemData) -> usize;
        fn append_hnsw_sq(
            self: &VectorMemData,
            vids: &[i64],
            vectors: &[f32],
            dim: usize,
            extra_info: &[u8],
            extra_info_size: usize,
        ) -> Status;
        fn clear_hnsw_sq(self: &VectorMemData);
        fn hnsw_sq_vids(self: &VectorMemData) -> &[i64];
        fn hnsw_sq_vectors(self: &VectorMemData) -> &[f32];
        fn hnsw_sq_extra_info(self: &VectorMemData) -> &[u8];

        fn new_vector_runtime() -> Box<VectorRuntime>;
        fn put_adapter(
            self: &VectorRuntime,
            tablet_id: u64,
            partial: bool,
            adapter: usize,
            overwrite: bool,
        ) -> RegistryCode;
        fn get_adapter(self: &VectorRuntime, tablet_id: u64) -> Box<VectorAdapterLease>;
        fn get_adapter_lease(self: &VectorRuntime, adapter: usize) -> Box<VectorAdapterLease>;
        fn get_complete_adapter(self: &VectorRuntime, tablet_id: u64) -> Box<VectorAdapterLease>;
        fn remove_adapter(self: &VectorRuntime, tablet_id: u64, partial: bool) -> bool;
        fn adapter_count(self: &VectorRuntime, partial: bool) -> usize;
        fn clear_adapters(self: &VectorRuntime);
        fn adapter_snapshot(self: &VectorRuntime, partial: bool) -> Box<VectorAdapterSnapshot>;
        fn len(self: &VectorAdapterSnapshot) -> usize;
        fn tablet_id(self: &VectorAdapterSnapshot, index: usize) -> u64;
        fn get(self: &VectorAdapterSnapshot, index: usize) -> Box<VectorAdapterLease>;
        fn adapter(self: &VectorAdapterLease) -> usize;
        fn new_vector_build_helper() -> Box<VectorBuildHelper>;
        fn new_vector_build_helper_lease(helper: usize) -> Box<VectorBuildHelperLease>;
        fn initialize(self: &VectorBuildHelper, host: usize, dim: usize) -> i32;
        fn is_initialized(self: &VectorBuildHelper) -> bool;
        fn put_build_helper(
            self: &VectorRuntime,
            tablet_id: u64,
            context_id: u64,
            helper: usize,
            overwrite: bool,
        ) -> RegistryCode;
        fn get_build_helper(
            self: &VectorRuntime,
            tablet_id: u64,
            context_id: u64,
        ) -> Box<VectorBuildHelperLease>;
        fn remove_build_helper(self: &VectorRuntime, tablet_id: u64, context_id: u64) -> bool;
        fn clear_build_helpers(self: &VectorRuntime);
        fn helper(self: &VectorBuildHelperLease) -> usize;

        fn new_center_trainer(
            config: CenterTrainerConfig,
            status: &mut Status,
        ) -> Box<TrainerHandle>;
        fn new_pq_trainer(config: PqTrainerConfig, status: &mut Status) -> Box<TrainerHandle>;
        fn new_sq8_trainer(
            resource_group: u64,
            dim: usize,
            memory_limit: u64,
            status: &mut Status,
        ) -> Box<TrainerHandle>;
        fn append(self: &mut TrainerHandle, vector: &[f32]) -> Status;
        fn build(self: &mut TrainerHandle, thread_limit: usize) -> Status;
        fn cancel(self: &TrainerHandle);
        fn cancel_training(resource_group: u64);
        fn reserve_vector_memory(resource_group: u64, memory_limit: u64, bytes: u64) -> bool;
        fn release_vector_memory(resource_group: u64, bytes: u64) -> bool;
        fn vector_memory_used(resource_group: u64) -> u64;
        fn new_ivf_cache(config: IvfCacheConfig, status: &mut Status) -> Box<IvfCacheHandle>;
        fn capacity(self: &IvfCacheHandle) -> usize;
        fn vector_dim(self: &IvfCacheHandle) -> usize;
        fn lists(self: &IvfCacheHandle) -> usize;
        fn count(self: &IvfCacheHandle) -> usize;
        fn is_full(self: &IvfCacheHandle) -> bool;
        fn memory_used(self: &IvfCacheHandle) -> u64;
        fn values(self: &IvfCacheHandle) -> &[f32];
        fn centroid(self: &IvfCacheHandle, index: usize) -> &[f32];
        fn write(self: &mut IvfCacheHandle, index: usize, centroid: &[f32]) -> Status;
        fn reuse(self: &mut IvfCacheHandle);
        fn cache_status(self: &IvfCacheHandle) -> u8;
        fn set_writing_if_idle(self: &IvfCacheHandle) -> bool;
        fn set_completed(self: &IvfCacheHandle);
        fn set_idle(self: &IvfCacheHandle);
        fn center_prefix(self: &IvfCacheHandle) -> u64;
        fn set_center_prefix(self: &IvfCacheHandle, center_prefix: u64);
        fn is_empty(self: &TrainerHandle) -> bool;
        fn center_set_count(self: &TrainerHandle) -> usize;
        fn center_count(self: &TrainerHandle, set_index: usize) -> usize;
        fn center_dim(self: &TrainerHandle, set_index: usize) -> usize;
        fn center(self: &TrainerHandle, set_index: usize, center_index: usize) -> &[f32];
        fn sq8_metadata(self: &TrainerHandle, row: usize) -> &[f32];
        fn new_vsag_index(
            config: VsagIndexConfig,
            allocator: usize,
            status: &mut VsagStatus,
        ) -> Box<VsagIndexHandle>;
        fn build(
            self: &mut VsagIndexHandle,
            vectors: &[f32],
            ids: &[i64],
            extra_info: &[u8],
        ) -> VsagStatus;
        fn add(
            self: &mut VsagIndexHandle,
            vectors: &[f32],
            ids: &[i64],
            extra_info: &[u8],
        ) -> VsagStatus;
        fn build_sparse(
            self: &mut VsagIndexHandle,
            lens: &[u32],
            dims: &[u32],
            vals: &[f32],
            ids: &[i64],
            extra_info: &[u8],
        ) -> VsagStatus;
        fn add_sparse(
            self: &mut VsagIndexHandle,
            lens: &[u32],
            dims: &[u32],
            vals: &[f32],
            ids: &[i64],
            extra_info: &[u8],
        ) -> VsagStatus;
        fn count(self: &VsagIndexHandle) -> i64;
        fn index_type(self: &VsagIndexHandle) -> u8;
        fn dim(self: &VsagIndexHandle) -> usize;
        fn extra_info_size(self: &VsagIndexHandle) -> usize;
        #[allow(clippy::too_many_arguments)]
        fn search(
            self: &mut VsagIndexHandle,
            query: &[f32],
            topk: i64,
            ef_search: i64,
            filter: usize,
            reverse_filter: bool,
            use_extra_info_filter: bool,
            valid_ratio: f32,
            need_extra_info: bool,
            result_allocator: usize,
        ) -> VsagStatus;
        #[allow(clippy::too_many_arguments)]
        fn search_iterative(
            self: &mut VsagIndexHandle,
            query: &[f32],
            topk: i64,
            ef_search: i64,
            filter: usize,
            reverse_filter: bool,
            use_extra_info_filter: bool,
            valid_ratio: f32,
            need_extra_info: bool,
            result_allocator: usize,
            iterator: usize,
            result_iterator: &mut usize,
            last_search: bool,
        ) -> VsagStatus;
        #[allow(clippy::too_many_arguments)]
        fn search_sparse(
            self: &mut VsagIndexHandle,
            len: u32,
            dims: &[u32],
            vals: &[f32],
            topk: i64,
            query_prune_ratio: f32,
            n_candidate: i64,
            filter: usize,
            reverse_filter: bool,
            valid_ratio: f32,
            need_extra_info: bool,
        ) -> VsagStatus;
        fn result_distances(self: &VsagIndexHandle) -> &[f32];
        fn result_ids(self: &VsagIndexHandle) -> &[i64];
        fn result_extra_info(self: &VsagIndexHandle) -> &[u8];
        fn result_size(self: &VsagIndexHandle) -> i64;
        fn calculate_distances(
            self: &mut VsagIndexHandle,
            query: &[f32],
            ids: &[i64],
        ) -> VsagStatus;
        fn calculated_distances(self: &VsagIndexHandle) -> &[f32];
        fn calculate_sparse_distances(
            self: &mut VsagIndexHandle,
            len: u32,
            dims: &[u32],
            vals: &[f32],
            ids: &[i64],
        ) -> VsagStatus;
        fn get_extra_info(self: &mut VsagIndexHandle, ids: &[i64], output: &mut [u8])
        -> VsagStatus;
        fn vid_bound(
            self: &mut VsagIndexHandle,
            minimum: &mut i64,
            maximum: &mut i64,
        ) -> VsagStatus;
        fn estimate(self: &VsagIndexHandle, rows: u64, is_build: bool) -> u64;
        fn serialize(self: &mut VsagIndexHandle, stream: Pin<&mut VsagStream>) -> VsagStatus;
        fn deserialize(self: &mut VsagIndexHandle, stream: Pin<&mut VsagStream>) -> VsagStatus;
        fn set_immutable(self: &mut VsagIndexHandle) -> VsagStatus;
        fn last_error(self: &VsagIndexHandle) -> String;
    }
}

pub struct VectorRuntime {
    adapters: IndexRegistry<HostLease>,
    build_helpers: BuildHelperRegistry,
}

pub struct VectorAdapterSnapshot {
    snapshot: RegistrySnapshot<HostLease>,
}

pub struct VectorAdapterLease {
    inner: Option<Arc<HostLease>>,
}

pub struct VectorBuildHelperLease {
    inner: Option<Arc<HostLease>>,
}

impl VectorBuildHelperLease {
    fn new(inner: Option<Arc<HostLease>>) -> Box<Self> {
        Box::new(Self { inner })
    }

    fn helper(&self) -> usize {
        self.inner.as_ref().map_or(0, |lease| lease.host())
    }
}

fn new_vector_build_helper_lease(helper: usize) -> Box<VectorBuildHelperLease> {
    VectorBuildHelperLease::new(Some(Arc::new(HostLease::new(
        helper,
        ffi::release_vector_build_helper,
    ))))
}

fn new_vector_build_helper() -> Box<VectorBuildHelper> {
    Box::new(VectorBuildHelper::new())
}

impl VectorBuildHelper {
    fn initialize(&self, host: usize, dim: usize) -> i32 {
        self.initialize_with(|| ffi::initialize_vector_build_helper(host, dim))
    }

    fn is_initialized(&self) -> bool {
        self.initialized()
    }
}

impl VectorAdapterLease {
    fn new(inner: Option<Arc<HostLease>>) -> Box<Self> {
        Box::new(Self { inner })
    }

    fn adapter(&self) -> usize {
        self.inner.as_ref().map_or(0, |lease| lease.host())
    }
}

fn registry_kind(partial: bool) -> RegistryKind {
    if partial {
        RegistryKind::Partial
    } else {
        RegistryKind::Complete
    }
}

fn new_vector_runtime() -> Box<VectorRuntime> {
    Box::new(VectorRuntime {
        adapters: IndexRegistry::new(),
        build_helpers: BuildHelperRegistry::new(),
    })
}

impl VectorRuntime {
    fn put_adapter(
        &self,
        tablet_id: u64,
        partial: bool,
        adapter: usize,
        overwrite: bool,
    ) -> ffi::RegistryCode {
        let lease = self
            .adapters
            .find(|lease| lease.host() == adapter)
            .unwrap_or_else(|| Arc::new(HostLease::new(adapter, ffi::release_vector_adapter)));
        match self
            .adapters
            .insert_shared(registry_kind(partial), tablet_id, lease, overwrite)
        {
            Ok(()) => ffi::RegistryCode::Ok,
            Err(crate::runtime::RegistryError::AlreadyExists) => ffi::RegistryCode::AlreadyExists,
        }
    }

    fn get_adapter(&self, tablet_id: u64) -> Box<VectorAdapterLease> {
        VectorAdapterLease::new(self.adapters.get(tablet_id))
    }

    fn get_adapter_lease(&self, adapter: usize) -> Box<VectorAdapterLease> {
        VectorAdapterLease::new(self.adapters.find(|lease| lease.host() == adapter))
    }

    fn get_complete_adapter(&self, tablet_id: u64) -> Box<VectorAdapterLease> {
        VectorAdapterLease::new(self.adapters.get_from(RegistryKind::Complete, tablet_id))
    }

    fn remove_adapter(&self, tablet_id: u64, partial: bool) -> bool {
        self.adapters
            .remove(registry_kind(partial), tablet_id)
            .is_some()
    }

    fn adapter_count(&self, partial: bool) -> usize {
        self.adapters.len(registry_kind(partial))
    }

    fn clear_adapters(&self) {
        drop(self.adapters.drain());
    }

    fn adapter_snapshot(&self, partial: bool) -> Box<VectorAdapterSnapshot> {
        Box::new(VectorAdapterSnapshot {
            snapshot: self.adapters.snapshot(registry_kind(partial)),
        })
    }

    fn put_build_helper(
        &self,
        tablet_id: u64,
        context_id: u64,
        helper: usize,
        overwrite: bool,
    ) -> ffi::RegistryCode {
        let lease = Arc::new(HostLease::new(helper, ffi::release_vector_build_helper));
        match self
            .build_helpers
            .insert(tablet_id, context_id, lease, overwrite)
        {
            Ok(()) => ffi::RegistryCode::Ok,
            Err(crate::runtime::RegistryError::AlreadyExists) => ffi::RegistryCode::AlreadyExists,
        }
    }

    fn get_build_helper(&self, tablet_id: u64, context_id: u64) -> Box<VectorBuildHelperLease> {
        VectorBuildHelperLease::new(self.build_helpers.get(tablet_id, context_id))
    }

    fn remove_build_helper(&self, tablet_id: u64, context_id: u64) -> bool {
        self.build_helpers.remove(tablet_id, context_id).is_some()
    }

    fn clear_build_helpers(&self) {
        drop(self.build_helpers.drain());
    }
}

impl VectorAdapterSnapshot {
    fn len(&self) -> usize {
        self.snapshot.len()
    }

    fn tablet_id(&self, index: usize) -> u64 {
        self.snapshot.tablet_id(index).unwrap_or(0)
    }

    fn get(&self, index: usize) -> Box<VectorAdapterLease> {
        VectorAdapterLease::new(self.snapshot.get(index))
    }
}

pub struct VectorMemData {
    state: IndexMemData,
    backend: usize,
}

fn new_vector_mem_data(backend: usize) -> Box<VectorMemData> {
    Box::new(VectorMemData {
        state: IndexMemData::default(),
        backend,
    })
}

impl VectorMemData {
    fn clone_mem_data(&self) -> Box<VectorMemData> {
        Box::new(Self {
            state: self.state.clone(),
            backend: self.backend,
        })
    }

    fn same_owner(&self, other: &Self) -> bool {
        self.state.same_owner(&other.state)
    }

    fn is_last_lease(&self) -> bool {
        self.state.is_last_lease()
    }

    fn backend(&self) -> usize {
        self.backend
    }

    fn is_initialized(&self) -> bool {
        self.state.is_initialized()
    }

    fn mark_initialized(&self) {
        self.state.mark_initialized();
    }

    fn reset_index(&self) {
        self.state.reset_index();
    }

    fn read_base(&self) -> bool {
        self.state.read_base()
    }

    fn set_read_base(&self, value: bool) {
        self.state.set_read_base(value);
    }

    fn quantized_built(&self) -> bool {
        self.state.quantized_built()
    }

    fn mark_quantized_built(&self) {
        self.state.mark_quantized_built();
    }

    fn snapshot_scn(&self) -> u64 {
        self.state.snapshot_scn()
    }

    fn set_snapshot_scn(&self, scn: u64) {
        self.state.set_snapshot_scn(scn);
    }

    fn observe_dml(&self, scn: u64) {
        self.state.observe_dml(scn);
    }

    fn observe_read(&self, scn: u64) {
        self.state.observe_read(scn);
    }

    fn last_dml_scn(&self) -> u64 {
        self.state.last_dml_scn()
    }

    fn last_read_scn(&self) -> u64 {
        self.state.last_read_scn()
    }

    fn has_unread_dml(&self) -> bool {
        self.state.has_unread_dml()
    }

    fn inherit_watermarks(&self, source: &Self) {
        self.state.inherit_watermarks(&source.state);
    }

    fn update_vid_bound(&self, minimum: i64, maximum: i64) {
        self.state.update_vid_bound(VidBound { minimum, maximum });
    }

    fn extend_read_bound(&self, minimum: &mut i64, maximum: &mut i64) {
        let bound = self.state.extend_read_bound(VidBound {
            minimum: *minimum,
            maximum: *maximum,
        });
        *minimum = bound.minimum;
        *maximum = bound.maximum;
    }

    fn read_path(&self) -> u8 {
        self.state.read_path() as u8
    }

    fn set_read_path(&self, read_path: u8) {
        self.state.set_read_path(match read_path {
            1 => ReadPath::SkipDelta,
            2 => ReadPath::ReadDelta,
            _ => ReadPath::Undecided,
        });
    }

    fn initialize_hnsw_sq(&self) {
        self.state.initialize_hnsw_sq();
    }

    fn hnsw_sq_initialized(&self) -> bool {
        self.state.hnsw_sq_initialized()
    }

    fn hnsw_sq_len(&self) -> usize {
        self.state.hnsw_sq_len()
    }

    fn append_hnsw_sq(
        &self,
        vids: &[i64],
        vectors: &[f32],
        dim: usize,
        extra_info: &[u8],
        extra_info_size: usize,
    ) -> Status {
        status(
            self.state
                .append_hnsw_sq(vids, vectors, dim, extra_info, extra_info_size),
        )
    }

    fn clear_hnsw_sq(&self) {
        self.state.clear_hnsw_sq();
    }

    fn hnsw_sq_vids(&self) -> &[i64] {
        unsafe { self.state.hnsw_sq_slices().0 }
    }

    fn hnsw_sq_vectors(&self) -> &[f32] {
        unsafe { self.state.hnsw_sq_slices().1 }
    }

    fn hnsw_sq_extra_info(&self) -> &[u8] {
        unsafe { self.state.hnsw_sq_slices().2 }
    }
}

use ffi::{BridgeDistance, Code, Status};

pub struct VsagIndexHandle {
    index: Option<VsagIndex>,
    error: String,
}

impl VsagIndexHandle {
    fn empty(error: String) -> Self {
        Self { index: None, error }
    }

    fn execute(
        &mut self,
        operation: impl FnOnce(&mut VsagIndex) -> VsagResult<()>,
    ) -> ffi::VsagStatus {
        let result = match &mut self.index {
            Some(index) => operation(index),
            None => Err(crate::VsagError::invalid("VSAG index is not initialized")),
        };
        self.result_status(result)
    }

    fn result_status(&mut self, result: VsagResult<()>) -> ffi::VsagStatus {
        match result {
            Ok(()) => {
                self.error.clear();
                vsag_status(Ok(()))
            }
            Err(error) => {
                let code = vsag_error_code(error.kind());
                self.error = error.message().to_string();
                ffi::VsagStatus { code }
            }
        }
    }

    fn build(&mut self, vectors: &[f32], ids: &[i64], extra_info: &[u8]) -> ffi::VsagStatus {
        self.execute(|index| index.build(vectors, ids, extra_info))
    }

    fn add(&mut self, vectors: &[f32], ids: &[i64], extra_info: &[u8]) -> ffi::VsagStatus {
        self.execute(|index| index.add(vectors, ids, extra_info))
    }

    fn build_sparse(
        &mut self,
        lens: &[u32],
        dims: &[u32],
        vals: &[f32],
        ids: &[i64],
        extra_info: &[u8],
    ) -> ffi::VsagStatus {
        self.execute(|index| {
            index.build_sparse(SparseBatch {
                lens,
                dims,
                vals,
                ids,
                extra_info,
            })
        })
    }

    fn add_sparse(
        &mut self,
        lens: &[u32],
        dims: &[u32],
        vals: &[f32],
        ids: &[i64],
        extra_info: &[u8],
    ) -> ffi::VsagStatus {
        self.execute(|index| {
            index.add_sparse(SparseBatch {
                lens,
                dims,
                vals,
                ids,
                extra_info,
            })
        })
    }

    fn count(&self) -> i64 {
        self.index.as_ref().map_or(0, VsagIndex::element_count)
    }

    fn index_type(&self) -> u8 {
        self.index
            .as_ref()
            .map_or(u8::MAX, |index| index.config().index_type as u8)
    }

    fn dim(&self) -> usize {
        self.index.as_ref().map_or(0, |index| index.config().dim)
    }

    fn extra_info_size(&self) -> usize {
        self.index
            .as_ref()
            .map_or(0, |index| index.config().extra_info_size)
    }

    #[allow(clippy::too_many_arguments)]
    fn search(
        &mut self,
        query: &[f32],
        topk: i64,
        ef_search: i64,
        filter: usize,
        reverse_filter: bool,
        use_extra_info_filter: bool,
        valid_ratio: f32,
        need_extra_info: bool,
        result_allocator: usize,
    ) -> ffi::VsagStatus {
        self.execute(|index| {
            index
                .search(
                    query,
                    SearchOptions {
                        topk,
                        ef_search,
                        filter: search_filter(filter, reverse_filter, valid_ratio),
                        use_extra_info_filter,
                        need_extra_info,
                        result_allocator,
                    },
                )
                .map(|_| ())
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn search_iterative(
        &mut self,
        query: &[f32],
        topk: i64,
        ef_search: i64,
        filter: usize,
        reverse_filter: bool,
        use_extra_info_filter: bool,
        valid_ratio: f32,
        need_extra_info: bool,
        result_allocator: usize,
        iterator: usize,
        result_iterator: &mut usize,
        last_search: bool,
    ) -> ffi::VsagStatus {
        self.execute(|index| {
            index
                .search_iterative(
                    query,
                    SearchOptions {
                        topk,
                        ef_search,
                        filter: search_filter(filter, reverse_filter, valid_ratio),
                        use_extra_info_filter,
                        need_extra_info,
                        result_allocator,
                    },
                    iterator,
                    last_search,
                )
                .map(|(_, next_iterator)| *result_iterator = next_iterator)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn search_sparse(
        &mut self,
        len: u32,
        dims: &[u32],
        vals: &[f32],
        topk: i64,
        query_prune_ratio: f32,
        n_candidate: i64,
        filter: usize,
        reverse_filter: bool,
        valid_ratio: f32,
        need_extra_info: bool,
    ) -> ffi::VsagStatus {
        self.execute(|index| {
            index
                .search_sparse(
                    len,
                    dims,
                    vals,
                    SparseSearchOptions {
                        topk,
                        query_prune_ratio,
                        n_candidate,
                        filter: search_filter(filter, reverse_filter, valid_ratio),
                        need_extra_info,
                    },
                )
                .map(|_| ())
        })
    }

    fn result_distances(&self) -> &[f32] {
        self.index.as_ref().map_or(&[], VsagIndex::result_distances)
    }

    fn result_ids(&self) -> &[i64] {
        self.index.as_ref().map_or(&[], VsagIndex::result_ids)
    }

    fn result_extra_info(&self) -> &[u8] {
        self.index
            .as_ref()
            .map_or(&[], VsagIndex::result_extra_info)
    }

    fn result_size(&self) -> i64 {
        self.index.as_ref().map_or(0, VsagIndex::result_size)
    }

    fn calculate_distances(&mut self, query: &[f32], ids: &[i64]) -> ffi::VsagStatus {
        self.execute(|index| index.calculate_distances(query, ids).map(|_| ()))
    }

    fn calculated_distances(&self) -> &[f32] {
        self.index
            .as_ref()
            .map_or(&[], VsagIndex::calculated_distances)
    }

    fn calculate_sparse_distances(
        &mut self,
        len: u32,
        dims: &[u32],
        vals: &[f32],
        ids: &[i64],
    ) -> ffi::VsagStatus {
        self.execute(|index| {
            index
                .calculate_sparse_distances(len, dims, vals, ids)
                .map(|_| ())
        })
    }

    fn get_extra_info(&mut self, ids: &[i64], output: &mut [u8]) -> ffi::VsagStatus {
        self.execute(|index| index.extra_info_by_ids(ids, output))
    }

    fn vid_bound(&mut self, minimum: &mut i64, maximum: &mut i64) -> ffi::VsagStatus {
        self.execute(|index| {
            index.vid_bound().map(|bound| {
                *minimum = bound.0;
                *maximum = bound.1;
            })
        })
    }

    fn estimate(&self, rows: u64, is_build: bool) -> u64 {
        self.index
            .as_ref()
            .map_or(0, |index| index.estimate_memory(rows, is_build))
    }

    fn serialize(&mut self, stream: std::pin::Pin<&mut ffi::VsagStream>) -> ffi::VsagStatus {
        self.execute(|index| index.serialize_stream(stream))
    }

    fn deserialize(&mut self, stream: std::pin::Pin<&mut ffi::VsagStream>) -> ffi::VsagStatus {
        self.execute(|index| index.deserialize_stream(stream))
    }

    fn set_immutable(&mut self) -> ffi::VsagStatus {
        self.execute(VsagIndex::set_immutable)
    }

    fn last_error(&self) -> String {
        self.error.clone()
    }
}

fn search_filter(filter: usize, reverse: bool, valid_ratio: f32) -> Option<SearchFilter> {
    (filter != 0).then_some(SearchFilter {
        callback: filter,
        reverse,
        valid_ratio,
    })
}

fn new_vsag_index(
    config: ffi::VsagIndexConfig,
    allocator: usize,
    status: &mut ffi::VsagStatus,
) -> Box<VsagIndexHandle> {
    let index_type = match config.index_type {
        ffi::VsagIndexType::Hnsw => IndexType::Hnsw,
        ffi::VsagIndexType::HnswSq => IndexType::HnswSq,
        ffi::VsagIndexType::HnswBq => IndexType::HnswBq,
        ffi::VsagIndexType::Hgraph => IndexType::Hgraph,
        ffi::VsagIndexType::Sindi => IndexType::Sindi,
        _ => {
            *status = ffi::VsagStatus {
                code: ffi::VsagCode::InvalidArgument,
            };
            return Box::new(VsagIndexHandle::empty(
                "invalid VSAG index type".to_string(),
            ));
        }
    };
    let refine_type = match config.refine_type {
        ffi::VsagRefineType::Sq8 => RefineType::Sq8,
        _ => RefineType::Fp32,
    };
    let native_config = IndexConfig {
        index_type,
        dtype: config.dtype,
        metric: config.metric,
        dim: config.dim,
        max_degree: config.max_degree,
        ef_construction: config.ef_construction,
        ef_search: config.ef_search,
        extra_info_size: config.extra_info_size,
        refine_type,
        bq_bits_query: config.bq_bits_query,
        bq_use_fht: config.bq_use_fht,
        use_reorder: config.use_reorder,
        doc_prune_ratio: config.doc_prune_ratio,
        window_size: config.window_size,
    };
    match VsagIndex::new(native_config, allocator) {
        Ok(index) => {
            *status = ffi::VsagStatus {
                code: ffi::VsagCode::Ok,
            };
            Box::new(VsagIndexHandle {
                index: Some(index),
                error: String::new(),
            })
        }
        Err(error) => {
            *status = ffi::VsagStatus {
                code: vsag_error_code(error.kind()),
            };
            Box::new(VsagIndexHandle::empty(error.to_string()))
        }
    }
}

fn vsag_status(result: VsagResult<()>) -> ffi::VsagStatus {
    ffi::VsagStatus {
        code: match result {
            Ok(()) => ffi::VsagCode::Ok,
            Err(error) => vsag_error_code(error.kind()),
        },
    }
}

fn vsag_error_code(error: VsagErrorKind) -> ffi::VsagCode {
    match error {
        VsagErrorKind::InvalidArgument => ffi::VsagCode::InvalidArgument,
        VsagErrorKind::NotSupported => ffi::VsagCode::NotSupported,
        VsagErrorKind::IndexEmpty => ffi::VsagCode::IndexEmpty,
        VsagErrorKind::OutOfMemory => ffi::VsagCode::OutOfMemory,
        VsagErrorKind::Backend => ffi::VsagCode::Backend,
    }
}

pub struct IvfCacheHandle {
    cache: Option<IvfCentroidCache>,
}

impl IvfCacheHandle {
    fn capacity(&self) -> usize {
        self.cache.as_ref().map_or(0, IvfCentroidCache::capacity)
    }

    fn vector_dim(&self) -> usize {
        self.cache.as_ref().map_or(0, IvfCentroidCache::vector_dim)
    }

    fn lists(&self) -> usize {
        self.cache.as_ref().map_or(0, IvfCentroidCache::lists)
    }

    fn count(&self) -> usize {
        self.cache.as_ref().map_or(0, IvfCentroidCache::count)
    }

    fn is_full(&self) -> bool {
        self.cache.as_ref().is_some_and(IvfCentroidCache::is_full)
    }

    fn memory_used(&self) -> u64 {
        self.cache.as_ref().map_or(0, IvfCentroidCache::memory_used)
    }

    fn values(&self) -> &[f32] {
        self.cache.as_ref().map_or(&[], IvfCentroidCache::values)
    }

    fn centroid(&self, index: usize) -> &[f32] {
        self.cache
            .as_ref()
            .and_then(|cache| cache.centroid(index).ok())
            .unwrap_or(&[])
    }

    fn write(&mut self, index: usize, centroid: &[f32]) -> Status {
        match &mut self.cache {
            Some(cache) => status(cache.write(index, centroid)),
            None => Status {
                code: Code::NotBuilt,
            },
        }
    }

    fn reuse(&mut self) {
        if let Some(cache) = &mut self.cache {
            cache.reuse();
        }
    }

    fn cache_status(&self) -> u8 {
        self.cache
            .as_ref()
            .map_or(CacheStatus::Idle as u8, |cache| cache.status() as u8)
    }

    fn set_writing_if_idle(&self) -> bool {
        self.cache
            .as_ref()
            .is_some_and(IvfCentroidCache::set_writing_if_idle)
    }

    fn set_completed(&self) {
        if let Some(cache) = &self.cache {
            cache.set_completed();
        }
    }

    fn set_idle(&self) {
        if let Some(cache) = &self.cache {
            cache.set_idle();
        }
    }

    fn center_prefix(&self) -> u64 {
        self.cache
            .as_ref()
            .map_or(0, IvfCentroidCache::center_prefix)
    }

    fn set_center_prefix(&self, center_prefix: u64) {
        if let Some(cache) = &self.cache {
            cache.set_center_prefix(center_prefix);
        }
    }
}

pub struct TrainerHandle {
    resource_group: Option<u64>,
    cancellation: CancellationToken,
    trainer: Option<Trainer>,
    sq8: Option<Sq8Trainer>,
    output: Option<TrainingOutput>,
    metadata: Option<Sq8Metadata>,
}

impl TrainerHandle {
    fn append(&mut self, vector: &[f32]) -> Status {
        let result = if let Some(trainer) = &mut self.trainer {
            trainer.append(vector)
        } else if let Some(sq8) = &mut self.sq8 {
            sq8.append(vector)
        } else {
            Err(Error::InvalidConfiguration(
                "training has already been built",
            ))
        };
        status(result)
    }

    fn build(&mut self, thread_limit: usize) -> Status {
        let result = if let Some(trainer) = self.trainer.take() {
            trainer
                .train_with_thread_limit(thread_limit)
                .map(|output| self.output = Some(output))
        } else if let Some(sq8) = self.sq8.take() {
            sq8.train().map(|metadata| self.metadata = Some(metadata))
        } else {
            Err(Error::InvalidConfiguration(
                "training has already been built",
            ))
        };
        status(result)
    }

    fn cancel(&self) {
        self.cancellation.cancel();
    }

    fn is_empty(&self) -> bool {
        self.trainer.as_ref().map_or_else(
            || self.sq8.as_ref().is_none_or(Sq8Trainer::is_empty),
            |trainer| trainer.sample_count() == 0,
        )
    }

    fn center_set(&self, set_index: usize) -> Option<&crate::CenterSet> {
        self.output.as_ref()?.center_sets().get(set_index)
    }

    fn center_set_count(&self) -> usize {
        self.output
            .as_ref()
            .map_or(0, |output| output.center_sets().len())
    }

    fn center_count(&self, set_index: usize) -> usize {
        self.center_set(set_index).map_or(0, crate::CenterSet::len)
    }

    fn center_dim(&self, set_index: usize) -> usize {
        self.center_set(set_index).map_or(0, crate::CenterSet::dim)
    }

    fn center(&self, set_index: usize, center_index: usize) -> &[f32] {
        self.center_set(set_index)
            .and_then(|centers| centers.get(center_index))
            .unwrap_or(&[])
    }

    fn sq8_metadata(&self, row: usize) -> &[f32] {
        let Some(metadata) = self
            .metadata
            .as_ref()
            .or_else(|| self.output.as_ref().and_then(TrainingOutput::sq8_metadata))
        else {
            return &[];
        };
        match row {
            0 => metadata.minimum(),
            1 => metadata.maximum(),
            2 => metadata.step(),
            _ => &[],
        }
    }
}

impl Drop for TrainerHandle {
    fn drop(&mut self) {
        if let Some(resource_group) = self.resource_group {
            crate::training_registry::unregister(resource_group, &self.cancellation);
        }
    }
}

fn status(result: Result<()>) -> Status {
    let code = match result {
        Ok(()) => Code::Ok,
        Err(Error::InvalidConfiguration(_)) => Code::InvalidConfiguration,
        Err(Error::DimensionMismatch { .. }) => Code::DimensionMismatch,
        Err(Error::EmptySamples) => Code::EmptySamples,
        Err(Error::OutOfMemory) => Code::OutOfMemory,
        Err(Error::Cancelled) => Code::Cancelled,
        Err(Error::InvalidState(_)) => Code::InvalidState,
        Err(Error::IndexOutOfBounds) => Code::IndexOutOfBounds,
    };
    Status { code }
}

fn new_ivf_cache(bridge_config: ffi::IvfCacheConfig, status: &mut Status) -> Box<IvfCacheHandle> {
    let kind = match bridge_config.kind {
        ffi::BridgeCacheKind::Centroid => CacheKind::Centroid,
        ffi::BridgeCacheKind::PqCentroid => CacheKind::PqCentroid,
        ffi::BridgeCacheKind::PqPrecomputeTable => CacheKind::PqPrecomputeTable,
        _ => {
            *status = Status {
                code: Code::InvalidConfiguration,
            };
            return Box::new(IvfCacheHandle { cache: None });
        }
    };
    let config = CacheConfig {
        kind,
        lists: bridge_config.lists,
        dim: bridge_config.dim,
        subspaces: bridge_config.subspaces,
        nbits: bridge_config.nbits,
    };
    let (cache, new_status) = constructor_status(IvfCentroidCache::new(
        config,
        bridge_config.host_bytes,
        ResourceManager::global().budget(
            bridge_config.resource_group,
            normalize_memory_limit(bridge_config.memory_limit),
        ),
    ));
    *status = new_status;
    Box::new(IvfCacheHandle { cache })
}

fn constructor_status<T>(result: Result<T>) -> (Option<T>, Status) {
    match result {
        Ok(value) => (Some(value), Status { code: Code::Ok }),
        Err(error) => (None, status(Err(error))),
    }
}

fn distance(distance: BridgeDistance) -> Distance {
    match distance {
        BridgeDistance::L2 => Distance::L2,
        BridgeDistance::InnerProduct => Distance::InnerProduct,
        BridgeDistance::Cosine => Distance::Cosine,
        _ => Distance::L2,
    }
}

fn normalize_memory_limit(limit: u64) -> Option<u64> {
    (limit != 0).then_some(limit)
}

fn new_center_trainer(
    bridge_config: ffi::CenterTrainerConfig,
    status: &mut Status,
) -> Box<TrainerHandle> {
    let cancellation = CancellationToken::default();
    crate::training_registry::register(bridge_config.resource_group, &cancellation);
    let config = CenterConfig {
        dim: bridge_config.dim,
        lists: bridge_config.lists,
        samples_per_list: bridge_config.samples_per_list,
        distance: distance(bridge_config.distance),
    };
    let (trainer, new_status) = constructor_status(Trainer::with_cancellation(
        TrainingSpec::Flat(config),
        bridge_config.seed,
        ResourceManager::global().budget(
            bridge_config.resource_group,
            normalize_memory_limit(bridge_config.memory_limit),
        ),
        cancellation.clone(),
    ));
    *status = new_status;
    Box::new(TrainerHandle {
        resource_group: Some(bridge_config.resource_group),
        cancellation,
        trainer,
        sq8: None,
        output: None,
        metadata: None,
    })
}

fn new_pq_trainer(bridge_config: ffi::PqTrainerConfig, status: &mut Status) -> Box<TrainerHandle> {
    let cancellation = CancellationToken::default();
    crate::training_registry::register(bridge_config.resource_group, &cancellation);
    let config = PqConfig {
        dim: bridge_config.dim,
        subspaces: bridge_config.subspaces,
        nbits: bridge_config.nbits,
        samples_per_list: bridge_config.samples_per_list,
        max_threads: bridge_config.max_threads,
    };
    let (trainer, new_status) = constructor_status(Trainer::with_cancellation(
        TrainingSpec::Pq(config),
        bridge_config.seed,
        ResourceManager::global().budget(
            bridge_config.resource_group,
            normalize_memory_limit(bridge_config.memory_limit),
        ),
        cancellation.clone(),
    ));
    *status = new_status;
    Box::new(TrainerHandle {
        resource_group: Some(bridge_config.resource_group),
        cancellation,
        trainer,
        sq8: None,
        output: None,
        metadata: None,
    })
}

fn cancel_training(resource_group: u64) {
    crate::training_registry::cancel(resource_group);
}

fn new_sq8_trainer(
    resource_group: u64,
    dim: usize,
    memory_limit: u64,
    status: &mut Status,
) -> Box<TrainerHandle> {
    let (sq8, new_status) = constructor_status(Sq8Trainer::new(
        dim,
        ResourceManager::global().budget(resource_group, normalize_memory_limit(memory_limit)),
    ));
    *status = new_status;
    Box::new(TrainerHandle {
        resource_group: None,
        cancellation: CancellationToken::default(),
        trainer: None,
        sq8,
        output: None,
        metadata: None,
    })
}

fn reserve_vector_memory(resource_group: u64, memory_limit: u64, bytes: u64) -> bool {
    ResourceManager::global()
        .charge(resource_group, normalize_memory_limit(memory_limit), bytes)
        .is_ok()
}

fn release_vector_memory(resource_group: u64, bytes: u64) -> bool {
    ResourceManager::global().release(resource_group, bytes)
}

fn vector_memory_used(resource_group: u64) -> u64 {
    ResourceManager::global().used(resource_group)
}
