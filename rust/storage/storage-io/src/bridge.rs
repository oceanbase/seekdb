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

mod named;
use named::{new_named_file, new_named_owner, NamedFile, NamedOwnerHandle};
mod blocks;
mod statistics;
use statistics::{
    metric_integer, metric_mbps, new_statistics_snapshot, StatisticsHandle,
    StatisticsSnapshot,
};
mod requests;
mod maintenance;
mod schema_maintenance;
mod standby_log_poll;
pub use standby_log_poll::StandbyLogPoll;
pub use schema_maintenance::{SchemaMaintenanceWorker, SchemaRefreshRequests};
use maintenance::{
    quiesce_compaction_freezes, request_compaction_freeze, start_memstore_maintenance,
    stop_memstore_maintenance, submit_local_freeze, submit_memstore_freeze,
};
use crate::Request;
use blocks::{new_block_group, new_block_owner, BlockGroupHandle, BlockOwner};
pub use ffi::RequestOptions;
use file_io::toggle_worker_fault_delay;
pub use requests::{new_service_handle, ServiceHandle};
use requests::activate_primary_redo;
use crate::startup_layout::probe_startup_layout;

#[allow(clippy::needless_lifetimes, reason = "CXX requires an explicit lifetime for the borrowed callback result")]
#[cxx::bridge(namespace = "oceanbase::storage_io")]
pub mod ffi {
    struct EngineSetting {
        name: String,
        value: String,
    }

    struct CatalogJournalVersions {
        data_version: i64,
        index_version: i64,
    }

    struct StorageFormatVersion {
        major: u32,
        minor: u16,
        major_patch: u8,
        minor_patch: u8,
    }

    struct BootstrapTelemetryFacts {
        instance_id: String,
        server_version: String,
        os: String,
        os_version: String,
        cpu: String,
        host_hash: String,
        host_cpus: i64,
        instance_cpus: i64,
        host_memory: String,
        memory_limit: String,
        log_disk: String,
        data_file: String,
    }

    struct EngineOptions {
        data_dir: Vec<u8>,
        redo_dir: Vec<u8>,
        log_level: String,
        port: u16,
        ipv6: bool,
        embedded: bool,
        parameters: Vec<EngineSetting>,
    }

    #[repr(u8)]
    enum StorageRole {
        Primary,
        Standby,
    }

    #[repr(u8)]
    enum ReplayRole {
        Primary,
        Standby,
        Restore,
    }

    struct StorageReplayProfile {
        role: ReplayRole,
        resume_promotion: bool,
    }

    struct CatalogStartupFacts {
        needs_bootstrap: bool,
        empty_redo: bool,
        standby: bool,
        standby_supported: bool,
        embedded: bool,
    }

    struct CatalogPublication {
        has_standby_target: bool,
        standby_target: u64,
        initialized_during_bootstrap: bool,
    }

    #[derive(Clone, Copy, Default)]
    struct StandbyBootstrapSource {
        ip: [u8; 16],
        ipv6: bool,
        port: u16,
    }

    struct StorageStartupFacts {
        block_directory: String,
        block_file: String,
        standby_supported: bool,
    }

    #[derive(Default)]
    struct StandbyReplayProgress {
        has_end: bool,
        end_scn: u64,
        has_replayed: bool,
        replayed_scn: u64,
    }

    struct StartupVariables {
        collation: i64,
        defaults: Vec<StartupVariable>,
        overrides: Vec<StartupVariable>,
    }

    struct StartupVariable {
        name: String,
        value: Vec<u8>,
    }

    enum MemstoreFreezeKind {
        Major,
        TransactionData,
        MultiDataSource,
    }

    enum FreezeSubmission {
        Accepted,
        Busy,
        Offline,
    }

    enum StartupCapacityStatus {
        Ready,
        Invalid,
        RedoTooSmall,
    }

    struct StartupCapacity {
        status: StartupCapacityStatus,
        bytes: i64,
        percent: i64,
    }

    enum StartupLayoutMode {
        Initialize,
        Recover,
        Inconsistent,
        IoFailure,
    }

    struct StartupLayoutProbe {
        mode: StartupLayoutMode,
        data_file_exists: bool,
        redo_empty: bool,
        message: String,
    }
    #[derive(Default)]
    struct NamedStats {
        phase: u8,
        committed: u64,
        charged: u64,
        capacity: u64,
        leases: usize,
        pending: usize,
        active: usize,
        error: i32,
    }
    struct CompletionRatesDto {
        error: i32,
        average_bytes: f64,
        iops: f64,
        bytes_per_second: i64,
        total_us: i64,
    }

