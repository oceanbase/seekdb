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
    build_helper::{
        BuildHelperConfig as NativeBuildHelperConfig, BuildHelperKind, VectorBuildHelper,
    },
    runtime::{HostLease, RegistryKind, RegistrySnapshot},
    AdapterMaintenance, CacheConfig, CacheKind, CacheRegistryError, CacheStatus, Distance, Error,
    IndexConfig, IndexMemData, IndexType, IvfCentroidCache, MemDataTaskExecutionGuard,
    MemDataTaskLease, MemDataTaskScheduleDecision, MemDataTaskScheduleGuard, ReadPath, RefineType,
    ReloadGuard, ResourceManager, Result, ScheduleStatus, SearchFilter, SearchOptions, SparseBatch,
    SparseSearchOptions, VectorRuntime, VidBound, VsagErrorKind, VsagIndex, VsagResult,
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

    enum BuildHelperKind {
        Flat,
        Sq8,
        Pq,
    }

    #[derive(Clone, Copy)]
    struct BuildHelperConfig {
        kind: BuildHelperKind,
        resource_group: u64,
        lists: usize,
        samples_per_list: usize,
        distance: BridgeDistance,
        subspaces: usize,
        nbits: u32,
        max_threads: usize,
        memory_limit: u64,
        parallel_memory_required: u64,
        seed: u64,
    }

    struct VectorScheduleSnapshot {
        non_memdata_task_cycle: u32,
        need_memdata_sync: bool,
        task_id: i64,
        need_check: bool,
        all_finished: bool,
        status: u8,
    }

    struct VectorMemDataTaskState {
        tablet_id: u64,
        table_id: u64,
        task_start_time: i64,
        failure_times: i64,
        err_code: i64,
        status: u8,
    }

    struct VectorMemDataTaskCounts {
        processing_finished: bool,
        total_count: u32,
        finished_count: u32,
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
        include!("rust/retrieval/vector-engine/include/vsag_backend.h");
        include!("rust/retrieval/vector-engine/include/vector_adapter_host.h");

        type VsagBackend;
        type VsagStream;
        fn release_vector_adapter(adapter: usize);
        fn release_vector_build_helper(helper: usize);
        fn release_vector_async_task(task: usize);
        fn release_ivf_cache_manager(cache_manager: usize);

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
        type IvfCacheHandle;
        type VsagIndexHandle;
        type VectorRuntime;
        type VectorAdapterLease;
        type VectorIvfCacheLease;
        type VectorBuildHelper;
        type VectorBuildHelperLease;
        type VectorAdapterSnapshot;
        type VectorMemData;
        type AdapterMaintenance;
        type ReloadGuard;
        type VectorMemDataTaskLease;
        type VectorMemDataTaskSnapshot;
        type VectorMemDataTaskScheduleGuard;
        type VectorMemDataTaskExecutionGuard;
        type VectorAsyncTaskLease;
        type VectorAsyncTaskSnapshot;

        fn new_adapter_maintenance() -> Box<AdapterMaintenance>;
        fn try_start_task(self: &AdapterMaintenance) -> bool;
        fn finish_index_task(self: &AdapterMaintenance);
        fn finish_embedding_task(self: &AdapterMaintenance);
        fn needs_optimization(self: &AdapterMaintenance) -> bool;
        fn evaluate_optimization(
            self: &AdapterMaintenance,
            snapshot_count: i64,
            incremental_count: i64,
            vbitmap_count: i64,
            deleted_count: i64,
            inserted_count: i64,
        ) -> bool;
        fn reload_finished(self: &AdapterMaintenance) -> bool;
        fn mark_reload_finished(self: &AdapterMaintenance);
        fn lock_adapter_reload(maintenance: &AdapterMaintenance) -> Box<ReloadGuard>;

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
        fn put_ivf_cache(
            self: &VectorRuntime,
            tablet_id: u64,
            cache_manager: usize,
        ) -> RegistryCode;
        fn get_ivf_cache(self: &VectorRuntime, tablet_id: u64) -> Box<VectorIvfCacheLease>;
        fn remove_ivf_cache(self: &VectorRuntime, tablet_id: u64) -> bool;
        fn clear_ivf_caches(self: &VectorRuntime);
        fn ivf_cache_tablet_ids(self: &VectorRuntime) -> Vec<u64>;
        fn cache_manager(self: &VectorIvfCacheLease) -> usize;
        fn cache_strong_count(self: &VectorIvfCacheLease) -> usize;
        fn new_vector_build_helper() -> Box<VectorBuildHelper>;
        fn new_vector_build_helper_lease(helper: usize) -> Box<VectorBuildHelperLease>;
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
        fn restart_schedule(self: &VectorRuntime, status: u8) -> bool;
        fn record_schedule_sync_check(self: &VectorRuntime, sync_received: bool) -> bool;
        fn mark_schedule_processing_finished(self: &VectorRuntime);
        fn schedule_all_finished(self: &VectorRuntime) -> bool;
        fn set_schedule_all_finished(self: &VectorRuntime, value: bool);
        fn schedule_need_memdata_sync(self: &VectorRuntime) -> bool;
        fn schedule_state(self: &VectorRuntime) -> u8;
        fn schedule_snapshot(self: &VectorRuntime) -> VectorScheduleSnapshot;
        fn add_waiting_memdata_task(self: &VectorRuntime, tablet_id: u64, table_id: u64) -> bool;
        fn add_processing_memdata_task(self: &VectorRuntime, tablet_id: u64, table_id: u64)
            -> bool;
        fn check_memdata_sync(self: &VectorRuntime) -> bool;
        fn memdata_processing_snapshot(self: &VectorRuntime) -> Box<VectorMemDataTaskSnapshot>;
        fn memdata_processing_counts(self: &VectorRuntime) -> VectorMemDataTaskCounts;
        fn add_async_task(self: &VectorRuntime, tablet_id: u64, task: usize) -> bool;
        fn remove_async_task(self: &VectorRuntime, tablet_id: u64) -> bool;
        fn contains_async_task(self: &VectorRuntime, tablet_id: u64) -> bool;
        fn clear_async_tasks(self: &VectorRuntime);
        fn async_task_snapshot(self: &VectorRuntime) -> Box<VectorAsyncTaskSnapshot>;
        fn inc_async_processing_task_count(self: &VectorRuntime);
        fn dec_async_processing_task_count(self: &VectorRuntime);
        fn async_processing_task_count(self: &VectorRuntime) -> i64;
        fn set_async_task_stop(self: &VectorRuntime);
        fn async_task_is_stopped(self: &VectorRuntime) -> bool;
        fn task(self: &VectorAsyncTaskLease) -> usize;
        fn len(self: &VectorAsyncTaskSnapshot) -> usize;
        fn tablet_id(self: &VectorAsyncTaskSnapshot, index: usize) -> u64;
        fn get(self: &VectorAsyncTaskSnapshot, index: usize) -> Box<VectorAsyncTaskLease>;
        fn snapshot(self: &VectorMemDataTaskLease) -> VectorMemDataTaskState;
        fn same_owner(self: &VectorMemDataTaskLease, other: &VectorMemDataTaskLease) -> bool;
        fn begin_schedule(
            self: &VectorMemDataTaskLease,
            schedule_status: u8,
        ) -> Box<VectorMemDataTaskScheduleGuard>;
        fn decision(self: &VectorMemDataTaskScheduleGuard) -> i8;
        fn mark_scheduled(
            self: &mut VectorMemDataTaskScheduleGuard,
            now: i64,
            invalid_id: i64,
        ) -> bool;
        fn clone_memdata_task(task: &VectorMemDataTaskLease) -> Box<VectorMemDataTaskLease>;
        fn len(self: &VectorMemDataTaskSnapshot) -> usize;
        fn get(self: &VectorMemDataTaskSnapshot, index: usize) -> Box<VectorMemDataTaskLease>;
        fn new_memdata_task_execution(
            task: &VectorMemDataTaskLease,
        ) -> Box<VectorMemDataTaskExecutionGuard>;
        fn snapshot(self: &VectorMemDataTaskExecutionGuard) -> VectorMemDataTaskState;
        fn record_result(self: &VectorMemDataTaskExecutionGuard, err_code: i64);
        fn finish_stopped(self: &mut VectorMemDataTaskExecutionGuard);
        fn complete(
            self: &mut VectorMemDataTaskExecutionGuard,
            retryable: bool,
            partition_changed: bool,
            memory_failure: bool,
        ) -> bool;

        fn configure_build_helper(helper: &VectorBuildHelper, config: BuildHelperConfig) -> Status;
        fn initialize_build_helper(helper: &VectorBuildHelper, dim: usize) -> Status;
        fn initialized(self: &VectorBuildHelper) -> bool;
        fn append_build_helper(helper: &mut VectorBuildHelper, vector: &[f32]) -> Status;
        fn select_thread_limit(self: &VectorBuildHelper, free_memory: u64) -> usize;
        fn build_build_helper(helper: &mut VectorBuildHelper, thread_limit: usize) -> Status;
        fn cancel(self: &VectorBuildHelper);
        fn task_count(self: &VectorBuildHelper) -> usize;
        fn dim(self: &VectorBuildHelper) -> usize;
        fn is_empty(self: &VectorBuildHelper) -> bool;
        fn center_count(self: &VectorBuildHelper) -> usize;
        fn total_center_count(self: &VectorBuildHelper) -> usize;
        fn center_dim(self: &VectorBuildHelper) -> usize;
        fn build_helper_center(helper: &VectorBuildHelper, index: usize) -> &[f32];
        fn build_helper_sq8_metadata(helper: &VectorBuildHelper, row: usize) -> &[f32];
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

pub struct VectorAdapterSnapshot {
    snapshot: RegistrySnapshot<HostLease>,
}

pub struct VectorAdapterLease {
    inner: Option<Arc<HostLease>>,
}

pub struct VectorIvfCacheLease {
    inner: Option<Arc<HostLease>>,
}

pub struct VectorBuildHelperLease {
    inner: Option<Arc<HostLease>>,
}

pub struct VectorMemDataTaskLease {
    inner: Option<MemDataTaskLease>,
}

pub struct VectorMemDataTaskSnapshot {
    snapshot: crate::MemDataTaskSnapshot,
}

pub struct VectorMemDataTaskScheduleGuard {
    decision: i8,
    inner: Option<MemDataTaskScheduleGuard>,
}

pub struct VectorMemDataTaskExecutionGuard {
    inner: MemDataTaskExecutionGuard,
}

pub struct VectorAsyncTaskLease {
    inner: Option<Arc<HostLease>>,
}

pub struct VectorAsyncTaskSnapshot {
    snapshot: crate::async_task::AsyncTaskSnapshot,
}

impl VectorAsyncTaskLease {
    fn new(inner: Option<Arc<HostLease>>) -> Box<Self> {
        Box::new(Self { inner })
    }

    fn task(&self) -> usize {
        self.inner.as_ref().map_or(0, |lease| lease.host())
    }
}

impl VectorAsyncTaskSnapshot {
    fn len(&self) -> usize {
        self.snapshot.len()
    }

    fn tablet_id(&self, index: usize) -> u64 {
        self.snapshot.tablet_id(index).unwrap_or(0)
    }

    fn get(&self, index: usize) -> Box<VectorAsyncTaskLease> {
        VectorAsyncTaskLease::new(self.snapshot.get(index))
    }
}

fn task_state(task: &MemDataTaskLease) -> ffi::VectorMemDataTaskState {
    let snapshot = task.task().snapshot();
    ffi::VectorMemDataTaskState {
        tablet_id: snapshot.tablet_id,
        table_id: snapshot.table_id,
        task_start_time: snapshot.task_start_time,
        failure_times: snapshot.failure_times,
        err_code: snapshot.err_code,
        status: snapshot.status as u8,
    }
}

impl VectorMemDataTaskLease {
    fn new(inner: Option<MemDataTaskLease>) -> Box<Self> {
        Box::new(Self { inner })
    }

    fn snapshot(&self) -> ffi::VectorMemDataTaskState {
        self.inner
            .as_ref()
            .map(task_state)
            .unwrap_or(ffi::VectorMemDataTaskState {
                tablet_id: 0,
                table_id: 0,
                task_start_time: 0,
                failure_times: 0,
                err_code: 0,
                status: ScheduleStatus::Cancel as u8,
            })
    }

    fn same_owner(&self, other: &Self) -> bool {
        match (&self.inner, &other.inner) {
            (Some(first), Some(second)) => first.same_owner(second),
            _ => false,
        }
    }

    fn begin_schedule(&self, schedule_status: u8) -> Box<VectorMemDataTaskScheduleGuard> {
        let (decision, inner) = match (&self.inner, ScheduleStatus::from_raw(schedule_status)) {
            (Some(task), Some(status)) => match task.begin_schedule(status) {
                MemDataTaskScheduleDecision::Start(schedule) => (1, Some(schedule)),
                MemDataTaskScheduleDecision::Skip => (0, None),
                MemDataTaskScheduleDecision::Unexpected => (-1, None),
            },
            _ => (-1, None),
        };
        Box::new(VectorMemDataTaskScheduleGuard { decision, inner })
    }
}

impl VectorMemDataTaskScheduleGuard {
    fn decision(&self) -> i8 {
        self.decision
    }

    fn mark_scheduled(&mut self, now: i64, invalid_id: i64) -> bool {
        self.inner
            .as_mut()
            .is_some_and(|schedule| schedule.mark_scheduled(now, invalid_id))
    }
}

impl VectorMemDataTaskSnapshot {
    fn len(&self) -> usize {
        self.snapshot.len()
    }

    fn get(&self, index: usize) -> Box<VectorMemDataTaskLease> {
        VectorMemDataTaskLease::new(self.snapshot.get(index))
    }
}

fn clone_memdata_task(task: &VectorMemDataTaskLease) -> Box<VectorMemDataTaskLease> {
    VectorMemDataTaskLease::new(task.inner.clone())
}

fn new_memdata_task_execution(
    task: &VectorMemDataTaskLease,
) -> Box<VectorMemDataTaskExecutionGuard> {
    Box::new(VectorMemDataTaskExecutionGuard {
        inner: MemDataTaskExecutionGuard::new(
            task.inner
                .clone()
                .expect("execution requires a valid task lease"),
        ),
    })
}

impl VectorMemDataTaskExecutionGuard {
    fn snapshot(&self) -> ffi::VectorMemDataTaskState {
        task_state(self.inner.task())
    }

    fn record_result(&self, err_code: i64) {
        self.inner.task().task().record_result(err_code);
    }

    fn finish_stopped(&mut self) {
        self.inner.finish_stopped();
    }

    fn complete(&mut self, retryable: bool, partition_changed: bool, memory_failure: bool) -> bool {
        self.inner
            .complete(retryable, partition_changed, memory_failure)
    }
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

fn configure_build_helper(helper: &VectorBuildHelper, config: ffi::BuildHelperConfig) -> Status {
    let kind = match config.kind {
        ffi::BuildHelperKind::Flat => BuildHelperKind::Flat,
        ffi::BuildHelperKind::Sq8 => BuildHelperKind::Sq8,
        ffi::BuildHelperKind::Pq => BuildHelperKind::Pq,
        _ => {
            return Status {
                code: Code::InvalidConfiguration,
            };
        }
    };
    status(helper.configure(NativeBuildHelperConfig {
        kind,
        resource_group: config.resource_group,
        lists: config.lists,
        samples_per_list: config.samples_per_list,
        distance: distance(config.distance),
        subspaces: config.subspaces,
        nbits: config.nbits,
        max_threads: config.max_threads,
        memory_limit: config.memory_limit,
        parallel_memory_required: config.parallel_memory_required,
        seed: config.seed,
    }))
}

fn initialize_build_helper(helper: &VectorBuildHelper, dim: usize) -> Status {
    status(helper.initialize(dim))
}

fn append_build_helper(helper: &mut VectorBuildHelper, vector: &[f32]) -> Status {
    status(helper.append(vector))
}

fn build_build_helper(helper: &mut VectorBuildHelper, thread_limit: usize) -> Status {
    status(helper.build(thread_limit))
}

fn build_helper_center(helper: &VectorBuildHelper, index: usize) -> &[f32] {
    helper.center(index).unwrap_or(&[])
}

fn build_helper_sq8_metadata(helper: &VectorBuildHelper, row: usize) -> &[f32] {
    helper.sq8_metadata(row).unwrap_or(&[])
}

impl VectorAdapterLease {
    fn new(inner: Option<Arc<HostLease>>) -> Box<Self> {
        Box::new(Self { inner })
    }

    fn adapter(&self) -> usize {
        self.inner.as_ref().map_or(0, |lease| lease.host())
    }
}

impl VectorIvfCacheLease {
    fn new(inner: Option<Arc<HostLease>>) -> Box<Self> {
        Box::new(Self { inner })
    }

    fn cache_manager(&self) -> usize {
        self.inner.as_ref().map_or(0, |lease| lease.host())
    }

    fn cache_strong_count(&self) -> usize {
        self.inner.as_ref().map_or(0, Arc::strong_count)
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
    Box::new(VectorRuntime::new())
}

impl VectorRuntime {
    fn restart_schedule(&self, status: u8) -> bool {
        ScheduleStatus::from_raw(status).is_some_and(|status| self.schedule.restart(status))
    }

    fn record_schedule_sync_check(&self, sync_received: bool) -> bool {
        self.schedule.record_sync_check(sync_received)
    }

    fn mark_schedule_processing_finished(&self) {
        self.schedule.mark_processing_finished();
    }

    fn schedule_all_finished(&self) -> bool {
        self.schedule.all_finished()
    }

    fn set_schedule_all_finished(&self, value: bool) {
        self.schedule.set_all_finished(value);
    }

    fn schedule_need_memdata_sync(&self) -> bool {
        self.schedule.need_memdata_sync()
    }

    fn schedule_state(&self) -> u8 {
        self.schedule.status() as u8
    }

    fn schedule_snapshot(&self) -> ffi::VectorScheduleSnapshot {
        let snapshot = self.schedule.snapshot();
        ffi::VectorScheduleSnapshot {
            non_memdata_task_cycle: snapshot.non_memdata_task_cycle,
            need_memdata_sync: snapshot.need_memdata_sync,
            task_id: snapshot.task_id,
            need_check: snapshot.need_check,
            all_finished: snapshot.all_finished,
            status: snapshot.status as u8,
        }
    }

    fn add_waiting_memdata_task(&self, tablet_id: u64, table_id: u64) -> bool {
        self.memdata_tasks.add_waiting(tablet_id, table_id)
    }

    fn add_processing_memdata_task(&self, tablet_id: u64, table_id: u64) -> bool {
        self.memdata_tasks.add_processing(tablet_id, table_id)
    }

    fn check_memdata_sync(&self) -> bool {
        let decision = self
            .memdata_tasks
            .check_and_switch(self.schedule.all_finished());
        self.schedule.set_all_finished(decision.all_finished);
        decision.need_sync
    }

    fn memdata_processing_snapshot(&self) -> Box<VectorMemDataTaskSnapshot> {
        Box::new(VectorMemDataTaskSnapshot {
            snapshot: self.memdata_tasks.processing_snapshot(),
        })
    }

    fn memdata_processing_counts(&self) -> ffi::VectorMemDataTaskCounts {
        let counts = self.memdata_tasks.processing_counts();
        ffi::VectorMemDataTaskCounts {
            processing_finished: counts.processing_finished,
            total_count: counts.total_count,
            finished_count: counts.finished_count,
        }
    }

    fn add_async_task(&self, tablet_id: u64, task: usize) -> bool {
        self.async_tasks.insert(
            tablet_id,
            Arc::new(HostLease::new(task, ffi::release_vector_async_task)),
        )
    }

    fn remove_async_task(&self, tablet_id: u64) -> bool {
        self.async_tasks.remove(tablet_id).is_some()
    }

    fn contains_async_task(&self, tablet_id: u64) -> bool {
        self.async_tasks.contains(tablet_id)
    }

    fn clear_async_tasks(&self) {
        self.async_tasks.clear();
    }

    fn async_task_snapshot(&self) -> Box<VectorAsyncTaskSnapshot> {
        Box::new(VectorAsyncTaskSnapshot {
            snapshot: self.async_tasks.snapshot(),
        })
    }

    fn inc_async_processing_task_count(&self) {
        self.async_tasks.inc_processing_task_count();
    }

    fn dec_async_processing_task_count(&self) {
        self.async_tasks.dec_processing_task_count();
    }

    fn async_processing_task_count(&self) -> i64 {
        self.async_tasks.processing_task_count()
    }

    fn set_async_task_stop(&self) {
        self.async_tasks.set_stop();
    }

    fn async_task_is_stopped(&self) -> bool {
        self.async_tasks.is_stop()
    }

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

    fn put_ivf_cache(&self, tablet_id: u64, cache_manager: usize) -> ffi::RegistryCode {
        match self.ivf_caches.insert(
            tablet_id,
            HostLease::new(cache_manager, ffi::release_ivf_cache_manager),
        ) {
            Ok(()) => ffi::RegistryCode::Ok,
            Err(CacheRegistryError::AlreadyExists) => ffi::RegistryCode::AlreadyExists,
        }
    }

    fn get_ivf_cache(&self, tablet_id: u64) -> Box<VectorIvfCacheLease> {
        VectorIvfCacheLease::new(self.ivf_caches.get(tablet_id))
    }

    fn remove_ivf_cache(&self, tablet_id: u64) -> bool {
        self.ivf_caches.remove(tablet_id).is_some()
    }

    fn clear_ivf_caches(&self) {
        self.ivf_caches.clear();
    }

    fn ivf_cache_tablet_ids(&self) -> Vec<u64> {
        self.ivf_caches.tablet_ids()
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

fn new_adapter_maintenance() -> Box<AdapterMaintenance> {
    Box::new(AdapterMaintenance::new())
}

fn lock_adapter_reload(maintenance: &AdapterMaintenance) -> Box<ReloadGuard> {
    Box::new(maintenance.lock_reload())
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

fn cancel_training(resource_group: u64) {
    crate::training_registry::cancel(resource_group);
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
