/*
 * Copyright (c) 2025 OceanBase.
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

#define USING_LOG_PREFIX SERVER

#include "lib/file/path_operations.h"
#include "share/ob_debug_sync.h"
#include "share/io_request.h"
#include "rust/config.h"
#include "rust/runtime/config/config_checkers.h"
#include <new>
#include "rust/startup_config.h"
#ifndef _WIN32
#include <unistd.h>
#include "share/rc/ob_server_runtime.h"
#include <fcntl.h>
#include <sys/file.h>
#else
#include <windows.h>
#include <direct.h>
#endif
#include <thread>
#include <cstdio>
#include "common/ob_timeout_ctx.h"
#include "common/ob_version_def.h"
#include "common/wide_integer/ob_wide_integer.h"
#include "observer/ob_server.h"
#include "rootserver/ob_bootstrap.h"
#include "share/inner_table/ob_load_inner_table_schema.h"
#include "share/ob_core_table_cells.h"
#include "lib/alloc/alloc_func.h"
#include "lib/allocator/ob_jemalloc.h"
#include "lib/allocator/page_arena.h"
#include "lib/charset/ob_charset.h"
#include "lib/cpu/ob_cpu_topology.h"
#include "share/ob_autoincrement_service.h"
#include "observer/ob_req_time_service.h"
#include "observer/omt/ob_ai_service.h"
#include "observer/ai_service/ob_ai_service_executor.h"
#include "storage/lob/ob_lob_manager.h"
#include "storage/compaction/ob_freeze_info_mgr.h"
#include "share/ob_freeze_info_proxy.h"
namespace oceanbase { namespace observer { common::ObILobReadService * ObServer::lob_read_service() { return mods_lob_manager_; } } }
#include "share/ob_local_ddl_serial_call.h"
#include "rootserver/ddl_task/ob_ddl_task.h"
#include "lib/ob_running_mode.h"
#include "lib/task/ob_timer_monitor.h"
#include "lib/task/ob_timer_service.h" // ObTimerService
#include "lib/time/ob_tsc_timestamp.h"
#include "lib/trace/ob_trace.h"
#include "lib/utility/utility.h"
#include "observer/ob_server_utils.h"
#include "observer/ob_server_options.h"
#include "rust/table_access.h"
#include "rust/storage_io.h"
#include "share/ob_timezone_mgr.h"
#include "share/ob_column_checksum_error_operator.h"
#include "share/ob_global_merge_table_operator.h"
#include "share/ob_tablet_local_checksum_operator.h"
#include "share/storage/ob_deadlock_event_history_table_storage.h"
#include "share/ob_schema_status_proxy.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "observer/omt/ob_server_runtime.h"
#include "sql/engine/px/p2p_datahub/ob_p2p_dh_mgr.h"
#include "sql/engine/cmd/ob_load_data_utils.h"
#include "storage/tx_table/ob_tx_data_cache.h"
#include "storage/tx/ob_ts_mgr.h"
#include "storage/ob_file_system_router.h"
#include "sql/engine/px/ob_px_target_monitor.h"
#include "storage/blocksstable/ob_storage_object_handle.h"
#include "storage/ob_tablet_autoincrement_service.h"
#include "storage/tx_storage/ob_memstore_freezer.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "storage/memtable/ob_lock_wait_mgr.h"
#include "storage/multi_data_source/ob_mds_event_buffer.h"
#include "storage/meta_store/storage_meta_service.h"
#include "storage/tmp_file/tmp_file_service.h"
#include "storage/meta_store/ob_local_storage_meta_service.h"
#include "storage/tablet/ob_mds_schema_helper.h"
#include "observer/schema/ob_schema_service_sql_impl.h"
#include "rootserver/ob_max_id_cache_adapter.h"
#include "storage/ob_file_system_router.h"
#include "sql/optimizer/stat/ob_opt_stat_manager.h" // for ObOptStatManager
#include "sql/ob_query_retry_ctrl.h"
#include "data_plane/scheduler/ob_sys_task_stat.h"
#include "share/longops_mgr/ob_longops_mgr.h"
#include "storage/ddl/ob_ddl_redo_log_writer.h"
#include "observer/ob_server_utils.h"
#include "observer/vector_index/ob_plugin_vector_index_utils.h"
#include "observer/vector_index/ob_plugin_vector_index_service.h"
#include "observer/change_stream/ob_change_stream_mgr.h"
#include "share/roaringbitmap/ob_rb_memory_mgr.h"
#include "lib/utility/ob_target_specific.h"
#include "lib/utility/ob_platform_io.h"
#include "rpc/ob_request.h"
#include "storage/blocksstable/ob_block_sstable_struct.h"
#include "standby/standby_module.h"

using namespace oceanbase::lib;
using namespace oceanbase::common;
using namespace oceanbase::share;
namespace oceanbase
{
namespace observer
{
namespace
{

using StandbyModule = standby::StandbyModule;

int set_bootstrap_parameter(const char *name, const char *value)
{
  int ret = OB_SUCCESS;
  if (nullptr == name || nullptr == value) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!config::check_parameter(name, value)) {
    ret = OB_INVALID_CONFIG;
    LOG_ERROR("invalid startup parameter", K(ret), K(name), K(value));
  } else {
    auto error = config::bootstrap_set(name, value);
    if (!error.ok) {
      ret = OB_INVALID_CONFIG;
      LOG_ERROR("invalid startup parameter", K(ret), K(name), "detail", error.message.c_str());
    }
  }
  return ret;
}

} // namespace

class ObServer::StandbyHostAdapter final : public standby::IStandbyHost
{
public:
  StandbyHostAdapter(ObServer &server, const storage_io::SchemaRefreshRequests &schema_requests,
      const storage_io::StandbyLogPoll &standby_log_poll)
      : server_(server),
        schema_requests_(schema_requests.clone_handle()),
        standby_log_poll_(standby_log_poll.clone_handle())
  {}

  int check_restore_disk_space(int64_t required_size) const override
  {
    return blocksstable::check_block_space(*server_.block_file_, required_size);
  }

  int load_log_restore_source(
      common::ObIAllocator &allocator,
      common::ObString &source) const override
  {
    int ret = OB_SUCCESS;
    source.reset();
    rust::String restore_source = config::log_restore_source();
    const common::ObString current = common::ObString::make_string(restore_source.c_str());
    if (OB_FAIL(common::ob_write_string(allocator, current, source))) {
      LOG_WARN("failed to copy standby log source", KR(ret));
    }
    return ret;
  }

  void publish_rpc_cert_expire_time(const int64_t expire_time_us) override
  {
    server_.gctx_.ssl_key_expired_time_ = expire_time_us;
  }

  void reset_max_id_cache() override
  {
    server_.local_management_service_.get_max_id_cache_mgr().reset();
  }

  int refresh_schema() override
  {
    int ret = OB_SUCCESS;
    int64_t schema_version = OB_INVALID_VERSION;
    if (OB_FAIL(storage_io::read_replayed_schema_version(&server_.schema_service_, schema_version))) {
    } else if (!schema_requests_->request_refresh(schema_version)) {
      ret = OB_NOT_INIT;
      LOG_WARN("failed to submit schema refresh", KR(ret), K(schema_version));
    }
    return ret;
  }

  int start_standby_schema_refresh() override
  {
    return schema_requests_->start_standby_refresh() ? OB_SUCCESS : OB_NOT_INIT;
  }

  void stop_standby_schema_refresh() override
  {
    schema_requests_->stop_standby_refresh();
  }

  void wait_standby_schema_refresh() override
  {
    schema_requests_->wait_standby_refresh();
  }

  int start_standby_log_poll(standby::IStandbyLogRound &importer) override
  {
    return standby_log_poll_->start(&importer) ? OB_SUCCESS : OB_ERR_UNEXPECTED;
  }

  int stop_standby_log_poll() override
  {
    return standby_log_poll_->stop() ? OB_SUCCESS : OB_ERR_UNEXPECTED;
  }

  int report_bootstrap_telemetry() override
  {
    return server_.ob_service_.report_bootstrap_telemetry();
  }

private:
  ObServer &server_;
  rust::Box<storage_io::SchemaRefreshRequests> schema_requests_;
  rust::Box<storage_io::StandbyLogPoll> standby_log_poll_;
};

sql::ObSQLSessionMgr *get_observer_sql_session_mgr()
{
  return &ObServer::get_instance().get_sql_session_mgr();
}

query::ObIQueryRuntimeEnvironment &get_observer_query_runtime_environment()
{
  return ObServer::get_instance();
}

int ObServer::get_or_insert_schedule_info(
    int64_t task_id,
    common::ObIAllocator &allocator,
    common::Ob2DArray<sql::ObPxTabletRange> &part_ranges,
    bool &is_idempotent_mode)
{
  int ret = OB_SUCCESS;
  rootserver::ObDDLSliceInfo ddl_slice_info;
  if (OB_FAIL(ddl_slice_info.part_ranges_.assign(part_ranges))) {
  } else if (OB_FAIL(rootserver::ObDDLTaskRecordOperator::get_or_insert_schedule_info(
                 task_id, allocator, ddl_slice_info, is_idempotent_mode))) {
  } else if (is_idempotent_mode
             && OB_FAIL(part_ranges.assign(ddl_slice_info.part_ranges_))) {
    LOG_WARN("restore persistent DDL slice ranges failed", KR(ret), K(task_id));
  }
  return ret;
}

data_plane::ObIStorageEstimator *ObServer::storage_estimator()
{
  return mods_access_service_;
}

data_plane::ObIReadTimestampService *ObServer::read_timestamp_service()
{
  return &OB_TS_MGR;
}

data_plane::ObIRangeService *ObServer::range_service()
{
  return mods_access_service_;
}

data_plane::ObIWriteContextService *ObServer::write_context_service()
{
  return mods_access_service_;
}

common::ObITabletScan *ObServer::tablet_scan_service()
{
  return mods_access_service_;
}

data_plane::ObIDmlService *ObServer::dml_service()
{
  return mods_access_service_;
}

query::ObIVectorIndexService *ObServer::vector_index_service()
{
  return mods_plugin_vector_index_service_;
}

int ObServer::get_memstore_condition(
    int64_t &active_memstore_used,
    int64_t &total_memstore_used,
    int64_t &memstore_freeze_trigger,
    int64_t &memstore_limit,
    int64_t &freeze_count)
{
  return OB_ISNULL(mods_memstore_freezer_)
      ? OB_NOT_INIT
      : mods_memstore_freezer_->get_memstore_condition(
          active_memstore_used,
          total_memstore_used,
          memstore_freeze_trigger,
          memstore_limit,
          freeze_count);
}

share::ObITabletAutoincrementService *ObServer::tablet_autoincrement_service()
{
  return &share::ObTabletAutoincrementService::get_instance();
}

share::ObITabletAutoincrementAdmin *ObServer::tablet_autoincrement_admin()
{
  return &share::ObTabletAutoincrementService::get_instance();
}

int ObServer::create_endpoint(
    common::ObArenaAllocator &allocator,
    const common::ObString &endpoint_name,
    const common::ObIJsonBase &definition)
{
  return share::ObAiServiceExecutor::create_ai_model_endpoint(
      allocator, endpoint_name, definition);
}

int ObServer::alter_endpoint(
    common::ObArenaAllocator &allocator,
    const common::ObString &endpoint_name,
    const common::ObIJsonBase &definition)
{
  return share::ObAiServiceExecutor::alter_ai_model_endpoint(
      allocator, endpoint_name, definition);
}

int ObServer::drop_endpoint(const common::ObString &endpoint_name)
{
  return share::ObAiServiceExecutor::drop_ai_model_endpoint(endpoint_name);
}

int ObServer::resolve_by_model_name(
    const common::ObString &model_name,
    common::ObIAllocator &allocator,
    share::ObAiModelEndpointInfo &endpoint,
    bool check_access) const
{
  int ret = OB_SUCCESS;
  omt::ObAiServiceGuard guard;
  const share::ObAiModelEndpointInfo *resolved_endpoint = nullptr;
  if (OB_ISNULL(mods_ai_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(mods_ai_service_->get_ai_service_guard(guard))) {
  } else if (OB_FAIL(guard.get_ai_endpoint_by_ai_model_name(
                 model_name, resolved_endpoint, check_access))) {
  } else if (OB_ISNULL(resolved_endpoint)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(endpoint.deep_copy(allocator, *resolved_endpoint))) {
  }
  return ret;
}

int ObServer::try_acquire_ddl_execution(const int64_t cpu_quota_concurrency)
{
  return server_runtime_controller_.inc_ddl_count(cpu_quota_concurrency);
}

void ObServer::release_ddl_execution()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(server_runtime_controller_.dec_ddl_count())) {
  }
}

storage::ObIVectorIndexRuntime *ObServer::vector_index_runtime()
{
  return mods_plugin_vector_index_service_;
}

int ObServer::wait_until_refreshed(
    const int64_t abs_timeout_us)
{
  return share::ObChangeStreamMgr::wait_refresh_scn(
      abs_timeout_us);
}

int ObServer::get_min_dep_lsn(wal::LSN &min_dep_lsn)
{
  return OB_ISNULL(mods_change_stream_mgr_)
      ? common::OB_NOT_INIT
      : mods_change_stream_mgr_->get_min_dep_lsn(min_dep_lsn);
}
} // namespace observer
} // namespace oceanbase
using namespace oceanbase::share::schema;
using namespace oceanbase::storage;
using namespace oceanbase::blocksstable;
using namespace oceanbase::transaction;
using namespace oceanbase::logservice;

extern "C" void ussl_stop();
extern "C" void ussl_wait();

namespace oceanbase
{
namespace common
{
uint64_t __attribute__((used)) lib_get_cpu_khz()
{
  return OBSERVER.get_cpu_frequency_khz();
}
} // namespace common

}

namespace oceanbase
{
namespace observer
{

void ObServer::reset_current_wait()
{
  if (OB_NOT_NULL(mods_lock_wait_mgr_)) {
    rpc::ObLockWaitNode *node = mods_lock_wait_mgr_->get_thread_node();
    if (OB_NOT_NULL(node)) {
      node->reset_need_wait();
    }
  }
}

class ObSchemaRefreshSchedulerAdapter final
    : public share::schema::ObISchemaRefreshScheduler
{
public:
  explicit ObSchemaRefreshSchedulerAdapter(const storage_io::SchemaRefreshRequests &schema_requests)
      : schema_requests_(schema_requests.clone_handle())
  {}

  int schedule_refresh_at_least(const int64_t schema_version) override
  {
    return schema_requests_->request_refresh(schema_version) ? OB_SUCCESS : OB_NOT_INIT;
  }

private:
  rust::Box<storage_io::SchemaRefreshRequests> schema_requests_;
};

static int check_need_initialize(const char *base_dir, const char *data_dir, const char *redo_dir, bool &need_initialize)
{
  int ret = OB_SUCCESS;
  need_initialize = false;
  ObSqlString data_file;
  if (OB_FAIL(data_file.assign_fmt("%s/%s/%s", data_dir, BLOCK_SSTBALE_DIR_NAME, BLOCK_SSTBALE_FILE_NAME))) {
    return ret;
  }
  auto layout = storage_io::probe_startup_layout(
      {reinterpret_cast<const uint8_t *>(data_file.ptr()), static_cast<size_t>(data_file.length())},
      {reinterpret_cast<const uint8_t *>(redo_dir), strlen(redo_dir)});
  if (layout.mode == storage_io::StartupLayoutMode::IoFailure) {
    ret = OB_IO_ERROR;
    LOG_WARN("Failed to inspect startup storage layout", K(ret), "reason", layout.message.c_str());
  } else if (layout.mode == storage_io::StartupLayoutMode::Inconsistent) {
    ret = OB_ERR_UNEXPECTED;
    std::fprintf(stderr,
        "The data file and redo directory are inconsistent; startup stopped. ret=%d\n"
        "    data-file-exists: %d\n"
        "    redo-directory-empty: %d\n"
        "    base-dir: %s\n"
        "    data-dir: %s\n"
        "    redo-dir: %s\n"
        "    WAL-dir: %s\n",
        ret, layout.data_file_exists, layout.redo_empty, base_dir, data_dir, redo_dir, redo_dir);
    std::fflush(stderr);
  } else {
    need_initialize = layout.mode == storage_io::StartupLayoutMode::Initialize;
  }
  return ret;
}

void ObServer::enter_access()
{
  ObReqTimeInfo::get_thread_local_instance().update_start_time();
}

void ObServer::leave_access()
{
  ObReqTimeInfo::get_thread_local_instance().update_end_time();
}

void ObServer::check_current_thread()
{
  ObGlobalReqTimeService::check_req_timeinfo();
}

int ObServer::get_global_safe_timestamp(int64_t &safe_timestamp) const
{
  return ObGlobalReqTimeService::get_instance().get_global_safe_timestamp(
      safe_timestamp);
}

int ObServer::check_current_tenant_available() const
{
  omt::ObServerRuntime *runtime = nullptr;
  return server_runtime_controller_.get_runtime(runtime);
}

int ObServer::get_current_tenant_cpu(
    double &min_cpu,
    double &max_cpu) const
{
  return server_runtime_controller_.get_server_cpu(min_cpu, max_cpu);
}

int ObServer::get_current_tenant_min_worker_count(
    int64_t &worker_count) const
{
  int ret = OB_SUCCESS;
  omt::ObServerRuntime *runtime = nullptr;
  if (OB_FAIL(server_runtime_controller_.get_runtime(runtime))) {
  } else if (OB_ISNULL(runtime)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    worker_count = runtime->min_worker_cnt();
  }
  return ret;
}

int ObServer::get_current_worker_unit_min_cpu(double &min_cpu) const
{
  int ret = OB_SUCCESS;
  omt::ObServerRuntime *runtime = nullptr;
  if (OB_ISNULL(runtime)
      && OB_FAIL(server_runtime_controller_.get_runtime(runtime))) {
  } else if (OB_ISNULL(runtime)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    min_cpu = runtime->min_cpu();
  }
  return ret;
}

int64_t ObServer::current_query_start_time() const
{
  return 0;
}

int ObServer::create_virtual_table_factory(
    common::ObIAllocator &allocator,
    sql::ObIVirtualTableIteratorFactory *&factory)
{
  UNUSED(allocator);
  factory = nullptr;
  return OB_NOT_SUPPORTED;
}

void ObServer::destroy_virtual_table_factory(
    sql::ObIVirtualTableIteratorFactory *factory)
{
  UNUSED(factory);
}

ObServer::ObServer()
  : gctx_(GCTX),
    stop_(true), need_bootstrap_(false), has_stopped_(true), has_destroy_(false),
    sql_proxy_(),
    reload_config_(gctx_, *block_file_), config_mgr_(reload_config_),
    timezone_mgr_(omt::ObTimezoneMgr::get_instance()),
    schema_service_sql_impl_(NULL),
    schema_service_(share::schema::ObMultiVersionSchemaService::get_instance()),
    schema_publish_signal_(),
    schema_refresh_scheduler_(NULL),
    max_id_cache_adapter_(NULL),
    tablet_operator_(),
    bandwidth_throttle_(),
    sys_bkgd_net_percentage_(0),
    ethernet_speed_(0),
    cpu_frequency_(DEFAULT_CPU_FREQUENCY),
    session_mgr_(),
    standby_host_(nullptr),
    standby_module_(nullptr),
    ob_service_(gctx_, *this, local_store_, *block_file_),
    debug_sync_broadcaster_(ob_service_),
    server_runtime_controller_(),
    start_time_(ObTimeUtility::current_time()),
    warm_up_start_time_(0),
    scramble_rand_(),
    server_gtimer_(),
    refresh_cpu_frequency_task_(),
    schema_status_proxy_(),
    is_log_dir_empty_(false),
    disk_usage_report_task_()
{
}

ObServer::~ObServer()
{
  destroy();
}

int ObServer::configure_storage(const ObServerOptions &opts, bool &need_initialize)
{
  return configure_storage(opts, need_initialize, [&] { return init_config(opts); });
}

int ObServer::configure_storage(const ObServerOptions &opts, bool &need_initialize,
    const std::function<int()> &configure_instance)
{
  int ret = prepare_storage_configuration(opts, configure_instance);
  if (OB_SUCC(ret)) {
    rust::String data_dir = config::data_dir();
    rust::String redo_dir = config::redo_dir();
    if (OB_FAIL(check_need_initialize(opts.base_dir_.ptr(), data_dir.c_str(), redo_dir.c_str(),
                                     need_initialize))) {
      LOG_ERROR("check need initialize failed", KR(ret));
    } else if (need_initialize) {
      LOG_INFO("Need to initialize", K(need_initialize));
    }
  }
  return ret;
}

int ObServer::prepare_storage_configuration(const ObServerOptions &opts,
    const std::function<int()> &configure_instance,
    const std::function<int()> &start_logger)
{
  gctx_.set_embedded_mode(opts.embedded_);
  FLOG_INFO("[OBSERVER_NOTICE] start to init observer");
  DBA_STEP_RESET(server_start);
  int ret = OB_SUCCESS;
  init_arches();
  scramble_rand_.init(static_cast<uint64_t>(start_time_), static_cast<uint64_t>(start_time_ / 2));

  // Daemon startup has already forked. Configure allocator defaults before the
  // logger or server workers can create further arenas.
  const int allocator_config_ret = jemalloc_configure_runtime();

  // Config loading can fail before the rest of the server is initialized.
  // Start the log writer first so the offending config key is
  // recorded in observer.log.
  if (OB_FAIL(start_logger ? start_logger() : OB_LOGGER.init())) {
    LOG_ERROR("async log init error", KR(ret));
  }
  if (OB_SUCC(ret) && 0 != allocator_config_ret) {
    LOG_WARN("failed to configure jemalloc runtime", K(allocator_config_ret));
  }
  if (OB_SUCC(ret) && OB_FAIL(configure_instance())) {
    LOG_ERROR("init config failed", KR(ret));
  }

  return ret;
}

int ObServer::initialize_storage_services(share::ObServerRole::Role role, bool need_initialize,
    rust::Slice<const table_access::BootstrapVariableRow> variables,
    rust::Fn<void()> prepare_log_output,
    const storage_io::SchemaRefreshRequests &schema_requests,
    const storage_io::StandbyLogPoll &standby_log_poll)
{
  int ret = OB_SUCCESS;
  LOG_DBA_INFO_V2(OB_SERVER_INIT_BEGIN,
                  DBA_STEP_INC_INFO(server_start),
                  "observer init begin.");

  if (OB_SUCC(ret)) {
    if (OB_FAIL(ObSimpleThreadPoolDynamicMgr::get_instance().init())) {
      LOG_ERROR("init queue_thread dynamic mgr failed", KR(ret));
    } else if (OB_FAIL(ObTimerService::get_instance().start())) {
      LOG_ERROR("start timer service failed", KR(ret));
    }
  }

  if (OB_SUCC(ret)) {
    static ObArenaAllocator storage_value_allocator("StorageValues");
    if (OB_FAIL(ObCharset::init_charset())) {
      LOG_ERROR("init storage character sets failed", KR(ret));
    } else if (OB_FAIL(wide::ObDecimalIntConstValue::init_const_values(storage_value_allocator))) {
      LOG_ERROR("init storage decimal constants failed", KR(ret));
    }
  }
    if (FAILEDx(storage::mds::ObMdsEventBuffer::init())) {
      LOG_WARN("init MDS event buffer failed", KR(ret));
    } else {
      prepare_log_output();
      prepare_storage_resources();
      if (OB_FAIL(init_global_context())) {
        LOG_ERROR("init global context failed", KR(ret));
      } else {
        gctx_.server_role_ = role;
      }
    }
    if (OB_SUCC(ret)) {
    if (OB_FAIL(init_io())) {
      LOG_ERROR("init io failed", KR(ret));
    }
    }
    if (OB_SUCC(ret)) {
    if (OB_FAIL(init_global_kvcache())) {
      LOG_ERROR("init global kvcache failed", KR(ret));
    }
    }
    if (OB_SUCC(ret)) {
    if (OB_FAIL(schema_status_proxy_.init())) {
      LOG_ERROR("fail to init schema status proxy", KR(ret));
    }
    }
    if (OB_SUCC(ret)) {
    if (OB_FAIL(init_schema(variables, schema_requests))) {
      LOG_ERROR("init schema failed", KR(ret));
    }
    }
    if (OB_SUCC(ret)) {
    if (FAILEDx(init_ob_service(need_initialize, schema_requests, standby_log_poll))) {
      LOG_ERROR("init ob service failed", KR(ret));
    }
    if (OB_SUCC(ret) && !rust_manages_catalog_lifecycle_ &&
        OB_FAIL(init_local_management_service(need_initialize))) {
      LOG_ERROR("init local management service failed", KR(ret));
    }
    if (OB_SUCC(ret) && OB_FAIL(init_storage_index_hooks())) {
      LOG_ERROR("init storage index hooks failed", KR(ret));
    }
    if (OB_SUCC(ret) && OB_FAIL(tablet_operator_.init(&local_store_))) {
      LOG_ERROR("tablet table operator init failed", KR(ret));
    }
    if (OB_SUCC(ret) && OB_FAIL(init_tablet_autoincrement_service())) {
      LOG_ERROR("init auto-increment service failed", KR(ret));
    }
    if (OB_SUCC(ret) && OB_FAIL(init_bandwidth_throttle())) {
      LOG_ERROR("init bandwidth_throttle failed", KR(ret));
    }
    if (OB_SUCC(ret) && OB_FAIL(ObClockGenerator::init())) {
      LOG_ERROR("init create clock generator failed", KR(ret));
    }
    if (OB_SUCC(ret) && OB_FAIL(init_storage())) {
      LOG_ERROR("init storage failed", KR(ret));
    }
    if (OB_SUCC(ret)) {
    if (OB_FAIL(init_tx_data_cache())) {
      LOG_ERROR("init tx data cache failed", KR(ret));
    } else if (OB_FAIL(startup_accel_handler_.init())) {
      LOG_ERROR("init server startup task handler failed", KR(ret));
    } else if (OB_FAIL(STORAGE_META_SERVICE.init(server_runtime_controller_, local_store_, *block_file_))) {
      LOG_ERROR("init server storage meta handler failed", KR(ret));
    } else if (OB_FAIL(init_server_runtime())) {
      LOG_ERROR("init server runtime failed", KR(ret));
    } else if (OB_FAIL(ObSysTaskStatMgr::get_instance().set_self_addr(self_addr_))) {
      LOG_ERROR("set sys task status self addr failed", KR(ret));
    } else if (OB_FAIL(ObTimerMonitor::get_instance().init())) {
      LOG_ERROR("init timer monitor failed", KR(ret));
    } else if (OB_FAIL(ObDDLRedoLock::get_instance().init())) {
      LOG_WARN("init ddl redo lock failed", K(ret));
    } else {
      // All process-owned services are now bound into the server runtime.
    }
  }
  }

  return ret;
}

void ObServer::destroy(bool manage_logger)
{
  // observer.destroy() be called under two scenarios:
  // 1. main() exit
  // 2. ObServer destruction.
  // ObServer itself is a static instance
  // during process exit, The destruction order of Observer and many other static instance are undefined.
  // this fact may cause double destruction.
  // If ObBackupInfo precedes ObServer destruction, ObServer destruction triggers the destruction of ObBackupInfo,
  // Cause ObBackupInfo to lock the mutex that has been destroyed by itself, and finally trigger the core
  // This is essentially an implementation problem of repeated destruction of ObBackupInfo (or one of its members). ObServer also adds a layer of defense here.
  FLOG_INFO("[OBSERVER_NOTICE] destroy observer begin");

  FLOG_INFO("begin to destroy config manager");
  FLOG_INFO("destroy config manager success");

  if (!has_destroy_ && has_stopped_) {


    if (manage_logger) {
      FLOG_INFO("begin to destroy OB_LOGGER");
      OB_LOGGER.stop();
      OB_LOGGER.wait();
      OB_LOGGER.destroy();
      FLOG_INFO("OB_LOGGER destroyed");
    }

    FLOG_INFO("begin to destroy task controller");
    FLOG_INFO("task controller destroyed");


    FLOG_INFO("begin to destroy timer monitor");
    ObTimerMonitor::get_instance().destroy();
    FLOG_INFO("timer monitor destroyed");

    FLOG_INFO("begin to destroy schema service");
    schema_service_.destroy();
    if (OB_NOT_NULL(schema_refresh_scheduler_)) {
      OB_DELETE(ObSchemaRefreshSchedulerAdapter,
                ObModIds::OB_SCHEMA_SERVICE,
                schema_refresh_scheduler_);
      schema_refresh_scheduler_ = NULL;
    }
    if (OB_NOT_NULL(schema_service_sql_impl_)) {
      OB_DELETE(ObSchemaServiceSQLImpl,
                ObModIds::OB_SCHEMA_SERVICE,
                schema_service_sql_impl_);
      schema_service_sql_impl_ = NULL;
    }
    if (OB_NOT_NULL(max_id_cache_adapter_)) {
      using MaxIdCacheAdapter = rootserver::ObMaxIdCacheAdapter;
      OB_DELETE(MaxIdCacheAdapter,
                ObModIds::OB_SCHEMA_SERVICE,
                max_id_cache_adapter_);
      max_id_cache_adapter_ = NULL;
    }
    schema_publish_signal_.destroy();
    FLOG_INFO("schema service destroyed");

    FLOG_INFO("begin to destroy table auto increment service");
    ObTabletAutoincrementService::get_instance().destroy();
    FLOG_INFO("table auto increment service destroyed");

    FLOG_INFO("begin to destroy server timer");
    server_gtimer_.destroy();
    FLOG_INFO("server timer destroyed");

    if (!rust_manages_catalog_lifecycle_) {
      FLOG_INFO("begin to destroy local management service");
      local_management_service_.destroy();
      FLOG_INFO("local management service destroyed");
    }

    FLOG_INFO("begin to destroy ob service");
    if (OB_NOT_NULL(standby_module_)) {
      standby_module_->destroy();
      OB_DELETE(StandbyModule, ObModIds::OB_COMMON_NETWORK, standby_module_);
      standby_module_ = nullptr;
    }
    if (OB_NOT_NULL(standby_host_)) {
      OB_DELETE(StandbyHostAdapter, ObModIds::OB_COMMON_NETWORK, standby_host_);
      standby_host_ = nullptr;
    }
    FLOG_INFO("begin to destroy disk usage report task");
    disk_usage_report_task_.destroy();
    FLOG_INFO("disk usage report task destroyed");

    FLOG_INFO("begin to destroy store cache");
    OB_STORE_CACHE.destroy();
    FLOG_INFO("store cache destroyed");

    FLOG_INFO("begin to destroy tx data kv cache");
    OB_TX_DATA_KV_CACHE.destroy();
    FLOG_INFO("tx data kv cache destroyed");

    FLOG_INFO("begin to release I/O service");
    const int io_error = io_service_->shutdown_service();
    if (io_error != 0) {
      LOG_ERROR_RET(convert_storage_error(io_error), "I/O shutdown failed", K(io_error));
    }
    FLOG_INFO("I/O service released");

    FLOG_INFO("begin to destroy server storage meta service");
    STORAGE_META_SERVICE.destroy();
    FLOG_INFO("server storage meta service destroyed");

    FLOG_INFO("begin to destroy time zone manager");
    timezone_mgr_.destroy();
    FLOG_INFO("time zone manager destroyed");

    FLOG_INFO("begin to destroy ObMdsEventBuffer");
    storage::mds::ObMdsEventBuffer::destroy();
    FLOG_INFO("ObMdsEventBuffer destroyed");

    FLOG_INFO("begin to destroy server runtime");
    server_runtime_controller_.destroy();
    FLOG_INFO("server runtime destroyed");


    FLOG_INFO("begin to destroy server startup task handler");
    startup_accel_handler_.destroy();
    FLOG_INFO("server startup task handler destroyed");

    FLOG_INFO("begin to destroy log block mgr");
    log_block_mgr_.destroy();
    FLOG_INFO("log block mgr destroy");

    FLOG_INFO("begin to destroy kv global cache");
    ObKVGlobalCache::get_instance().destroy();
    FLOG_INFO("kv global cache destroyed");

    // for unittest, make sure threads can exit
    ObTimerService::get_instance().stop();
    ObTimerService::get_instance().wait();
    FLOG_INFO("begin to destroy timer service");
    ObTimerService::get_instance().destroy();
    FLOG_INFO("timer service destroyed");

    FLOG_INFO("begin to destroy clock generator");
    ObClockGenerator::destroy();
    FLOG_INFO("clock generator destroyed");


    const int data_close_error = convert_storage_error(block_file_->close_blocks());
    if (data_close_error != OB_SUCCESS) {
      LOG_ERROR_RET(data_close_error, "data file close failed");
    }

    // Release local storage after all metadata users and their timers stop.
    local_store_.destroy();


    has_destroy_ = true;
    FLOG_INFO("[OBSERVER_NOTICE] destroy observer end");
  }
}

int ObServer::recover_storage()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(prepare_storage_recovery())) {
  } else if (OB_FAIL(standby_module_->prepare_storage_replay())) {
    LOG_ERROR("fail to restore server role before runtime and storage replay", KR(ret));
  } else {
    ret = start_storage_replay();
  }
  return ret;
}

int ObServer::prepare_storage_recovery()
{
  int ret = OB_SUCCESS;
  if (FAILEDx(startup_accel_handler_.start())) {
    LOG_ERROR("fail to start server startup task handler", KR(ret));
  } else {
    FLOG_INFO("success to start server startup task handler");
  }
  if (FAILEDx(ObMdsSchemaHelper::get_instance().init())) {
    LOG_ERROR("fail to init mds schema helper", K(ret));
  } else {
    FLOG_INFO("success to init mds schema helper");
  }
  int64_t reserved_size = 0;
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(convert_storage_error(io_service_->activate_service()))) {
    LOG_ERROR("failed to activate I/O service", KR(ret));
  } else if (OB_FAIL(STORAGE_META_SERVICE.get_reserved_size(reserved_size))) {
    LOG_ERROR("failed to read local metadata reservation", KR(ret));
  } else if (OB_FAIL(start_block_file(reserved_size))) {
    LOG_ERROR("failed to open block file", KR(ret));
  }
  return ret;
}

int ObServer::start_storage_replay()
{
  int ret = OB_SUCCESS;
  if (FAILEDx(server_runtime_controller_.start())) {
    LOG_ERROR("fail to start server runtime", KR(ret));
  } else {
    FLOG_INFO("success to start server runtime");
  }
  if (FAILEDx(STORAGE_META_SERVICE.start(need_bootstrap_))) {
    LOG_ERROR("fail to start server storage meta service", KR(ret));
  } else {
    FLOG_INFO("success to start server storage meta service");
  }
  if (OB_SUCC(ret)) {
    const auto redo = storage_io::activate_primary_redo(log_block_mgr_, server_runtime_controller_,
        config::log_disk_size(), storage_env_.log_disk_size_);
    ret = redo.engine_error;
    if (OB_SUCC(ret)) {
      FLOG_INFO("success to start log pool", K(redo.bytes), K(redo.recovered));
    } else {
      LOG_ERROR("fail to start log pool", KR(ret), K(redo.bytes), K(redo.recovered));
    }
  }
  if (FAILEDx(initialize_server_runtime())) {
    LOG_ERROR("fail to initialize server runtime", KR(ret));
  } else {
    FLOG_INFO("success to initialize server runtime");
  }
  return ret;
}

int ObServer::complete_catalog_bootstrap(const table_access::RuntimeVariableInputs &variables)
{
  return complete_catalog_bootstrap([&] { return ob_service_.bootstrap(variables); },
      [&] { return ob_service_.report_bootstrap_telemetry(); });
}

int ObServer::complete_catalog_bootstrap(const std::function<int()> &bootstrap_primary,
    const std::function<int()> &report_bootstrap)
{
  int ret = OB_SUCCESS;
  if (FAILEDx(local_management_service_.start_service())) {
    LOG_ERROR("fail to start local management services", KR(ret));
  } else {
    FLOG_INFO("success to start local management services");
  }
  const bool need_commit_bootstrap = need_bootstrap_;
  if (FAILEDx(standby_module_->prepare_service_start(need_bootstrap_, bootstrap_primary, report_bootstrap))) {
    LOG_ERROR("fail to prepare server service start", KR(ret));
  } else if (need_commit_bootstrap) {
    if (OB_FAIL(STORAGE_META_SERVICE.commit_bootstrap())) {
      LOG_ERROR("failed to commit bootstrap storage metadata", KR(ret));
    } else {
      FLOG_INFO("bootstrap storage metadata committed");
    }
  }
  if (OB_SUCC(ret)) {
    need_bootstrap_ = false;
  }
  return ret;
}

int ObServer::initialize_server_runtime()
{
  int ret = OB_SUCCESS;

  omt::ObServerRuntime *runtime = nullptr;
  if (OB_FAIL(server_runtime_controller_.get_runtime(runtime))) {
    if (OB_SERVER_RUNTIME_NOT_READY == ret) {
      if (!need_bootstrap_) {
        ret = OB_STATE_NOT_MATCH;
        LOG_ERROR("local storage has no initialized runtime; clear the data and redo directories before restart",
            KR(ret));
      } else {
        ret = OB_SUCCESS;
        if (OB_FAIL(server_runtime_controller_.create_bootstrap_runtime())) {
        }
      }
    } else {
      LOG_ERROR("fail to get server runtime", KR(ret));
    }
  } else if (OB_FAIL(server_runtime_controller_.refresh_runtime_resources())) {
  }
  runtime = nullptr;
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(server_runtime_controller_.get_runtime(runtime))) {
  } else if (OB_ISNULL(runtime)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    lib::Threads::set_default_run_wrapper(runtime);
    LOG_INFO("set default server runtime", KP(runtime));
  }
  if (OB_SUCC(ret) && OB_FAIL(server_runtime_controller_.bring_up_runtime())) {
    LOG_ERROR("fail to bring up server runtime", KR(ret));
  }
  return ret;
}

bool ObServer::is_stopped()
{
  return stop_;
}

void ObServer::set_stop()
{
  stop_ = true;
  gctx_.status_ = SS_STOPPING;
  FLOG_INFO("[OBSERVER_NOTICE] observer is setted to stop");
}

int ObServer::stop(bool manage_logger)
{
  int ret = OB_SUCCESS;
  int fail_ret = OB_SUCCESS;
  FLOG_INFO("[OBSERVER_NOTICE] stop observer begin");
  LOG_DBA_INFO_V2(OB_SERVER_STOP_BEGIN, "observer stop begin.");


#ifndef __EMSCRIPTEN__
  if (manage_logger) {
    FLOG_INFO("begin to stop OB_LOGGER");
    OB_LOGGER.stop();
    FLOG_INFO("stop OB_LOGGER success");
  }
#endif

  FLOG_INFO("begin to stop task controller");
  FLOG_INFO("stop task controller success");

  FLOG_INFO("begin to stop config manager");
  FLOG_INFO("stop config manager success");

    FLOG_INFO("begin to stop GDS");
    GDS.stop();
    FLOG_INFO("GDS stopped");


    FLOG_INFO("begin to stop timer monitor");
    ObTimerMonitor::get_instance().stop();
    FLOG_INFO("timer monitor stopped");

    FLOG_INFO("begin to stop timer");
    server_gtimer_.stop();
    FLOG_INFO("timer stopped");

    if (!rust_manages_catalog_lifecycle_) {
      FLOG_INFO("begin to stop local management service");
      if (OB_FAIL(local_management_service_.stop())) {
        FLOG_WARN("fail to stop local management service", KR(ret));
        fail_ret = OB_SUCCESS == fail_ret ? ret : fail_ret;
      } else {
        FLOG_INFO("local management service stopped");
      }
    }

    //FLOG_INFO("begin stop partition scheduler");
    //ObPartitionScheduler::get_instance().stop_merge();
    //FLOG_INFO("partition scheduler stopped", KR(ret));

    storage_io::quiesce_compaction_freezes();
    FLOG_INFO("begin to stop server storage meta service");
    STORAGE_META_SERVICE.stop();
    FLOG_INFO("server storage meta service stopped");

    FLOG_INFO("begin to stop server startup task handler");
    startup_accel_handler_.stop();
    FLOG_INFO("server startup task handler stopped");

    // It will wait for all requests done.
    FLOG_INFO("begin to stop server runtime");
    server_runtime_controller_.stop();
    server_runtime_controller_.wait();
    FLOG_INFO("server runtime stopped");
    if (OB_NOT_NULL(standby_module_)) {
      (void)standby_module_->stop();
    }

#ifdef __EMSCRIPTEN__
    // Module shutdown still needs IO and timer-driven GC to release storage
    // metadata. Join it before stopping the process-wide services below.
    server_runtime_controller_.wait();
#endif

    FLOG_INFO("begin to stop I/O service");
    io_service_->stop_service();
    const int io_error = io_service_->shutdown_service();
    if (io_error != 0) { LOG_ERROR("I/O drain failed", K(io_error)); }
    FLOG_INFO("I/O service stopped");

    FLOG_INFO("begin to stop kv global cache");
    ObKVGlobalCache::get_instance().stop();
    FLOG_INFO("kv global cache stopped");

    FLOG_INFO("begin to stop timer service");
    ObTimerService::get_instance().stop();
    FLOG_INFO("timer service stopped");

    FLOG_INFO("begin to stop thread dynamic mgr");
    ObSimpleThreadPoolDynamicMgr::get_instance().stop();
    FLOG_INFO("thread dynamic mgr stopped");

    FLOG_INFO("begin to stop clock generator");
    ObClockGenerator::get_instance().stop();
    FLOG_INFO("clock generator stopped");

  has_stopped_ = true;
  FLOG_INFO("[OBSERVER_NOTICE] stop observer end", KR(ret));
  if (OB_SUCCESS != fail_ret) {
    LOG_DBA_ERROR_V2(OB_SERVER_STOP_FAIL, fail_ret, "observer stop fail. "
                     "you may find solutions in previous error logs or seek help from official technicians.");
  } else {
    LOG_DBA_INFO_V2(OB_SERVER_STOP_SUCCESS, "observer stop success.");
  }

#ifdef __EMSCRIPTEN__
  // Module joins above can still emit diagnostics. Keep the ring consumer
  // alive until they finish; otherwise synchronous fallback logs allocate from
  // a stopped ring whose rolled-back entries are never reclaimed.
  ObTimerService::get_instance().wait();
  if (manage_logger) {
    OB_LOGGER.stop();
  }
#endif
  return ret;
}


int ObServer::init_tz_info_mgr()
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(timezone_mgr_.init())) {
  }
  return ret;
}

int ObServer::init_config(const ObServerOptions &opts)
{
  int ret = OB_SUCCESS;

  // All modules share one Rust-owned local store, opened before configuration.
  if (OB_FAIL(local_store_.init("./store/local"))) {
  } else if (OB_FAIL(config_mgr_.init(local_store_))) {
  } else if (OB_FAIL(config_mgr_.got_version())) {
  }

  if (OB_SUCC(ret) && 0 == config::server_create_time()) {
    ObSqlString create_time;
    if (OB_FAIL(create_time.append_fmt("%lld",
                                       static_cast<long long>(ObTimeUtility::current_time())))) {
    } else if (OB_FAIL(config_mgr_.save_internal_state("server_create_time", create_time.ptr()))) {
    }
  }

  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(init_opts_config(opts))) {
  } else if (OB_FAIL(GMEMCONF.reload_config())) {
  } else if (OB_FAIL(set_running_mode())) {
  } else if (OB_FAIL(init_self_addr())) {
  } else if (OB_FAIL(init_config_module())) {
  } else if (OB_FAIL(config_mgr_.save_configs())) {
  } else if (OB_FAIL(config_mgr_.got_version())) {
  } else {
    config_mgr_.enable_static_effect();
    lib::g_runtime_enabled = true;
  }

  return ret;
}

int ObServer::init_opts_config(const ObServerOptions &opts)
{
  int ret = OB_SUCCESS;

  if (opts.port_ != 0) {
    ObSqlString port;
    if (OB_FAIL(port.append_fmt("%d", opts.port_))) {
    } else if (OB_FAIL(set_bootstrap_parameter("mysql_port", port.ptr()))) {
    }
  }

  if (OB_SUCC(ret) && opts.log_level_specified_
      && OB_FAIL(set_bootstrap_parameter("syslog_level", OB_LOGGER.get_level_str()))) {
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < opts.parameters_.count(); ++i) {
    const auto &parameter = opts.parameters_.at(i);
    const std::string name(parameter.first.ptr(), parameter.first.length());
    const std::string value(parameter.second.ptr(), parameter.second.length());
    if (OB_FAIL(set_bootstrap_parameter(name.c_str(), value.c_str()))) {
    }
  }

  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(init_data_dir_and_redo_dir(opts))) {
  }

  // The command line is specified, subject to the command line
  if (OB_SUCC(ret) && opts.use_ipv6_) {
    if (OB_FAIL(set_bootstrap_parameter("use_ipv6", "True"))) {
    }
  }

  return ret;
}

int ObServer::init_data_dir_and_redo_dir(const ObServerOptions &opts)
{
  int ret = OB_SUCCESS;
  const auto bytes = [](const ObSqlString &path) -> rust::Slice<const uint8_t> {
    if (path.empty()) {
      return {};
    }
    return {reinterpret_cast<const uint8_t *>(path.ptr()), static_cast<size_t>(path.length())};
  };
  const rust::String error = config::configure_startup_storage_paths(
      bytes(opts.data_dir_), bytes(opts.redo_dir_));
  if (!error.empty()) {
    ret = OB_INVALID_CONFIG;
    LOG_ERROR("failed to configure storage directories", KR(ret),
              "error", ObString(error.size(), error.data()));
  }
  return ret;
}

int ObServer::init_self_addr()
{
  int ret = OB_SUCCESS;

  const char *ip = nullptr;
  int32_t local_port = static_cast<int32_t>(config::rpc_port());
  if (config::use_ipv6()) {
    ip = "::1";
  } else {
    ip = "127.0.0.1";
  }
  self_addr_.set_ip_addr(ip, local_port);

  if (OB_SUCC(ret)) {
    const char *syslog_file_info = ObServerUtils::build_syslog_file_info();
    OB_LOGGER.set_new_file_info(syslog_file_info);
    LOG_INFO("Build basic information for each syslog file", "info", syslog_file_info);

    // initialize self address
    rpc::g_server_self_addr = self_addr_;
    LOG_INFO("my addr", K_(self_addr));
  }

  return ret;
}

int ObServer::init_config_module()
{
  int ret = OB_SUCCESS;

  // initialize configure module
  if (!self_addr_.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
    LOG_ERROR("local address isn't valid", K(self_addr_), KR(ret));
  } else if (OB_FAIL(server_gtimer_.init("ServerGTimer", ObMemAttr("ServerGTimer")))) {
  }

  return ret;
}

int ObServer::set_running_mode()
{
  int ret = OB_SUCCESS;
  const int64_t memory_budget = GMEMCONF.get_server_memory_budget();
  const int64_t cnt = config::cpu_count();
  const int64_t cpu_cnt = cnt > 0 ? cnt : common::get_cpu_num();
  if (memory_budget < lib::ObRunningModeConfig::MINI_MEM_UPPER) {
    LOG_INFO("observer start with mini_mode", K(memory_budget));
    lib::update_mini_mode(memory_budget, cpu_cnt);
  } else {
    lib::update_mini_mode(memory_budget, cpu_cnt);
  }
  _OB_LOG(INFO, "mini mode: %s", lib::is_mini_mode() ? "true" : "false");
  return ret;
}

int ObServer::init_pre_setting()
{
  int ret = OB_SUCCESS;

  // oblog configuration
  if (OB_SUCC(ret)) {
    const int max_log_cnt = static_cast<int32_t>(config::max_syslog_file_count());
    const bool enable_async_syslog = config::enable_async_syslog();
    OB_LOGGER.set_max_file_index(max_log_cnt);
    OB_LOGGER.set_record_old_log_file();
    OB_LOGGER.set_enable_async_log(enable_async_syslog);
    LOG_INFO("init log config", K(enable_async_syslog), K(max_log_cnt));
    if (0 == max_log_cnt) {
      LOG_INFO("won't recycle log file");
    } else {
      LOG_INFO("recycle log file", "count", max_log_cnt);
    }
  }

  if (OB_SUCC(ret)) {
    prepare_storage_resources();
  }
  return ret;
}

void ObServer::prepare_storage_resources()
{
  const int64_t memory_budget = GMEMCONF.get_server_memory_budget();
  LOG_INFO("set memory config", K(memory_budget));
  set_memory_budget(memory_budget);
  if (config::use_ipv6()) {
    enable_use_ipv6();
  }
}

int ObServer::validate_io_threads()
{
  const int64_t data_threads = config::sync_io_thread_count();
  const int64_t log_threads = config::disk_io_thread_count();
  if (data_threads < 0 || log_threads < 0) { return OB_INVALID_ARGUMENT; }
  return convert_storage_error(block_file_->validate_block_workers(data_threads));
}

int ObServer::init_io()
{
  int ret = OB_SUCCESS;
  rust::String data_dir = config::data_dir();
  rust::String redo_dir = config::redo_dir();
  if (OB_FAIL(OB_FILE_SYSTEM_ROUTER.init(data_dir.c_str(), redo_dir.c_str()))) {}

  if (OB_SUCC(ret)) {
    storage_io::RuntimeConfig io_config{};
    io_config.server_memory_bytes = GMEMCONF.get_server_memory_budget();
    io_config.request_limit = 10000;
    io_config.statistics_lanes = (SYS_MODULE_CNT + 1) * 2;
    if (OB_FAIL(convert_storage_error(io_service_->prepare_service(io_config)))) {
    } else {
      const int64_t disk_threads = config::disk_io_thread_count();
      const int64_t sync_threads = config::sync_io_thread_count();
      const int64_t max_io_depth = 256;
      if (disk_threads < 0 || sync_threads < 0) {
        ret = OB_INVALID_ARGUMENT;
      } else {
        storage_env_.data_dir_ = OB_FILE_SYSTEM_ROUTER.get_data_dir();
        storage_env_.sstable_dir_ = OB_FILE_SYSTEM_ROUTER.get_sstable_dir();

        // log
        storage_env_.clog_dir_ = OB_FILE_SYSTEM_ROUTER.get_clog_dir();

        // cache
        storage_env_.bf_cache_miss_count_threshold_ = config::bf_cache_miss_count_threshold();

        // policy
        storage_env_.clog_file_spec_ = OB_FILE_SYSTEM_ROUTER.get_clog_file_spec();

        int64_t data_disk_size = 0;
        int64_t log_disk_size = 0;
        int64_t data_disk_percentage = 0;
        int64_t log_disk_percentage = 0;

        if (OB_FAIL(log_block_mgr_.init(ObServerUtils::get_log_disk_info_in_config))) {
          LOG_ERROR("log block mgr init failed", KR(ret));
        } else if (OB_FAIL(ObServerUtils::calculate_startup_disk_sizes(
            data_disk_size, log_disk_size, data_disk_percentage, log_disk_percentage))) {
        }
        if (OB_SUCC(ret)) {
          storage_env_.data_disk_size_ = data_disk_size;
          storage_env_.data_disk_percentage_ = data_disk_percentage;
          storage_env_.log_disk_size_ = log_disk_size;
          storage_env_.log_disk_percentage_ = log_disk_percentage;
        }

        if (OB_SUCC(ret)) {
          storage_io::ExecutionOptions execution{};
          execution.worker_threads = sync_threads;
          execution.max_depth = max_io_depth;
          const char *directory = storage_env_.sstable_dir_;
          ret = convert_storage_error(block_file_->prepare_blocks(*io_service_,
              {reinterpret_cast<const uint8_t *>(directory), STRLEN(directory)}, execution));
        }
      }
    }
  }
  return ret;
}

int ObServer::start_block_file(const int64_t reserved_size)
{
  int ret = OB_SUCCESS;
  LOG_DBA_INFO_V2(OB_SERVER_BLOCK_MANAGER_START_BEGIN,
                  DBA_STEP_INC_INFO(server_start),
                  "block file open begin.");

  char path[common::OB_MAX_FILE_NAME_LENGTH];
  if (reserved_size < 0) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(databuff_printf(path, sizeof(path), "%s/%s/%s",
      storage_env_.data_dir_, BLOCK_SSTBALE_DIR_NAME, BLOCK_SSTBALE_FILE_NAME))) {
  } else {
    storage_io::BlockOptions options{};
    options.block_size = OB_DEFAULT_MACRO_BLOCK_SIZE;
    options.initial_size = storage_env_.data_disk_size_;
    options.initial_percentage = storage_env_.data_disk_percentage_;
    options.reserved_bytes = reserved_size;
    options.punch_holes = config::_enable_block_file_punch_hole();
    auto opened = block_file_->open_blocks(
        {reinterpret_cast<const uint8_t *>(path), STRLEN(path)}, options);
    ret = convert_block_status(opened.status);
    if (ret != OB_SUCCESS) {
      LOG_WARN("data file open failed", K(ret), K(path),
          "native_error", opened.primary_error.native_code, "error", opened.primary_error.message.c_str());
    }
    auto &summary = opened.directory_summary;
    if (summary.count != 0) {
      LOG_WARN("directory durability unconfirmed; only first failure detail retained", K(ret),
          "failed_flush_count", summary.count, "count_is_lower_bound", summary.count == UINT64_MAX,
          "first_path", ObString(static_cast<int32_t>(summary.first_path.size()),
              reinterpret_cast<const char *>(summary.first_path.data())),
          "native_error", summary.first_error.native_code, "error", summary.first_error.message.c_str());
    }
    if (opened.sync.stage != file_io::SyncStage::Complete) {
      LOG_WARN("data file creation directory sync failed", K(ret), K(path),
          "stage", static_cast<int>(opened.sync.stage), "native_error", opened.sync.primary.native_code,
          "error", opened.sync.primary.message.c_str(), "close_error", opened.sync.close.native_code);
    }
    if (opened.cleanup_close.domain != file_io::ErrorDomain::None
        || opened.cleanup_remove.domain != file_io::ErrorDomain::None
        || opened.cleanup_sync.stage != file_io::SyncStage::Complete) {
      LOG_WARN("data file creation cleanup failed", K(ret), K(path),
          "close_error", opened.cleanup_close.native_code, "remove_error", opened.cleanup_remove.native_code,
          "sync_error", opened.cleanup_sync.primary.native_code, "sync_close_error", opened.cleanup_sync.close.native_code);
    }
  }

  if (ret != OB_SUCCESS) {
    LOG_DBA_ERROR_V2(OB_SERVER_BLOCK_MANAGER_START_FAIL, ret,
                     DBA_STEP_INC_INFO(server_start),
                     "block file open failed. ",
                     "you may find solutions in previous error logs or seek "
                     "help from official technicians.");
  } else {
    LOG_DBA_INFO_V2(OB_SERVER_BLOCK_MANAGER_START_SUCCESS,
                    DBA_STEP_INC_INFO(server_start),
                    "block file open succeeded.");
  }

  return ret;
}

int ObServer::init_server_runtime()
{
  return server_runtime_controller_.init(log_block_mgr_, *io_service_);
}

int ObServer::init_schema(rust::Slice<const table_access::BootstrapVariableRow> variables,
    const storage_io::SchemaRefreshRequests &schema_requests)
{
  int ret = OB_SUCCESS;
  SMART_VAR(share::schema::ObSysVariableSchema, startup_variables) {
    if (OB_NOT_NULL(schema_service_sql_impl_)
        || schema_publish_signal_.is_inited()
        || OB_NOT_NULL(schema_refresh_scheduler_)
        || OB_NOT_NULL(max_id_cache_adapter_)) {
      ret = OB_INIT_TWICE;
    } else if (OB_FAIL(schema_publish_signal_.init())) {
    } else if (!rust_manages_catalog_lifecycle_ && OB_ISNULL(max_id_cache_adapter_ = OB_NEW(
        rootserver::ObMaxIdCacheAdapter,
        ObModIds::OB_SCHEMA_SERVICE,
        local_management_service_))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      LOG_ERROR("failed to allocate max id cache adapter", KR(ret));
    } else if (OB_ISNULL(schema_service_sql_impl_ = OB_NEW(
        share::schema::ObSchemaServiceSQLImpl,
        ObModIds::OB_SCHEMA_SERVICE,
        max_id_cache_adapter_,
        ddl_sql_proxy_,
        schema_service_))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      LOG_ERROR("failed to allocate schema service backend", KR(ret));
    } else if (OB_ISNULL(schema_refresh_scheduler_ = OB_NEW(
        ObSchemaRefreshSchedulerAdapter,
        ObModIds::OB_SCHEMA_SERVICE,
        schema_requests))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      LOG_ERROR("failed to allocate schema refresh scheduler", KR(ret));
    } else if (OB_FAIL(share::schema::ObSchemaServiceSQLImpl::build_startup_variable_schema(
        variables, startup_variables))) {
    } else if (OB_FAIL(schema_service_.init(
        &sql_proxy_,
        schema_status_proxy_,
        gctx_.status_,
        gctx_.in_bootstrap_,
        OB_MAX_VERSION_COUNT,
        *schema_service_sql_impl_,
        *schema_refresh_scheduler_,
        schema_publish_signal_,
        startup_variables))) {
    }
  }

  return ret;
}

int ObServer::init_autoincrement_service()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObAutoincrementService::get_instance().init(&sql_proxy_))) {
  }
  return ret;
}

int ObServer::init_tablet_autoincrement_service()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObTabletAutoincrementService::get_instance().init())) {
  }
  return ret;
}

int ObServer::init_global_kvcache()
{
  int ret = OB_SUCCESS;
  int64_t bucket_num;
  // The capacity is fixed to twice the initial limit by the memory config.
  // The handle pool should support dynamic expansion in the future.
  const int64_t max_cache_size = GMEMCONF.get_kvcache_memory_capacity();
  const int64_t cache_memory_limit = GMEMCONF.get_kvcache_memory_limit();
  const ObKVCacheRuntimeOptions runtime_options(
      config::_cache_wash_interval(),
      cache_memory_limit);
  if (OB_FAIL(ObKVGlobalCache::get_instance().get_suitable_bucket_num(
      cache_memory_limit, bucket_num))) {
  } else if (OB_FAIL(ObKVGlobalCache::get_instance().init(bucket_num,
                                                   max_cache_size,
                                                   ObKVCacheStore::DEFAULT_BLOCK_SIZE,
                                                   0,
                                                   runtime_options))) {
  }

  return ret;
}

int ObServer::init_ob_service(bool need_bootstrap,
    const storage_io::SchemaRefreshRequests &schema_requests,
    const storage_io::StandbyLogPoll &standby_log_poll)
{
  int ret = OB_SUCCESS;
  standby::StandbyConfig standby_config;
  standby_config.self_addr_ = self_addr_;
  standby_config.rpc_port_ = static_cast<int32_t>(config::rpc_port());
  // SeekDB intentionally uses a loopback self address. Promotion-path cycle
  // detection still needs a process-unique identity when different hosts use
  // the same RPC port, so keep routing and identity as separate concepts.
  const trace::UUID promotion_node_uuid = trace::UUID::gen();
  standby_config.promotion_node_id_.set_ipv6_addr(
      promotion_node_uuid.high_,
      promotion_node_uuid.low_,
      standby_config.rpc_port_ > 0 ? standby_config.rpc_port_ : 1);
  standby_config.embedded_mode_ = gctx_.is_embedded_mode();
  standby_config.rpc_service_enabled_ = config::enable_rpc_service();
  standby_config.rpc_tls_enabled_ = config::enable_rpc_tls();
  standby_config.io_timeout_ms_ = config::_data_storage_io_timeout() / 1000L;
  standby_config.operation_timeout_us_ = config::internal_sql_execute_timeout();
  standby_config.boot_role_ = gctx_.server_role_;
  standby_config.config_manager_ = &config_mgr_;
  standby_config.bandwidth_throttle_ = &bandwidth_throttle_;

  if (OB_ISNULL(standby_host_ = OB_NEW(
      StandbyHostAdapter, ObModIds::OB_COMMON_NETWORK, *this, schema_requests, standby_log_poll))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    LOG_ERROR("allocate standby host adapter failed", KR(ret));
  } else if (OB_ISNULL(standby_module_ = OB_NEW(
      standby::StandbyModule, ObModIds::OB_COMMON_NETWORK))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    LOG_ERROR("allocate standby module failed", KR(ret));
  } else if (OB_FAIL(standby_module_->init(standby_config, *standby_host_))) {
    LOG_ERROR("init standby module failed", KR(ret));
  } else if (rust_manages_catalog_lifecycle_) {
    if (OB_FAIL(ObGlobalMergeTableOperator::init(local_store_))) {
      LOG_ERROR("init global merge table operator failed", KR(ret));
    } else if (OB_FAIL(ObColumnChecksumErrorOperator::init(local_store_))) {
      LOG_ERROR("init column checksum error operator failed", KR(ret));
    } else if (OB_FAIL(ObTabletLocalChecksumOperator::init(&local_store_))) {
      LOG_ERROR("init local tablet checksum operator failed", KR(ret));
    } else if (OB_FAIL(OB_TSC_TIMESTAMP.init())) {
      LOG_ERROR("init storage TSC timestamp failed", KR(ret));
    }
  } else if (OB_FAIL(ob_service_.init(sql_proxy_, false))) {
  }
  if (OB_SUCC(ret)) {
    need_bootstrap_ = need_bootstrap;
  }
  return ret;
}

int ObServer::init_local_management_service(const bool need_bootstrap)
{
  int ret = OB_SUCCESS;

  local_management_service_.set_local_command_service(ob_service_);
  if (OB_FAIL(local_management_service_.init(
                 config_mgr_,
                 self_addr_, sql_proxy_,
                 &schema_service_, need_bootstrap))) {
  }

  return ret;
}

int ObServer::init_sql()
{
  int ret = OB_SUCCESS;

  LOG_INFO("init sql");
  if (OB_FAIL(session_mgr_.init())) {
  } else if (OB_FAIL(init_storage_index_hooks())) {
  }

  if (OB_SUCC(ret)) {
    LOG_INFO("init sql done");
  } else {
    LOG_ERROR("init sql fail", KR(ret));
  }
  return ret;
}

int ObServer::init_storage_index_hooks()
{
  int ret = ObRbMemMgr::init_memory_hook();
  if (OB_SUCC(ret)) {
    ret = ObPluginVectorIndexUtils::set_vsag_logger();
  }
  return ret;
}

int ObServer::init_global_context()
{
  int ret = OB_SUCCESS;

  gctx_.schema_service_ = &schema_service_;
  gctx_.config_mgr_ = &config_mgr_;
  gctx_.tablet_operator_ = &tablet_operator_;
  gctx_.local_store_ = &local_store_;
  gctx_.sql_proxy_ = &sql_proxy_;
  gctx_.ddl_sql_proxy_ = &ddl_sql_proxy_;
  gctx_.self_addr_seq_.set_addr(self_addr_);
  gctx_.bandwidth_throttle_ = &bandwidth_throttle_;
  gctx_.start_time_ = start_time_;
  gctx_.warm_up_start_time_ = &warm_up_start_time_;
  gctx_.status_ = SS_INIT;
  gctx_.start_service_time_ = 0;
  gctx_.ssl_key_expired_time_ = 0;
  gctx_.scramble_rand_ = &scramble_rand_;
  gctx_.init();
  gctx_.schema_status_proxy_ = &schema_status_proxy_;
  gctx_.in_bootstrap_ = false;
  gctx_.inited_ = true;

  return ret;
}

int ObServer::parse_role(const ObString &role)
{
  int ret = OB_SUCCESS;

  // Parse role
  if (role.empty()) {
    // Default to PRIMARY
    gctx_.server_role_ = share::ObServerRole::PRIMARY_ROLE;
    LOG_INFO("role not specified, default to PRIMARY");
  } else {
    if (0 == role.case_compare("PRIMARY")) {
      gctx_.server_role_ = share::ObServerRole::PRIMARY_ROLE;
    } else if (0 == role.case_compare("STANDBY")) {
      gctx_.server_role_ = share::ObServerRole::STANDBY_ROLE;
    } else {
      ret = OB_INVALID_ARGUMENT;
      LOG_ERROR("invalid role", K(role));
    }
  }

  if (OB_SUCC(ret)) {
    LOG_INFO("role parsed",
        "role", gctx_.server_role_ == share::ObServerRole::PRIMARY_ROLE
            ? "PRIMARY" : "STANDBY");
  }

  return ret;
}

int ObServer::init_px_target_mgr()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(OB_PX_TARGET_MONITOR.init())) {
  } else {
    LOG_INFO("px target mgr init success");
  }
  return ret;
}

int ObServer::init_storage()
{
  int ret = OB_SUCCESS;

  bool clogdir_is_empty = false;

  if (OB_SUCC(ret)) {
    // Check if the clog directory is empty
    if (OB_FAIL(logservice::ObServerLogBlockMgr::check_clog_directory_is_empty(
            OB_FILE_SYSTEM_ROUTER.get_clog_dir(), clogdir_is_empty))) {
      LOG_ERROR("is_dir_empty fail", K(ret));
    } else if (clogdir_is_empty) {
      LOG_INFO("clog dir is empty");
    }
  }

  if (OB_SUCC(ret)) {
    is_log_dir_empty_ = clogdir_is_empty;
  }

  if (OB_SUCC(ret)) {
    storage_env_.ethernet_speed_ = ethernet_speed_;
  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(OB_STORE_CACHE.init(storage_env_.bf_cache_miss_count_threshold_))) {
    } else if (OB_FAIL(disk_usage_report_task_.init())) {
    }
  }

  if (OB_SUCC(ret)) {
    if (OB_FAIL(ObDDLCtrlSpeedHandle::get_instance().init(server_gtimer_))) {
    }
  }
  return ret;
}

int ObServer::init_tx_data_cache()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(OB_TX_DATA_KV_CACHE.init("tx_data_kv_cache"))) {
  }
  return ret;
}

int ObServer::init_bandwidth_throttle()
{
  int ret = OB_SUCCESS;
  int64_t network_speed = DEFAULT_ETHERNET_SPEED;

  sys_bkgd_net_percentage_ = config::sys_bkgd_net_percentage();
  if (network_speed > 0) {
    int64_t rate = network_speed * sys_bkgd_net_percentage_ / 100;
    if (OB_FAIL(bandwidth_throttle_.init(rate))) {
    } else {
      LOG_INFO("succeed to init_bandwidth_throttle",
          K(sys_bkgd_net_percentage_),
          K(network_speed),
          K(rate));
      ethernet_speed_ = network_speed;
    }
  }
  return ret;
}

int ObServer::reload_config()
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(OB_STORE_CACHE.set_bf_cache_miss_count_threshold(config::bf_cache_miss_count_threshold()))) {
  } else if (OB_ISNULL(standby_module_)) {
    ret = OB_NOT_INIT;
    LOG_WARN("standby module is not initialized", KR(ret));
  } else if (OB_FAIL(standby_module_->reload_config(config::enable_rpc_service()))) {
    LOG_WARN("failed to reload standby gRPC service configuration", KR(ret),
        K(config::enable_rpc_service()));
  }

  return ret;
}

ObServer::ObRefreshCpuFreqTimeTask::ObRefreshCpuFreqTimeTask()
: obs_(nullptr), is_inited_(false)
{}

int ObServer::ObRefreshCpuFreqTimeTask::init(ObServer *obs, common::ObTimer &timer)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
    LOG_ERROR("ObRefreshCpuFreqTimeTask has already been inited", KR(ret));
  } else if (OB_ISNULL(obs)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("ObRefreshCpuFreqTimeTask init with null ptr", KR(ret), K(obs));
  } else {
    obs_ = obs;
    is_inited_ = true;
    if (OB_FAIL(timer.schedule(*this, REFRESH_INTERVAL, true /*schedule repeatly*/))) {
    }
  }
  return ret;
}