    struct Metric {
        error: i32,
        value: i64,
    }

    enum HeaderStatus {
        Ok,
        InvalidArgument,
        InvalidData,
        ChecksumMismatch,
    }

    struct RuntimeConfig {
        server_memory_bytes: u64,
        io_buffer_bytes: u64,
        request_limit: usize,
        callback_threads: usize,
        statistics_lanes: usize,
    }

    struct PrimaryRedoStartup {
        engine_error: i32,
        recovered: bool,
        bytes: i64,
    }

    enum BlockCode {
        Ok,
        InvalidArgument,
        InvalidHeader,
        ChecksumMismatch,
        NotAllocated,
        StaleBlock,
        GenerationExhausted,
        MarkingAborted,
        Exhausted,
        IoError,
        Memory,
        NotOpen,
        AlreadyOpen,
    }

    struct BlockStatus {
        code: BlockCode,
        error: i32,
        os_error: i32,
    }

    struct BlockOptions {
        block_size: u64,
        initial_size: u64,
        initial_percentage: u8,
        reserved_bytes: u64,
        punch_holes: bool,
    }

    #[derive(Clone, Copy)]
    struct BlockAddress {
        index: u64,
        generation: u64,
    }

    enum BlockKind {
        Metadata,
        Data,
    }

    struct BlockMember {
        address: BlockAddress,
        kind: BlockKind,
    }

    #[derive(Clone)]
    struct BlockFailure {
        address: BlockAddress,
        third_id: i64,
        error_type: i64,
        observed_us: i64,
        file: Vec<u8>,
        message: Vec<u8>,
    }

    struct BlockRead {
        request: Box<Request>,
        hold: Box<BlockGroupHandle>,
    }

    struct BlockGrowth {
        max_bytes: u64,
        next_bytes: u64,
        reserved_bytes: u64,
    }

    struct BlockOpenResult {
        status: BlockStatus,
        primary_error: FsError,
        sync: DirectorySyncResult,
        sync_path: Vec<u8>,
        cleanup_close: FsError,
        cleanup_remove: FsError,
        cleanup_sync: DirectorySyncResult,
        directory_summary: DirectorySyncSummary,
    }

    struct BlockAllocation {
        status: BlockStatus,
        address: BlockAddress,
        hold: Box<BlockGroupHandle>,
    }

    struct BlockStats {
        ready: bool,
        block_size: u64,
        capacity: u64,
        total_blocks: u64,
        free_blocks: u64,
        pending_release_blocks: u64,
        reclamation_failures: u64,
        published_data_blocks: u64,
        published_metadata_blocks: u64,
    }

    enum RequestMode {
        Read,
        Write,
    }

    struct ExecutionOptions {
        worker_threads: usize,
        max_depth: usize,
    }

    struct RequestOptions {
        worker_required: bool,
        mode: RequestMode,
        offset: u64,
        length: usize,
        timeout_us: i64,
        deadline_before_start: bool,
        statistics_lane: usize,
        worker_fault: i32,
    }

    enum CompletionCode {
        Empty,
        Complete,
        ShortIo,
        IncompleteEnvelope,
        IoError,
        Cancelled,
        TimedOut,
        Shutdown,
    }

    struct CompletionInfo {
        code: CompletionCode,
        id: u64,
        tag: u64,
        transferred: usize,
        error: i32,
        os_error: i32,
        callback_error: i32,
        has_buffer: bool,
        physical_attempts: u64,
        raw_depth: usize,
        effective_depth: usize,
    }

    unsafe extern "C++" {
        include!("rust/storage/storage-io/include/maintenance.h");

        fn run_memstore_freeze(kind: MemstoreFreezeKind, proposed_scn: i64);
        fn run_local_freeze(generation: u64, log_stream: bool);
        fn freeze_compaction_memstores() -> i32;
    }

