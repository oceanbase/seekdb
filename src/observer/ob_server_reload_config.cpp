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

#include "rust/config.h"
#include "rust/sql_nio.h"
#include "rust/storage/storage-io/include/runtime.h"
#include "ob_server_reload_config.h"
#include "storage/tx_storage/ob_memstore_freezer.h"  // previously hidden behind the allocator_mgr.h include chain, make the dependency explicit
#include "share/rc/ob_server_runtime.h"
#include "lib/utility/ob_backtrace.h"
#include "observer/ob_server.h"
#include "observer/ob_server_utils.h"
#include "storage/allocator/ob_shared_memory_allocator_mgr.h"
#include "storage/blocksstable/ob_storage_cache_suite.h"
#include "storage/compaction/ob_tablet_scheduler.h"
#include "storage/meta_store/storage_meta_service.h"
#include "share/io_request.h"
#include "storage/tmp_file/tmp_file_service.h"

#include <string>

using namespace oceanbase::lib;
using namespace oceanbase::common;
using namespace oceanbase::observer;
using namespace oceanbase::storage;
using namespace oceanbase::share;

ObServerReloadConfig::ObServerReloadConfig(
    ObGlobalContext &gctx, const storage_io::BlockOwner &block_file)
  : gctx_(gctx), block_file_(block_file)
{
}

ObServerReloadConfig::~ObServerReloadConfig()
{

}

int ObServerReloadConfig::operator()()
{
  int tmp_ret = OB_SUCCESS;
  int ret = tmp_ret;

  if (!gctx_.is_inited()) {
    ret = tmp_ret = OB_INNER_STAT_ERROR;
  } else {
    if (OB_TMP_FAIL(ObReloadConfig::operator()())) {
    }
    if (OB_TMP_FAIL(OBSERVER.reload_config())) {
    }
    if (!oceanbase::nio::reload_native_listener()) {
      LOG_WARN("invalid TCP keepalive parameters");
    }

  }
  {
    GMEMCONF.reload_config();
    if (auto *tmp_files = OBSERVER.tmp_file_manager(); OB_NOT_NULL(tmp_files)) {
      tmp_files->reload_config();
    }
    OB_LOGGER.set_info_as_wdiag(false);
    // Reload log configuration after applying the latest configuration values.
    if (OB_TMP_FAIL(ObReloadConfig::operator()())) {
    }
      if (OB_TMP_FAIL(OBSERVER.validate_io_threads())) {
        LOG_WARN("changing I/O worker counts requires a restart", K(tmp_ret));
      }
      (void)reload_diagnose_info_config(config::enable_perf_event());
      (void)reload_trace_log_config(config::enable_record_trace_log());


      reload_memstore_freezer_config_();
      reload_scheduler_config_();
  }


  lib::g_runtime_enabled = true;

    common::ObKVGlobalCache::get_instance().reload_config(
        common::ObKVCacheRuntimeOptions(
            config::_cache_wash_interval(),
            GMEMCONF.get_kvcache_memory_limit()));
    int64_t data_disk_size = 0;
    int64_t data_disk_percentage = 0;
    int64_t reserved_size = 0;
    if (OB_TMP_FAIL(ObServerUtils::get_data_disk_info_in_config(data_disk_size,
                                                                data_disk_percentage))) {
    } else if (OB_TMP_FAIL(STORAGE_META_SERVICE.get_reserved_size(reserved_size))) {
    } else if (data_disk_size < 0 || data_disk_percentage < 0 || data_disk_percentage >= 100
        || reserved_size < 0) {
      tmp_ret = OB_INVALID_ARGUMENT;
    } else if (OB_TMP_FAIL(convert_block_status(block_file_.resize_blocks(
        data_disk_size, data_disk_percentage, reserved_size)))) {
    }

  {
    common::g_enable_backtrace = config::_enable_backtrace_function();
  }

  // moved from share ObConfigManager::reload_config(share base must not touch observer components;
  // this function is the original reload_config_func_ call site,order and fail-fast semantics are preserved)
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(::oceanbase::share::server_service<::oceanbase::omt::ObServerRuntimeController>()->refresh_runtime_resources())) {
  }
  return ret;
}

void ObServerReloadConfig::reload_scheduler_config_()
{
  (void) ::oceanbase::share::server_service<::oceanbase::share::ObDagScheduler>()->reload_config();
  (void) ::oceanbase::share::server_service<::oceanbase::compaction::ObTabletScheduler>()->reload_runtime_config();
}


void ObServerReloadConfig::reload_memstore_freezer_config_()
{
  // The memstore freezer must be updated before ObSharedMemAllocMgr.
  ::oceanbase::share::server_service<::oceanbase::storage::ObMemstoreFreezer>()->reload_config();
  ::oceanbase::share::server_service<::oceanbase::share::ObSharedMemAllocMgr>()->update_throttle_config();
}

namespace oceanbase::storage_io
{
bool RuntimeConfiguration::engine_initialized() const noexcept
{
  return engine_.get_gctx().is_inited();
}

int32_t RuntimeConfiguration::reload_bloom_filter_threshold(int64_t threshold) noexcept
{
  return OB_STORE_CACHE.set_bf_cache_miss_count_threshold(threshold);
}

void RuntimeConfiguration::reload_memory_and_temporary_storage() noexcept
{
  (void)GMEMCONF.reload_config();
  if (auto *files = engine_.tmp_file_manager(); files != nullptr) {
    files->reload_config();
  }
}

int32_t RuntimeConfiguration::validate_io_threads() const noexcept
{
  return engine_.validate_io_threads();
}

void RuntimeConfiguration::set_engine_diagnostics(bool statistics, bool trace_log) noexcept
{
  reload_diagnose_info_config(statistics);
  reload_trace_log_config(trace_log);
}

void RuntimeConfiguration::reload_storage_maintenance() noexcept
{
  engine_.reload_config_.reload_memstore_freezer_config_();
  engine_.reload_config_.reload_scheduler_config_();
}

void RuntimeConfiguration::reload_storage_cache(int64_t wash_interval) noexcept
{
  common::ObKVGlobalCache::get_instance().reload_config(
      common::ObKVCacheRuntimeOptions(wash_interval, GMEMCONF.get_kvcache_memory_limit()));
}

int32_t RuntimeConfiguration::resize_data_file() noexcept
{
  int ret = OB_SUCCESS;
  int64_t size = 0;
  int64_t percentage = 0;
  int64_t reserved = 0;
  if (OB_FAIL(observer::ObServerUtils::get_data_disk_info_in_config(size, percentage))) {
  } else if (OB_FAIL(STORAGE_META_SERVICE.get_reserved_size(reserved))) {
  } else {
    ret = convert_block_status(engine_.block_file_->resize_blocks(size, percentage, reserved));
  }
  return ret;
}

void RuntimeConfiguration::set_backtrace_enabled(bool enabled) noexcept
{
  common::g_enable_backtrace = enabled;
}

int32_t RuntimeConfiguration::refresh_runtime_resources() noexcept
{
  return engine_.server_runtime_controller_.refresh_runtime_resources();
}
} // namespace oceanbase::storage_io