void ObServer::ObRefreshCpuFreqTimeTask::runTimerTask()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
    LOG_ERROR("ObRefreshCpuFreqTimeTask has not been inited", KR(ret));
  } else if (OB_ISNULL(obs_)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("ObRefreshCpuFreqTimeTask task got null ptr", KR(ret));
  } else if (OB_FAIL(obs_->refresh_cpu_frequency())) {
  }
}

int ObServer::refresh_cpu_frequency()
{
  int ret = OB_SUCCESS;
  uint64_t cpu_frequency = get_cpufreq_khz();

  if (0 == cpu_frequency) {
    LOG_WARN_RET(OB_ERR_UNEXPECTED, "get cpu frequency failed");
    cpu_frequency = ObServer::DEFAULT_CPU_FREQUENCY;
  }
  if (cpu_frequency != cpu_frequency_) {
    LOG_INFO("Cpu frequency changed", "from", cpu_frequency_, "to", cpu_frequency);
    cpu_frequency_ = cpu_frequency;
  }

  return ret;
}

int ObServer::init_refresh_cpu_frequency()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(refresh_cpu_frequency_task_.init(this, server_gtimer_))) {
  }
  return ret;
}

} // end of namespace observer
} // end of namespace oceanbase

namespace oceanbase::storage_io
{
struct EngineRuntime::State
{
  enum class Phase
  {
    Empty,
    Configuring,
    Configured,
    Opening,
    Open,
    Recovering,
    Recovered,
    Published,
    Syncing,
    ReplayCaughtUp,
    Replayed,
    Ready,
    Closed,
  };