    unsafe extern "C++" {
        include!("rust/storage/storage-io/include/runtime.h");
        include!("rust/local.h");

        type EngineRuntime;
        #[namespace = "oceanbase::standby"]
        type IStandbyLogRound;
        type PrimaryCatalogBootstrap;
        type StartupCatalog;
        type CatalogServices;
        type RuntimeConfiguration;
        #[namespace = "oceanbase::share::schema"]
        type ObMultiVersionSchemaService;
        #[namespace = "oceanbase::local"]
        type Store = local::Store;
        #[namespace = "oceanbase::local"]
        type Schema = local::telemetry::SchemaDescriptor;
        fn deadlock_history_schema(report_time: &mut u32) -> &'static Schema;
        fn bootstrap_telemetry_schema() -> &'static Schema;
        fn read_bootstrap_telemetry_facts(facts: &mut BootstrapTelemetryFacts) -> i32;
        fn new_engine_runtime() -> UniquePtr<EngineRuntime>;
        fn configure(
            self: Pin<&mut EngineRuntime>,
            options: &EngineOptions,
            start_logger: fn() -> i32,
            configure_instance: fn(&EngineOptions, Pin<&mut RuntimeConfiguration>) -> i32,
        ) -> i32;
        fn startup_facts(self: &EngineRuntime) -> StorageStartupFacts;
        fn store(self: &RuntimeConfiguration) -> &Store;
        fn check_engine_parameter(self: &RuntimeConfiguration, name: &str, value: &str) -> bool;
        fn prepare_engine(self: Pin<&mut RuntimeConfiguration>, ip: &[u8], port: u16) -> i32;
        fn engine_initialized(self: &RuntimeConfiguration) -> bool;
        fn reload_bloom_filter_threshold(self: Pin<&mut RuntimeConfiguration>, threshold: i64) -> i32;
        fn reload_memory_and_temporary_storage(self: Pin<&mut RuntimeConfiguration>);
        fn validate_io_threads(self: &RuntimeConfiguration) -> i32;
        fn set_engine_diagnostics(self: Pin<&mut RuntimeConfiguration>, statistics: bool, trace_log: bool);
        fn reload_storage_maintenance(self: Pin<&mut RuntimeConfiguration>);
        fn reload_storage_cache(self: Pin<&mut RuntimeConfiguration>, wash_interval: i64);
        fn resize_data_file(self: Pin<&mut RuntimeConfiguration>) -> i32;
        fn set_backtrace_enabled(self: Pin<&mut RuntimeConfiguration>, enabled: bool);
        fn refresh_runtime_resources(self: Pin<&mut RuntimeConfiguration>) -> i32;
        fn open(
            self: Pin<&mut EngineRuntime>,
            role: StorageRole,
            initialize: bool,
            variables: &StartupVariables,
            prepare_log_output: fn(),
            schema_requests: &SchemaRefreshRequests,
            standby_log_poll: &StandbyLogPoll,
        ) -> i32;
        unsafe fn run_standby_log_round(importer: *mut IStandbyLogRound);
        fn schema_maintenance_cache(self: &EngineRuntime) -> *mut ObMultiVersionSchemaService;
        unsafe fn cached_schema_version(cache: *mut ObMultiVersionSchemaService, version: &mut i64) -> bool;
        unsafe fn read_schema_snapshot_timestamp(
            cache: *mut ObMultiVersionSchemaService,
            timestamp: &mut i64,
        ) -> i32;
        fn read_storage_ddl_version(bounded: bool, timestamp: i64, version: &mut i64) -> i32;
        unsafe fn refresh_schema_cache(cache: *mut ObMultiVersionSchemaService);
        unsafe fn release_schema_cache(cache: *mut ObMultiVersionSchemaService);
        fn recover(
            self: Pin<&mut EngineRuntime>,
            boot_role: StorageRole,
            select_replay_profile: fn(&Store, StorageRole, bool, &mut StorageReplayProfile) -> i32,
            profile: &mut StorageReplayProfile,
        ) -> i32;
        fn publish_catalog(
            self: Pin<&mut EngineRuntime>,
            variables: &StartupVariables,
            boot_role: StorageRole,
            publish: fn(
                StorageRole,
                Pin<&mut StartupCatalog>,
                &StandbyBootstrapSource,
                &mut CatalogPublication,
            ) -> i32,
            bootstrap_source: &StandbyBootstrapSource,
            publication: &mut CatalogPublication,
        ) -> i32;
        fn facts(self: &StartupCatalog) -> CatalogStartupFacts;
        fn store(self: &StartupCatalog) -> &Store;
        fn primary(self: Pin<&mut StartupCatalog>) -> Pin<&mut PrimaryCatalogBootstrap>;
        fn activate_storage_role(self: Pin<&mut StartupCatalog>) -> i32;
        fn copy_standby_catalog(
            self: Pin<&mut StartupCatalog>,
            source_ip: &[u8],
            port: u16,
            source_end: &mut u64,
        ) -> i32;
        fn commit_bootstrap_metadata(self: Pin<&mut StartupCatalog>) -> i32;
        fn create_log_stream(self: Pin<&mut PrimaryCatalogBootstrap>) -> i32;
        fn seed_catalog(
            self: Pin<&mut PrimaryCatalogBootstrap>,
            journal: &mut CatalogJournalVersions,
        ) -> i32;
        fn services(self: Pin<&mut PrimaryCatalogBootstrap>) -> Pin<&mut CatalogServices>;
        fn clear_bootstrap_mode(self: Pin<&mut PrimaryCatalogBootstrap>) -> i32;
        fn storage_format_version() -> StorageFormatVersion;
        fn refresh_startup_schema(self: Pin<&mut CatalogServices>, timeout_us: i64) -> i32;
        fn writable(self: &CatalogServices) -> bool;
        fn allocate_revision(self: Pin<&mut PrimaryCatalogBootstrap>, revision: &mut i64) -> i32;
        fn refresh_catalog_once(self: Pin<&mut PrimaryCatalogBootstrap>) -> i32;
        fn confirmed_catalog_version(self: &PrimaryCatalogBootstrap, refreshed: &mut i64) -> i32;
        fn configuration(self: Pin<&mut PrimaryCatalogBootstrap>) -> Pin<&mut RuntimeConfiguration>;
        fn attach_standby_log_poll(self: Pin<&mut EngineRuntime>) -> i32;
        fn start_replay_wait(
            self: Pin<&mut EngineRuntime>,
            reload_engine: fn(Pin<&mut RuntimeConfiguration>) -> i32,
            reload_snapshot: fn(&Store) -> i32,
        ) -> i32;
        fn runtime_synced(self: &EngineRuntime) -> bool;
        fn role_store(self: &EngineRuntime) -> &Store;
        fn prepare_promotion_replay(
            self: Pin<&mut EngineRuntime>,
            cutover_scn: u64,
            deadline_us: i64,
        ) -> i32;
        fn prepare_primary_storage(self: Pin<&mut EngineRuntime>, deadline_us: i64) -> i32;
        fn after_promotion_commit(self: Pin<&mut EngineRuntime>) -> i32;
        fn publish_primary_storage(self: Pin<&mut EngineRuntime>) -> i32;
        fn read_startup_replay(self: &EngineRuntime, progress: &mut StandbyReplayProgress) -> i32;
        fn finish_startup_replay(self: Pin<&mut EngineRuntime>) -> i32;
        fn check_read_clock(self: &EngineRuntime, readable: &mut bool) -> i32;
        fn start_catalog_services(
            self: Pin<&mut EngineRuntime>,
            initialize: fn(Pin<&mut CatalogServices>) -> i32,
        ) -> i32;
        fn in_recovery(self: &EngineRuntime) -> bool;
        fn read_catalog_progress(self: &EngineRuntime, baseline: &mut i64, refreshed: &mut i64) -> i32;
        fn publish_catalog_baseline(
            self: Pin<&mut EngineRuntime>, version: i64, published: &mut i64,
        ) -> i32;
        fn refresh_timezone_cache(self: Pin<&mut EngineRuntime>) -> i32;
        fn erase_deadlock_history(self: Pin<&mut EngineRuntime>, cutoff: i64, limit: i64) -> i32;
        fn finish_startup(self: Pin<&mut EngineRuntime>) -> i32;
        fn configure_replication_listener(self: Pin<&mut EngineRuntime>, enabled: bool) -> i32;
        fn close(self: Pin<&mut EngineRuntime>) -> i32;
    }

