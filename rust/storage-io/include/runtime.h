/*
 * Copyright (c) 2026 OceanBase.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#pragma once

#include <cstdint>
#include <memory>
#include "rust/cxx.h"

namespace oceanbase::observer { class ObServer; }
namespace oceanbase::standby { class IStandbyLogRound; }
namespace oceanbase::share::schema { class ObMultiVersionSchemaService; }
namespace oceanbase::local { struct Store; struct Schema; }
namespace oceanbase::rootserver { class ObLocalManagementService; }
namespace oceanbase::table_access { struct RuntimeVariableInputs; }

namespace oceanbase::storage_io
{
struct EngineOptions;
enum class StorageRole : uint8_t;
struct StorageReplayProfile;
struct StartupVariables;
struct CatalogStartupFacts;
struct CatalogPublication;
struct StandbyBootstrapSource;
struct StorageStartupFacts;
struct StandbyReplayProgress;
struct CatalogJournalVersions;
struct StorageFormatVersion;
struct BootstrapTelemetryFacts;
struct SchemaRefreshRequests;
struct StandbyLogPoll;

const local::Schema &bootstrap_telemetry_schema() noexcept;
StorageFormatVersion storage_format_version() noexcept;
const local::Schema &deadlock_history_schema(uint32_t &report_time) noexcept;
int32_t read_bootstrap_telemetry_facts(BootstrapTelemetryFacts &facts) noexcept;
bool cached_schema_version(share::schema::ObMultiVersionSchemaService *cache, int64_t &version) noexcept;
int32_t read_replayed_schema_version(share::schema::ObMultiVersionSchemaService *cache, int64_t &version) noexcept;
int32_t read_schema_snapshot_timestamp(share::schema::ObMultiVersionSchemaService *cache,
    int64_t &timestamp) noexcept;
int32_t read_storage_ddl_version(bool bounded, int64_t timestamp, int64_t &version) noexcept;
void refresh_schema_cache(share::schema::ObMultiVersionSchemaService *cache) noexcept;
void release_schema_cache(share::schema::ObMultiVersionSchemaService *cache) noexcept;
void run_standby_log_round(standby::IStandbyLogRound *importer) noexcept;

// Configuration stays in the instance's Rust LocalStore. This handle only
// borrows that store and applies the engine-side effects of the loaded values.
class RuntimeConfiguration
{
public:
  const local::Store &store() const noexcept;
  bool check_engine_parameter(rust::Str name, rust::Str value) const noexcept;
  int32_t prepare_engine(rust::Slice<const uint8_t> ip, uint16_t port) noexcept;
  bool engine_initialized() const noexcept;
  int32_t reload_bloom_filter_threshold(int64_t threshold) noexcept;
  void reload_memory_and_temporary_storage() noexcept;
  int32_t validate_io_threads() const noexcept;
  void set_engine_diagnostics(bool statistics, bool trace_log) noexcept;
  void reload_storage_maintenance() noexcept;
  void reload_storage_cache(int64_t wash_interval) noexcept;
  int32_t resize_data_file() noexcept;
  void set_backtrace_enabled(bool enabled) noexcept;
  int32_t refresh_runtime_resources() noexcept;

private:
  friend class EngineRuntime;
  friend class LockedPrimaryCatalog;
  explicit RuntimeConfiguration(observer::ObServer &engine) noexcept : engine_(engine) {}
  observer::ObServer &engine_;
};

// Borrows the catalog caches and storage services during synchronous startup.
class CatalogServices
{
public:
  bool active() const noexcept;
  bool ready() const noexcept;
  int32_t refresh_schema(bool fast) noexcept;
  int32_t refresh_startup_schema(int64_t timeout_us) noexcept;
  bool writable() const noexcept;
  bool ddl_started() const noexcept;
  int32_t activate_replay_ddl() noexcept;
  int32_t initialize_id_cache() noexcept;
  void mark_ready() noexcept;

private:
  friend class EngineRuntime;
  friend class LockedPrimaryCatalog;
  CatalogServices(rootserver::ObLocalManagementService &service,
      share::schema::ObMultiVersionSchemaService &schema) noexcept : service_(service), schema_(schema) {}
  rootserver::ObLocalManagementService &service_;
  share::schema::ObMultiVersionSchemaService &schema_;
};

// Valid only while the caller holds the engine's bootstrap latch.
class LockedPrimaryCatalog
{
public:
  int32_t seed_catalog(CatalogJournalVersions &journal) noexcept;
  CatalogServices &services() noexcept { return services_; }
  void finish_catalog_bootstrap() noexcept;
  int32_t clear_bootstrap_mode() noexcept;
  bool ddl_available() const noexcept;
  int32_t allocate_revision(int64_t &revision) noexcept;
  int32_t refresh_catalog_once() noexcept;
  int32_t confirmed_catalog_version(int64_t &refreshed) const noexcept;
  RuntimeConfiguration &configuration() noexcept { return configuration_; }

private:
  friend class PrimaryCatalogBootstrap;
  LockedPrimaryCatalog(rootserver::ObLocalManagementService &service, observer::ObServer &engine,
      const table_access::RuntimeVariableInputs &variables) noexcept;
  rootserver::ObLocalManagementService &service_;
  share::schema::ObMultiVersionSchemaService &schema_;
  const table_access::RuntimeVariableInputs &variables_;
  RuntimeConfiguration configuration_;
  CatalogServices services_;
};

// Borrowed only for the synchronous primary bootstrap callback on the startup thread.
class PrimaryCatalogBootstrap
{
public:
  int32_t create_log_stream() noexcept;
  int32_t with_catalog_lock(rust::Fn<int32_t(LockedPrimaryCatalog &)> publish) noexcept;

private:
  friend class EngineRuntime;
  PrimaryCatalogBootstrap(observer::ObServer &engine,
      const table_access::RuntimeVariableInputs &variables) noexcept;
  observer::ObServer &engine_;
  const table_access::RuntimeVariableInputs &variables_;
};

// Scoped to the synchronous Rust startup coordinator. The engine owns the
// catalog latch, the configuration store and physical bootstrap operations.
class StartupCatalog
{
public:
  int32_t open_catalog_storage() noexcept;
  CatalogStartupFacts facts() const noexcept;
  const local::Store &store() const noexcept;
  PrimaryCatalogBootstrap &primary() noexcept { return primary_; }
  int32_t activate_storage_role() noexcept;
  int32_t copy_standby_catalog(rust::Slice<const uint8_t> source_ip, uint16_t port,
      uint64_t &source_end) noexcept;
  int32_t commit_bootstrap_metadata() noexcept;

private:
  friend class EngineRuntime;
  StartupCatalog(observer::ObServer &engine, PrimaryCatalogBootstrap &primary) noexcept
      : engine_(engine), primary_(primary)
  {}
  observer::ObServer &engine_;
  PrimaryCatalogBootstrap &primary_;
};

// A process owns one physical runtime. Keep this handle on its startup thread.
class EngineRuntime
{
public:
  ~EngineRuntime();
  int32_t configure(const EngineOptions &options,
      rust::Fn<int32_t()> start_logger,
      rust::Fn<int32_t(const EngineOptions &, RuntimeConfiguration &)> configure_instance) noexcept;
  StorageStartupFacts startup_facts() const noexcept;
  int32_t open(StorageRole role, bool initialize, const StartupVariables &variables,
      rust::Fn<void()> prepare_log_output, const SchemaRefreshRequests &schema_requests,
      const StandbyLogPoll &standby_log_poll) noexcept;
  share::schema::ObMultiVersionSchemaService *schema_maintenance_cache() const noexcept;
  int32_t recover(StorageRole boot_role,
      rust::Fn<int32_t(const local::Store &, StorageRole, bool, StorageReplayProfile &)>
          select_replay_profile, StorageReplayProfile &profile) noexcept;
  int32_t publish_catalog(const StartupVariables &variables, StorageRole boot_role,
      rust::Fn<int32_t(StorageRole, StartupCatalog &, const StandbyBootstrapSource &, CatalogPublication &)> publish,
      const StandbyBootstrapSource &bootstrap_source,
      CatalogPublication &publication) noexcept;
  int32_t attach_standby_log_poll() noexcept;
  int32_t start_replay_wait(rust::Fn<int32_t(RuntimeConfiguration &)> reload_engine,
      rust::Fn<int32_t(const local::Store &)> reload_snapshot) noexcept;
  bool runtime_synced() const noexcept;
  int32_t wait_for_replay() noexcept;
  const local::Store &role_store() const noexcept;
  int32_t prepare_promotion_replay(uint64_t cutover_scn, int64_t deadline_us) noexcept;
  int32_t prepare_primary_storage(int64_t deadline_us) noexcept;
  int32_t after_promotion_commit() noexcept;
  int32_t publish_primary_storage() noexcept;
  int32_t read_startup_replay(StandbyReplayProgress &progress) const noexcept;
  int32_t finish_startup_replay() noexcept;
  int32_t check_read_clock(bool &readable) const noexcept;
  int32_t start_catalog_services(rust::Fn<int32_t(CatalogServices &)> initialize) noexcept;
  bool in_recovery() const noexcept;
  int32_t read_catalog_progress(int64_t &baseline, int64_t &refreshed) const noexcept;
  int32_t publish_catalog_baseline(int64_t version, int64_t &published) noexcept;
  int32_t refresh_timezone_cache() noexcept;
  int32_t erase_deadlock_history(int64_t cutoff, int64_t limit) noexcept;
  int32_t finish_startup() noexcept;
  int32_t configure_replication_listener(bool enabled) noexcept;
  int32_t close() noexcept;

private:
  struct State;
  explicit EngineRuntime(std::unique_ptr<State> state) noexcept;
  friend std::unique_ptr<EngineRuntime> new_engine_runtime() noexcept;
  std::unique_ptr<State> state_;
};

std::unique_ptr<EngineRuntime> new_engine_runtime() noexcept;
// Called by the joined Rust maintenance worker while the engine is open.
int32_t run_persisted_ddl_recovery() noexcept;
} // namespace oceanbase::storage_io