  observer::ObServer &engine = observer::ObServer::get_instance();
  Phase phase = Phase::Empty;
  bool empty_storage = false;
};

EngineRuntime::EngineRuntime(std::unique_ptr<State> state) noexcept
  : state_(std::move(state))
{}

EngineRuntime::~EngineRuntime()
{
  (void)close();
}

std::unique_ptr<EngineRuntime> new_engine_runtime() noexcept
{
  std::unique_ptr<EngineRuntime::State> state(new (std::nothrow) EngineRuntime::State);
  return state
      ? std::unique_ptr<EngineRuntime>(new (std::nothrow) EngineRuntime(std::move(state)))
      : nullptr;
}

int32_t EngineRuntime::configure(const EngineOptions &options,
    rust::Fn<int32_t()> start_logger,
    rust::Fn<int32_t(const EngineOptions &, RuntimeConfiguration &)> configure_instance) noexcept
{
  int ret = OB_SUCCESS;
  if (state_->phase != State::Phase::Empty) {
    return OB_STATE_NOT_MATCH;
  }
  auto &engine = state_->engine;
  observer::ObServerOptions settings;
  settings.embedded_ = options.embedded;
  state_->phase = State::Phase::Configuring;
  ObCurTraceId::SeqGenerator::seed(ObTimeUtility::current_time());
  ObCurTraceId::set("Y0-0000000000000001-0-0");
  ObWarningBuffer::set_warn_log_on(true);
  engine.gctx_.status_ = SS_STARTING;
  const auto initialize = [&]() -> int {
    int ret = OB_SUCCESS;
    if (OB_FAIL(engine.local_store_.init("./store/local"))) {
    } else if (OB_FAIL(engine.config_mgr_.init(engine.local_store_))) {
    } else {
      RuntimeConfiguration configuration(engine);
      if (OB_FAIL(configure_instance(options, configuration))) {
      } else {
        engine.config_mgr_.enable_static_effect();
        lib::g_runtime_enabled = true;
      }
    }
    return ret;
  };
  const auto start_logging = [&] { return start_logger() == 0 ? OB_SUCCESS : OB_ERR_SYS; };
  if (OB_FAIL(engine.prepare_storage_configuration(settings, initialize, start_logging))) {
  } else {
    state_->phase = State::Phase::Configured;
  }
  return ret;
}

const local::Store &RuntimeConfiguration::store() const noexcept
{
  return engine_.local_store_.handle();
}

StorageStartupFacts EngineRuntime::startup_facts() const noexcept
{
  return {rust::String(BLOCK_SSTBALE_DIR_NAME), rust::String(BLOCK_SSTBALE_FILE_NAME),
          standby::StandbyModule::available_in_build()};
}

bool RuntimeConfiguration::check_engine_parameter(rust::Str name, rust::Str value) const noexcept
{
  const std::string key(name.data(), name.size());
  const std::string setting(value.data(), value.size());
  return config::check_parameter(key.c_str(), setting.c_str());
}

int32_t RuntimeConfiguration::prepare_engine(rust::Slice<const uint8_t> ip, uint16_t port) noexcept
{
  int ret = OB_SUCCESS;
  ObAddr address;
  if (ip.size() == 4) {
    const uint32_t ipv4 = (uint32_t{ip[0]} << 24) | (uint32_t{ip[1]} << 16)
                        | (uint32_t{ip[2]} << 8) | uint32_t{ip[3]};
    address.set_ipv4_addr(static_cast<int32_t>(ipv4), port);
  } else if (ip.size() == 16) {
    address.set_ipv6_addr(ip.data(), port);
  }
  if (!address.is_valid()) {
    return OB_INVALID_ARGUMENT;
  }
  if (OB_FAIL(GMEMCONF.reload_config())) {
  } else if (OB_FAIL(engine_.set_running_mode())) {
  } else {
    engine_.self_addr_ = address;
    rpc::g_server_self_addr = address;
    ret = engine_.init_config_module();
  }
  return ret;
}

namespace
{
table_access::RuntimeVariableInputs runtime_variable_inputs(
    const StartupVariables &variables, bool include_overrides)
{
  table_access::RuntimeVariableInputs inputs{};
  inputs.collation = variables.collation;
  const auto copy_values = [](const auto &source, auto &target) {
    target.reserve(source.size());
    for (const auto &value : source) {
      target.push_back({value.name, value.value});
    }
  };
  copy_values(variables.defaults, inputs.defaults);
  if (include_overrides) {
    copy_values(variables.overrides, inputs.overrides);
  }
  return inputs;
}
} // namespace

int32_t EngineRuntime::open(StorageRole role, bool initialize, const StartupVariables &variables,
    rust::Fn<void()> prepare_log_output, const SchemaRefreshRequests &schema_requests,
    const StandbyLogPoll &standby_log_poll) noexcept
{
  if (state_->phase != State::Phase::Configured) {
    return OB_STATE_NOT_MATCH;
  }
  const share::ObServerRole::Role storage_role = role == StorageRole::Standby
      ? share::ObServerRole::STANDBY_ROLE : share::ObServerRole::PRIMARY_ROLE;
  const auto inputs = runtime_variable_inputs(variables, initialize);
  rust::Vec<table_access::BootstrapVariableRow> provisional;
  int ret = table_access::provisional_system_variables(inputs, provisional);
  if (ret != OB_SUCCESS) {
    return ret;
  }

  state_->phase = State::Phase::Opening;
  state_->empty_storage = initialize;
  auto &engine = state_->engine;
  engine.rust_manages_catalog_lifecycle_ = true;
  ret = engine.initialize_storage_services(
      storage_role, state_->empty_storage,
      rust::Slice<const table_access::BootstrapVariableRow>(provisional.data(), provisional.size()),
      prepare_log_output, schema_requests, standby_log_poll);
  if (ret == OB_SUCCESS) {
    engine.gctx_.status_ = SS_STARTING;
    state_->phase = State::Phase::Open;
  }
  return ret;
}

share::schema::ObMultiVersionSchemaService *EngineRuntime::schema_maintenance_cache() const noexcept
{
  return state_->phase == State::Phase::Open ? &state_->engine.schema_service_ : nullptr;
}

bool cached_schema_version(share::schema::ObMultiVersionSchemaService *cache, int64_t &version) noexcept
{
  const int ret = cache->get_runtime_refreshed_schema_version(version);
  if (ret != OB_SUCCESS && ret != OB_ENTRY_NOT_EXIST) {
    LOG_WARN("failed to read refreshed schema version", KR(ret));
  }
  return ret == OB_SUCCESS;
}

int32_t read_replayed_schema_version(
    share::schema::ObMultiVersionSchemaService *cache, int64_t &version) noexcept
{
  int ret = OB_SUCCESS;
  auto *status_proxy = cache->get_schema_status_proxy();
  share::schema::ObRefreshSchemaStatus schema_status;
  if (OB_ISNULL(status_proxy)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(status_proxy->get_refresh_schema_status(schema_status))) {
    LOG_WARN("failed to get schema refresh status", KR(ret));
  } else if (OB_FAIL(cache->get_schema_version_in_inner_table(schema_status, version))) {
    LOG_WARN("failed to get latest schema version", KR(ret));
  }
  return ret;
}

int32_t read_schema_snapshot_timestamp(
    share::schema::ObMultiVersionSchemaService *cache, int64_t &timestamp) noexcept
{
  auto *status_proxy = cache->get_schema_status_proxy();
  if (status_proxy == nullptr) {
    return OB_NOT_INIT;
  }
  share::schema::ObRefreshSchemaStatus status;
  const int ret = status_proxy->get_refresh_schema_status(status);
  if (ret == OB_SUCCESS) {
    timestamp = status.snapshot_timestamp_;
  }
  return ret;
}

int32_t read_storage_ddl_version(bool bounded, int64_t timestamp, int64_t &version) noexcept
{
  share::SCN snapshot;
  if (bounded) {
    const int ret = snapshot.convert_for_inner_table_field(timestamp);
    if (ret != OB_SUCCESS) {
      return ret;
    }
  }
  return share::read_ddl_log_version(version, bounded ? &snapshot : nullptr);
}

void refresh_schema_cache(share::schema::ObMultiVersionSchemaService *cache) noexcept
{
  const int ret = cache->refresh_and_add_schema();
  LOG_INFO("try to async refresh schema", KR(ret));
}

void release_schema_cache(share::schema::ObMultiVersionSchemaService *cache) noexcept
{
  const int ret = cache->try_eliminate_schema_mgr();
  LOG_INFO("try to release schema", KR(ret));
}

void run_standby_log_round(standby::IStandbyLogRound *importer) noexcept
{
  importer->poll_import_once();
}

int32_t EngineRuntime::recover(StorageRole boot_role,
    rust::Fn<int32_t(const local::Store &, StorageRole, bool, StorageReplayProfile &)>
        select_replay_profile, StorageReplayProfile &profile) noexcept
{
  if (state_->phase != State::Phase::Open) {
    return OB_STATE_NOT_MATCH;
  }
  state_->phase = State::Phase::Recovering;
  auto &engine = state_->engine;
  int ret = OB_SUCCESS;
  if (OB_FAIL(engine.prepare_storage_recovery())) {
  } else if (OB_FAIL(select_replay_profile(engine.local_store_.handle(), boot_role,
                          engine.standby_module_->supports_standby(), profile))) {
    LOG_ERROR("failed to select storage replay profile", KR(ret));
  } else {
    share::ObServerRole::Role role = share::ObServerRole::INVALID_ROLE;
    switch (profile.role) {
      case ReplayRole::Primary: role = share::ObServerRole::PRIMARY_ROLE; break;
      case ReplayRole::Standby: role = share::ObServerRole::STANDBY_ROLE; break;
      case ReplayRole::Restore: role = share::ObServerRole::RESTORE_ROLE; break;
    }
    if (role == share::ObServerRole::INVALID_ROLE) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(engine.standby_module_->apply_storage_replay(role,
                        profile.resume_promotion))) {
      LOG_ERROR("failed to apply storage replay profile", KR(ret));
    } else {
      ret = engine.start_storage_replay();
    }
  }
  if (ret == OB_SUCCESS) {
    state_->phase = State::Phase::Recovered;
  }
  return ret;
}