    unsafe extern "C++" {
        include!("rust/file_io.h");
        #[namespace = "oceanbase::file_io"]
        type FsError = file_io::bridge::ffi::FsError;
        #[namespace = "oceanbase::file_io"]
        type DirectorySyncResult = file_io::bridge::ffi::DirectorySyncResult;
        #[namespace = "oceanbase::file_io"]
        type DirectorySyncSummary = file_io::bridge::ffi::DirectorySyncSummary;
        #[namespace = "oceanbase::file_io"]
        type DirectoryHandle = file_io::bridge::DirectoryHandle;
        #[namespace = "oceanbase::file_io"]
        #[namespace = "oceanbase::file_io"]
        type IoResult = file_io::bridge::ffi::IoResult;
    }

    unsafe extern "C++" {
        include!("rust/storage/storage-io/include/callback_adapter.h");
        include!("rust/storage/storage-io/include/physical_files.h");
        type CallbackAdapter;
        fn process(self: Pin<&mut CallbackAdapter>, bytes: &[u8]) -> Result<i32>;
        #[namespace = "oceanbase::storage"]
        type ObIServerRuntime;
        #[namespace = "oceanbase::logservice"]
        type ObServerLogBlockMgr;
        fn recovered_redo_capacity(runtime: Pin<&mut ObIServerRuntime>) -> PrimaryRedoStartup;
        fn start_primary_redo_pool(pool: Pin<&mut ObServerLogBlockMgr>, bytes: i64) -> i32;
    }