PrimaryCatalogBootstrap::PrimaryCatalogBootstrap(observer::ObServer &engine,
    const table_access::RuntimeVariableInputs &variables) noexcept
    : engine_(engine), schema_(engine.get_schema_service()), variables_(variables),
      configuration_(engine), services_(schema_)
{
}

int32_t PrimaryCatalogBootstrap::create_log_stream() noexcept
{
  auto *service = engine_.ls_service();
  if (service == nullptr) {
    return OB_ERR_UNEXPECTED;
  }
  engine_.gctx_.in_bootstrap_ = true;
  return service->create_ls();
}

int32_t PrimaryCatalogBootstrap::seed_catalog(CatalogJournalVersions &journal) noexcept
{
  rootserver::ObBootstrap bootstrap(schema_);
  share::DdlJournalVersions versions;
  table_access::CatalogBootstrap storage(bootstrap, versions);
  const int ret = storage.valid()
      ? table_access::bootstrap_system_catalog(
          storage, OB_CORE_SCHEMA_VERSION, config::internal_sql_execute_timeout(), variables_)
      : OB_ALLOCATE_MEMORY_FAILED;
  if (ret == OB_SUCCESS) {
    journal.data_version = versions.data;
    journal.index_version = versions.index;
  }
  return ret;
}

int32_t PrimaryCatalogBootstrap::clear_bootstrap_mode() noexcept
{
  auto *schema = schema_.get_schema_service();
  if (schema == nullptr) {
    return OB_ERR_UNEXPECTED;
  }
  schema->set_cluster_schema_status(ObClusterSchemaStatus::NORMAL_STATUS);
  return OB_SUCCESS;
}

StorageFormatVersion storage_format_version() noexcept
{
  constexpr uint64_t version = DATA_CURRENT_VERSION;
  return {OB_VSN_MAJOR(version), OB_VSN_MINOR(version),
          OB_VSN_MAJOR_PATCH(version), OB_VSN_MINOR_PATCH(version)};
}

int32_t CatalogServices::refresh_startup_schema(int64_t timeout_us) noexcept
{
  common::ObTimeoutCtx timeout;
  if (timeout_us > 0) {
    timeout.set_timeout(timeout_us);
  }
  int ret = schema_.refresh_and_add_schema();
  int64_t version = OB_INVALID_VERSION;
  if (ret == OB_SUCCESS) {
    ret = schema_.get_runtime_schema_version(version);
  }
  if (ret == OB_SUCCESS) {
    auto *service = schema_.get_schema_service();
    if (service == nullptr) {
      ret = OB_ERR_SYS;
    } else {
      service->set_refreshed_schema_version(version);
    }
  }
  return ret;
}