    extern "Rust" {
        type StandbyLogPoll;
        fn clone_handle(self: &StandbyLogPoll) -> Box<StandbyLogPoll>;
        unsafe fn start(self: &StandbyLogPoll, importer: *mut IStandbyLogRound) -> bool;
        fn stop(self: &StandbyLogPoll) -> bool;

        type SchemaRefreshRequests;
        fn clone_handle(self: &SchemaRefreshRequests) -> Box<SchemaRefreshRequests>;
        fn request_refresh(self: &SchemaRefreshRequests, version: i64) -> bool;
        fn start_standby_refresh(self: &SchemaRefreshRequests) -> bool;
        fn stop_standby_refresh(self: &SchemaRefreshRequests);
        fn wait_standby_refresh(self: &SchemaRefreshRequests);

        fn probe_startup_layout(data_file: &[u8], redo_dir: &[u8]) -> StartupLayoutProbe;
        fn plan_startup_capacity(
            redo: bool,
            usable: i64,
            available: i64,
            shared_volume: bool,
            requested_bytes: i64,
            requested_percent: i64,
            minimum_automatic_redo: u64,
        ) -> StartupCapacity;
        type StatisticsHandle;
        type StatisticsSnapshot;
        fn new_statistics_snapshot() -> Box<StatisticsSnapshot>;
        fn statistics_snapshot(
            self: &StatisticsHandle,
            now_us: i64,
            output: &mut StatisticsSnapshot,
        ) -> i32;
        fn statistics_at(self: &StatisticsSnapshot, lane: usize) -> CompletionRatesDto;

        fn toggle_worker_fault_delay();
        fn encode_block_header(block_size: u64, page: &mut [u8]) -> HeaderStatus;
        fn validate_block_header(block_size: u64, page: &[u8]) -> HeaderStatus;

        type NamedOwnerHandle;
        fn new_named_owner() -> Box<NamedOwnerHandle>;
        fn begin_named_inventory(
            self: &mut NamedOwnerHandle,
            service: &ServiceHandle,
            directory: &[u8],
            capacity: u64,
            execution: &ExecutionOptions,
        ) -> i32;
        fn named_owner_replaceable(self: &NamedOwnerHandle) -> bool;
        fn close_named_owner(self: &NamedOwnerHandle) -> i32;
        fn validate_named_workers(self: &NamedOwnerHandle, configured: usize) -> i32;
        fn select_named_candidate(
            self: &NamedOwnerHandle,
            parent: &DirectoryHandle,
            name: &[u8],
            extent: u64,
            id: &mut u64,
            length: &mut u64,
        ) -> i32;
        fn repair_named_candidate(self: &NamedOwnerHandle, id: u64) -> i32;
        fn admit_named_candidate(self: &NamedOwnerHandle, id: u64) -> i32;
        fn finish_named_inventory(self: &NamedOwnerHandle) -> i32;
        fn create_and_publish_named_file(
            self: &NamedOwnerHandle,
            parent: &DirectoryHandle,
            name: &[u8],
            destination: &[u8],
            extent: u64,
            accept_moved_identity: bool,
        ) -> i32;
        fn remove_named_file(
            self: &NamedOwnerHandle,
            parent: &DirectoryHandle,
            name: &[u8],
            required: bool,
        ) -> i32;
        fn rename_named_file(
            self: &NamedOwnerHandle,
            parent: &DirectoryHandle,
            old: &[u8],
            new_name: &[u8],
            accept_moved_identity: bool,
        ) -> i32;
        fn create_named_directory(
            self: &NamedOwnerHandle,
            parent: &DirectoryHandle,
            name: &[u8],
            mode: u32,
        ) -> i32;
        fn rename_named_directory(
            self: &NamedOwnerHandle,
            parent: &DirectoryHandle,
            old: &[u8],
            new_name: &[u8],
            accept_moved_identity: bool,
        ) -> i32;
        fn remove_named_directory(
            self: &NamedOwnerHandle,
            parent: &DirectoryHandle,
            name: &[u8],
        ) -> i32;
        fn set_named_capacity(self: &NamedOwnerHandle, capacity: u64) -> i32;
        fn named_stats(self: &NamedOwnerHandle) -> NamedStats;
        type NamedFile;
        fn new_named_file() -> Box<NamedFile>;
        fn open_named_file(
            self: &NamedOwnerHandle,
            path: &[u8],
            read_only: bool,
            file: &mut NamedFile,
        ) -> i32;
        fn submit_named(
            self: &NamedFile,
            options: &RequestOptions,
            bytes: &[u8],
            callback: UniquePtr<CallbackAdapter>,
        ) -> Box<Request>;
        fn read_named(self: &NamedFile, bytes: &mut [u8], offset: u64) -> IoResult;
        fn resize_named(self: &NamedFile, length: u64) -> i32;
        type BlockGroupHandle;
        fn new_block_group() -> Box<BlockGroupHandle>;
        fn set_published(self: &BlockGroupHandle, published: bool);
        type BlockOwner;
        fn new_block_owner() -> Box<BlockOwner>;
        fn open_blocks(self: &BlockOwner, path: &[u8], options: &BlockOptions) -> BlockOpenResult;
        fn close_blocks(self: &BlockOwner) -> i32;
        fn prepare_blocks(
            self: &BlockOwner,
            service: &ServiceHandle,
            directory: &[u8],
            execution: &ExecutionOptions,
        ) -> i32;
        fn validate_block_workers(self: &BlockOwner, configured: usize) -> i32;
        fn submit_block(
            self: &BlockOwner,
            id: BlockAddress,
            options: &RequestOptions,
            bytes: &[u8],
            callback: UniquePtr<CallbackAdapter>,
        ) -> Box<Request>;
        fn submit_block_read(
            self: &BlockOwner,
            id: BlockAddress,
            options: &RequestOptions,
            callback: UniquePtr<CallbackAdapter>,
        ) -> BlockRead;
        fn hold_blocks(
            self: &BlockOwner,
            members: &[BlockMember],
            out: &mut BlockGroupHandle,
        ) -> BlockStatus;
        fn allocate_held_block(self: &BlockOwner, policy: &BlockGrowth) -> BlockAllocation;
        fn block_live(self: &BlockOwner, address: BlockAddress) -> bool;
        fn record_block_failure(self: &BlockOwner, failure: BlockFailure) -> BlockStatus;
        fn block_failures(self: &BlockOwner) -> Vec<BlockFailure>;
        fn finish_marking(self: &BlockOwner) -> BlockStatus;
        fn sync_blocks(self: &BlockOwner) -> BlockStatus;
        fn resize_blocks(
            self: &BlockOwner,
            bytes: u64,
            percentage: u8,
            reserved_bytes: u64,
        ) -> BlockStatus;
        fn maximum_block_capacity(
            self: &BlockOwner,
            max_bytes: u64,
            reserved_bytes: u64,
            out: &mut u64,
        ) -> BlockStatus;
        fn check_block_space(
            self: &BlockOwner,
            required_bytes: u64,
            max_bytes: u64,
            reserved_bytes: u64,
            limit_percent: u8,
        ) -> BlockStatus;
        fn block_stats(self: &BlockOwner, stats: &mut BlockStats) -> BlockStatus;
        fn metric_integer(value: f64) -> Metric;
        fn metric_mbps(iops: i64, size: i64) -> Metric;
        type ServiceHandle;
        type Request;
        fn start_memstore_maintenance() -> bool;
        fn stop_memstore_maintenance() -> bool;
        fn request_compaction_freeze() -> i32;
        fn quiesce_compaction_freezes();
        fn submit_memstore_freeze(kind: MemstoreFreezeKind, proposed_scn: i64) -> FreezeSubmission;
        fn submit_local_freeze(generation: u64, log_stream: bool) -> FreezeSubmission;
        fn new_service_handle() -> Box<ServiceHandle>;
        fn prepare_service(self: &ServiceHandle, config: &RuntimeConfig) -> i32;
        fn activate_service(self: &ServiceHandle) -> i32;
        fn activate_primary_redo(
            pool: Pin<&mut ObServerLogBlockMgr>,
            runtime: Pin<&mut ObIServerRuntime>,
            configured: i64,
            prepared: i64,
        ) -> PrimaryRedoStartup;
        fn configure_resources(
            self: &ServiceHandle,
            server_memory_bytes: u64,
            io_buffer_bytes: u64,
            callback_threads: usize,
        ) -> i32;
        fn stop_service(self: &ServiceHandle);
        fn shutdown_service(self: &ServiceHandle) -> i32;
        fn clone_handle(self: &Request) -> Box<Request>;
        fn submission_error(self: &Request) -> i32;
        #[rust_name = "cancel_for_ffi"]
        fn request_cancel(self: &Request) -> bool;
        fn is_finished(self: &Request) -> bool;
        #[rust_name = "wait_micros"]
        fn wait(self: &Request, timeout_us: u64) -> i32;
        fn result(self: &Request) -> CompletionInfo;
        fn data(self: &Request) -> &[u8];
        fn data_size(self: &Request) -> usize;
        fn has_callback_output(self: &Request) -> bool;
        // The C++ borrower must retain its Request for the lifetime of this reference.
        unsafe fn callback_output<'a>(self: &'a Request) -> Result<&'a CallbackAdapter>;
        fn elapsed_us(self: &Request) -> i64;
        fn statistics_handle(self: &ServiceHandle) -> Box<StatisticsHandle>;
    }
}