bool CatalogServices::writable() const noexcept
{
  return share::server_is_write_enabled();
}

int32_t PrimaryCatalogBootstrap::allocate_revision(int64_t &revision) noexcept
{
  return schema_.gen_new_schema_version(revision);
}

int32_t PrimaryCatalogBootstrap::refresh_catalog_once() noexcept
{
  return schema_.refresh_and_add_schema();
}

int32_t PrimaryCatalogBootstrap::confirmed_catalog_version(int64_t &refreshed) const noexcept
{
  return schema_.get_runtime_refreshed_schema_version(refreshed);
}

CatalogStartupFacts StartupCatalog::facts() const noexcept
{
  return {
    engine_.need_bootstrap_,
    engine_.is_log_dir_empty(),
    share::server_role() == share::ObServerRole::STANDBY_ROLE,
    engine_.standby_module_->supports_standby(),
    engine_.gctx_.is_embedded_mode(),
  };
}

const local::Store &StartupCatalog::store() const noexcept
{
  return engine_.local_store_.handle();
}

int32_t StartupCatalog::activate_storage_role() noexcept
{
  return engine_.standby_module_->activate_storage_role();
}

int32_t StartupCatalog::copy_standby_catalog(
    rust::Slice<const uint8_t> source_ip, uint16_t port, uint64_t &source_end) noexcept
{
  return engine_.standby_module_->copy_standby_catalog(source_ip.data(), source_ip.size(), port, source_end);
}

int32_t StartupCatalog::commit_bootstrap_metadata() noexcept
{
  const int ret = STORAGE_META_SERVICE.commit_bootstrap();
  if (ret == OB_SUCCESS) {
    FLOG_INFO("bootstrap storage metadata committed");
  } else {
    LOG_ERROR("failed to commit bootstrap storage metadata", KR(ret));
  }
  return ret;
}

int32_t EngineRuntime::publish_catalog(const StartupVariables &variables, StorageRole boot_role,
    rust::Fn<int32_t(StorageRole, StartupCatalog &, const StandbyBootstrapSource &, CatalogPublication &)> publish,
    const StandbyBootstrapSource &bootstrap_source,
    CatalogPublication &publication) noexcept
{
  if (state_->phase != State::Phase::Recovered) {
    return OB_STATE_NOT_MATCH;
  }
  table_access::RuntimeVariableInputs inputs{};
  if (state_->empty_storage) {
    inputs = runtime_variable_inputs(variables, true);
    inputs.min_cpu = static_cast<int64_t>(common::get_server_default_min_cpu());
    inputs.workers_per_cpu = config::px_workers_per_cpu_quota();
  }
  auto &engine = state_->engine;
  PrimaryCatalogBootstrap primary(engine, inputs);
  StartupCatalog bootstrap(engine, primary);
  const int ret = publish(boot_role, bootstrap, bootstrap_source, publication);
  if (ret == OB_SUCCESS) {
    engine.need_bootstrap_ = false;
    state_->phase = State::Phase::Published;
  }
  return ret;
}