fn status(result: Result<(), crate::BlockError>) -> ffi::HeaderStatus {
    match result {
        Ok(()) => ffi::HeaderStatus::Ok,
        Err(crate::BlockError::ChecksumMismatch) => ffi::HeaderStatus::ChecksumMismatch,
        Err(crate::BlockError::InvalidInput(_)) => ffi::HeaderStatus::InvalidArgument,
        Err(_) => ffi::HeaderStatus::InvalidData,
    }
}

fn encode_block_header(block_size: u64, page: &mut [u8]) -> ffi::HeaderStatus {
    status(crate::encode_block_header(block_size, page))
}

fn validate_block_header(block_size: u64, page: &[u8]) -> ffi::HeaderStatus {
    status(crate::validate_block_header(block_size, page))
}

fn plan_startup_capacity(
    redo: bool,
    usable: i64,
    available: i64,
    shared_volume: bool,
    requested_bytes: i64,
    requested_percent: i64,
    minimum_automatic_redo: u64,
) -> ffi::StartupCapacity {
    use crate::{FileSize, StartupDisk, StartupDiskError, startup_disk_budget};
    use ffi::{StartupCapacity, StartupCapacityStatus as Status};

    let disk = if redo {
        StartupDisk::Redo { minimum_automatic_bytes: minimum_automatic_redo }
    } else {
        StartupDisk::Data
    };
    let plan = || {
        let space = file_io::UsableSpace {
            total: u64::try_from(usable).map_err(|_| StartupDiskError::InvalidMeasurement)?,
            available: u64::try_from(available).map_err(|_| StartupDiskError::InvalidMeasurement)?,
        };
        let requested = if requested_bytes > 0 {
            Some(FileSize::Bytes(requested_bytes as u64))
        } else if requested_percent > 0 {
            let percent = u8::try_from(requested_percent).map_err(|_| StartupDiskError::InvalidPercent)?;
            Some(FileSize::DiskPercentage(percent))
        } else {
            None
        };
        startup_disk_budget(disk, space, shared_volume, requested)
    };
    match plan() {
        Ok(budget) => StartupCapacity {
            status: Status::Ready,
            bytes: budget.bytes as i64,
            percent: i64::from(budget.percent.unwrap_or(0)),
        },
        Err(error) => StartupCapacity {
            status: if error == StartupDiskError::InsufficientRedoCapacity {
                Status::RedoTooSmall
            } else {
                Status::Invalid
            },
            bytes: 0,
            percent: 0,
        },
    }
}