int32_t EngineRuntime::attach_standby_log_poll() noexcept
{
  if (state_->phase != State::Phase::Published) {
    return OB_STATE_NOT_MATCH;
  }
  return state_->engine.standby_module_->attach_log_poll();
}

int32_t EngineRuntime::start_replay_wait(rust::Fn<int32_t(RuntimeConfiguration &)> reload_engine,
    rust::Fn<int32_t(const local::Store &)> reload_snapshot) noexcept
{
  int ret = OB_SUCCESS;
  if (state_->phase != State::Phase::Published) {
    return OB_STATE_NOT_MATCH;
  }
  auto &engine = state_->engine;
  RuntimeConfiguration configuration(engine);
  if (OB_FAIL(reload_engine(configuration))) {
  } else {
    engine.stop_ = false;
    engine.has_stopped_ = false;
    engine.startup_accel_handler_.destroy();
    if (OB_FAIL(reload_snapshot(engine.local_store_.handle()))) {
    } else {
      state_->phase = State::Phase::Syncing;
    }
  }
  return ret;
}

bool EngineRuntime::runtime_synced() const noexcept
{
  return state_->phase == State::Phase::Syncing
      && state_->engine.server_runtime_controller_.has_synced();
}

int32_t EngineRuntime::wait_for_replay() noexcept
{
  if (state_->phase != State::Phase::Syncing) {
    return OB_STATE_NOT_MATCH;
  }
  int ret = OB_SUCCESS;
  auto &engine = state_->engine;
  if (OB_FAIL(engine.standby_module_->wait_replay_ready([&engine]() { return engine.stop_; }))) {
    LOG_WARN("standby startup replay did not become ready", KR(ret));
  } else {
    state_->phase = State::Phase::ReplayCaughtUp;
  }
  return ret;
}

const local::Store &EngineRuntime::role_store() const noexcept
{
  return state_->engine.local_store_.handle();
}

int32_t EngineRuntime::prepare_promotion_replay(uint64_t cutover_scn, int64_t deadline_us) noexcept
{
  if (state_->phase != State::Phase::Syncing) {
    return OB_STATE_NOT_MATCH;
  }
  return state_->engine.standby_module_->prepare_promotion_replay(cutover_scn, deadline_us);
}

int32_t EngineRuntime::prepare_primary_storage(int64_t deadline_us) noexcept
{
  if (state_->phase != State::Phase::Syncing) {
    return OB_STATE_NOT_MATCH;
  }
  return state_->engine.standby_module_->prepare_primary_storage(deadline_us);
}

int32_t EngineRuntime::after_promotion_commit() noexcept
{
  if (state_->phase != State::Phase::Syncing) {
    return OB_STATE_NOT_MATCH;
  }
  return DEBUG_SYNC(common::AFTER_STANDBY_PRIMARY_ROLE_COMMITTED);
}

int32_t EngineRuntime::publish_primary_storage() noexcept
{
  if (state_->phase != State::Phase::Syncing) {
    return OB_STATE_NOT_MATCH;
  }
  return state_->engine.standby_module_->publish_primary_storage();
}

int32_t EngineRuntime::read_startup_replay(StandbyReplayProgress &progress) const noexcept
{
  if (state_->phase != State::Phase::Syncing) {
    return OB_STATE_NOT_MATCH;
  }
  share::SCN end;
  share::SCN replayed;
  const int ret = state_->engine.standby_module_->read_startup_replay(end, replayed);
  if (ret == OB_SUCCESS) {
    progress.has_end = end.is_valid();
    progress.end_scn = progress.has_end ? end.get_val_for_logservice() : 0;
    progress.has_replayed = replayed.is_valid();
    progress.replayed_scn = progress.has_replayed ? replayed.get_val_for_logservice() : 0;
  }
  return ret;
}

int32_t EngineRuntime::finish_startup_replay() noexcept
{
  if (state_->phase != State::Phase::Syncing) {
    return OB_STATE_NOT_MATCH;
  }
  state_->phase = State::Phase::ReplayCaughtUp;
  return OB_SUCCESS;
}

int32_t EngineRuntime::check_read_clock(bool &readable) const noexcept
{
  if (state_->phase != State::Phase::ReplayCaughtUp) {
    return OB_STATE_NOT_MATCH;
  }
  share::SCN snapshot;
  const int ret = state_->engine.read_timestamp_service()->latest_read_scn(snapshot);
  readable = ret == OB_SUCCESS && snapshot.is_valid_and_not_min();
  return ret == OB_EAGAIN ? OB_SUCCESS : ret;
}

int32_t EngineRuntime::start_catalog_services(rust::Fn<int32_t(CatalogServices &)> initialize) noexcept
{
  if (state_->phase != State::Phase::ReplayCaughtUp) {
    return OB_STATE_NOT_MATCH;
  }
  auto &engine = state_->engine;
  CatalogServices catalog(engine.get_schema_service());
  const int ret = initialize(catalog);
  if (ret == OB_SUCCESS) {
    state_->phase = State::Phase::Replayed;
  }
  return ret;
}

bool EngineRuntime::in_recovery() const noexcept
{
  return share::server_is_recovery_mode();
}

int32_t EngineRuntime::read_catalog_progress(int64_t &baseline, int64_t &refreshed) const noexcept
{
  if (state_->phase != State::Phase::Replayed) {
    return OB_STATE_NOT_MATCH;
  }
  const auto &schema = state_->engine.schema_service_;
  if (!schema.check_inner_stat()) {
    return OB_INNER_STAT_ERROR;
  }
  baseline = schema.schema_store_.get_baseline_schema_version();
  return schema.get_runtime_refreshed_schema_version(refreshed);
}

int32_t EngineRuntime::publish_catalog_baseline(int64_t version, int64_t &published) noexcept
{
  if (state_->phase != State::Phase::Replayed) {
    return OB_STATE_NOT_MATCH;
  }
  auto &schema = state_->engine.schema_service_;
  if (!schema.check_inner_stat()) {
    return OB_INNER_STAT_ERROR;
  }
  schema.schema_store_.update_baseline_schema_version(version);
  published = schema.schema_store_.get_baseline_schema_version();
  return OB_SUCCESS;
}

int32_t EngineRuntime::refresh_timezone_cache() noexcept
{
  if (state_->phase != State::Phase::Replayed && state_->phase != State::Phase::Ready) {
    return OB_STATE_NOT_MATCH;
  }
  return state_->engine.timezone_mgr_.refresh_timezone_info();
}

int32_t EngineRuntime::erase_deadlock_history(int64_t cutoff, int64_t limit) noexcept
{
  if (state_->phase != State::Phase::Replayed && state_->phase != State::Phase::Ready) {
    return OB_STATE_NOT_MATCH;
  }
  share::ObDeadlockEventHistoryTableStorage history;
  const int ret = history.init(&state_->engine.local_store_);
  return ret == OB_SUCCESS ? history.delete_expired(cutoff, limit) : ret;
}

const local::Schema &deadlock_history_schema(uint32_t &report_time) noexcept
{
  report_time = share::deadlock_history::ReportTime;
  return share::deadlock_history::schema();
}

int32_t EngineRuntime::finish_startup() noexcept
{
  if (state_->phase != State::Phase::Replayed) {
    return OB_STATE_NOT_MATCH;
  }
  auto &engine = state_->engine;
  engine.gctx_.status_ = SS_SERVING;
  engine.gctx_.start_service_time_ = ObTimeUtility::current_time();
  state_->phase = State::Phase::Ready;
  return OB_SUCCESS;
}

int32_t EngineRuntime::configure_replication_listener(bool enabled) noexcept
{
  if (state_->phase != State::Phase::Ready) {
    return OB_STATE_NOT_MATCH;
  }
  auto &engine = state_->engine;
  return engine.standby_module_->start_listener(enabled);
}

int32_t EngineRuntime::close() noexcept
{
  int ret = OB_SUCCESS;
  if (state_->phase == State::Phase::Empty || state_->phase == State::Phase::Closed) {
    return ret;
  }
  auto &engine = state_->engine;
  if (state_->phase >= State::Phase::Recovering) {
    engine.set_stop();
    ret = engine.stop(false);
  }
  engine.destroy(false);
  state_->phase = State::Phase::Closed;
  return ret;
}
} // namespace oceanbase::storage_io
