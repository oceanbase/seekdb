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

#define USING_LOG_PREFIX SERVER_OMT
#include "rust/config.h"
#include <inttypes.h>
#include "ob_server_runtime.h"
#include "observer/ob_server.h"   // T3d
#include "share/rc/ob_server_runtime.h"
#include "lib/stat/ob_diagnostic_info_guard.h"
#include "lib/statistic_event/ob_stat_event.h"
#include "share/interrupt/ob_global_interrupt_call.h"
#include "share/ob_cpu_share_calculator.h"

#include "sql/engine/px/ob_px_target_monitor.h"
#include "sql/dtl/ob_dtl_fc_server.h"
#include "lib/worker.h"
#include "storage/ob_file_system_router.h"
#include "share/rc/ob_server_module_init_ctx.h"
#include "sql/engine/px/ob_px_worker.h"
#include "observer/change_stream/ob_change_stream_mgr.h"

using namespace oceanbase::lib;
using namespace oceanbase::common;
using namespace oceanbase::omt;
using namespace oceanbase::rpc;
using namespace oceanbase::share;
using namespace oceanbase::share::schema;
using namespace oceanbase::storage;
using namespace oceanbase::sql::dtl;
using namespace oceanbase::obcall;

#define GET_OTHER_TSI_ADDR(var_name, addr) \
const int64_t var_name##_offset = ((int64_t)addr - (int64_t)pthread_self()); \
decltype(*addr) var_name = *(decltype(addr))(thread_base + var_name##_offset);

extern "C" {
int ob_pthread_create(void **ptr, void *(*start_routine) (void *), void *arg);
int ob_pthread_tryjoin_np(void *ptr);
}
ObServerRuntime::ObServerRuntime()
    : ObServerRuntimeState(),
      meta_lock_(),
      runtime_meta_(),
      total_ddl_thread_cnt_(0),
      gc_thread_(nullptr),
      has_created_(false),
      stopped_(0),
      modules_stopped_(false),
      lock_()
{
}

ObServerRuntime::~ObServerRuntime() {}

int ObServerRuntime::init(const ObServerRuntimeMeta &meta)
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(ObServerRuntimeState::init())) {
  } else {
    if (OB_FAIL(construct_module_init_ctx(meta, module_init_ctx_))) {
    } else {
      runtime_meta_ = meta;
      // Carry the persisted profile selected before runtime construction. The
      // command-line role remains only a fresh-directory fallback.
      set_role(share::server_role());
      set_write_enabled(share::server_is_write_enabled());
      set_recovery_mode(share::server_is_recovery_mode());
      set_min_cpu(meta.runtime_config_.resource_config_.min_cpu());
      set_max_cpu(meta.runtime_config_.resource_config_.max_cpu());
      const int64_t memory_size = static_cast<double>(runtime_meta_.runtime_config_.resource_config_.memory_size());
      set_memory_size(memory_size);

      if (OB_FAIL(create_modules())) {
        // do nothing
      }
    }
  }

  if (OB_FAIL(ret)) {
  } else {
    start();
  }

  return ret;
}

int ObServerRuntime::construct_module_init_ctx(const ObServerRuntimeMeta &meta, share::ObServerModuleInitCtx *&ctx)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(ctx = OB_NEW(share::ObServerModuleInitCtx, ObMemAttr("ModuleInitCtx")))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(OB_FILE_SYSTEM_ROUTER.get_server_clog_dir(ctx->clog_dir_))) {
  } else {
    ctx->wal_disk_soft_target_ = meta.runtime_config_.resource_config_.log_disk_size();
    LOG_INFO("construct_module_init_ctx success", "wal_disk_soft_target", ctx->wal_disk_soft_target_);
  }
  return ret;
}
bool ObServerRuntime::is_hidden()
{
  TCRLockGuard guard(meta_lock_);
  return runtime_meta_.is_hidden_;
}

ObServerRuntimeConfig ObServerRuntime::get_runtime_config()
{
  TCRLockGuard guard(meta_lock_);
  return runtime_meta_.runtime_config_;
}

void ObServerRuntime::set_server_resources(const ObServerRuntimeConfig &runtime_config)
{
  TCWLockGuard guard(meta_lock_);
  runtime_meta_.runtime_config_ = runtime_config;
}

void ObServerRuntime::activate()
{
  TCWLockGuard guard(meta_lock_);
  runtime_meta_.is_hidden_ = false;
}

ERRSIM_POINT_DEF(CREATE_MODULES_FAIL)
int ObServerRuntime::create_modules()
{
  int ret = OB_SUCCESS;
  FLOG_INFO("begin create modules");

  // Publish the single runtime before constructing modules so their thread
  // wrappers can resolve the server context during initialization.
  g_server_runtime = this;

  bool modules_constructed = false;
  if (OB_FAIL(OBSERVER.obs_construct_modules())) {
  } else if (CREATE_MODULES_FAIL) {
    ret = CREATE_MODULES_FAIL;
    LOG_ERROR("create_modules failed because of tracepoint CREATE_MODULES_FAIL",
              K(ret));
  } else if (FALSE_IT(modules_constructed = true)) {
  } else if (OB_FAIL(OBSERVER.obs_init_modules())) {
  } else if (OB_FAIL(OBSERVER.obs_start_modules())) {
  }

  FLOG_INFO("finish create modules", K(ret));

  if (OB_FAIL(ret)) {
    if (modules_constructed) {
      OBSERVER.obs_stop_modules();
      OBSERVER.obs_wait_modules();
    }
    OBSERVER.obs_destroy_modules();
  } else {
    ::oceanbase::share::g_server_modules_ready = true;
  }

  return ret;
}

void* ObServerRuntime::wait(void* t)
{
  int ret = OB_SUCCESS;
  ObServerRuntime* runtime = (ObServerRuntime*)t;
  lib::set_thread_name("UnitGC");
  lib::Thread::update_loop_ts();
  if (!runtime->modules_stopped_) {
    OBSERVER.obs_stop_modules();
    OBSERVER.obs_wait_modules();
    runtime->modules_stopped_ = true;
  }
  LOG_INFO("finish waiting", K(runtime->id()));
  return nullptr;
}

int ObServerRuntime::try_wait()
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(ATOMIC_LOAD(&gc_thread_))) {
    if (!ATOMIC_BCAS(&has_created_, false, true)) {
      // there will be double-try_wait when kill -15 or failure of locking,
      // so we have to tolerate that and return OB_SUCCESS although it is not correct.
      // ret = OB_ERR_UNEXPECTED;
      LOG_WARN("try_wait again after wait successfully, there may be `kill -15` or failure of locking", K(id()), K(modules_stopped_));
    } else {
      // Recalculate after the process-shutdown session cleanup.
      stop();
      if (OB_FAIL(ob_pthread_create(&gc_thread_, wait, this))) {
        ATOMIC_STORE(&has_created_, false);
        LOG_ERROR("runtime gc thread create failed", K(ret), K(errno), K(id()));
      } else {
        ret = OB_EAGAIN;
        LOG_INFO("runtime pthread_create gc thread successfully", K(id()), K(gc_thread_));
      }
    }
  } else {
    if (OB_FAIL(ob_pthread_tryjoin_np(gc_thread_))) {
    } else {
      ATOMIC_STORE(&gc_thread_, nullptr); // avoid try_wait again after wait success
      LOG_INFO("runtime pthread_tryjoin_np successfully", K(id()));
    }
    const int64_t ts = ObTimeUtility::current_time() - ATOMIC_LOAD(&stopped_);
    // only warn for one time in all runtime.
    if (ts >= 3L * 60 * 1000 * 1000 && REACH_TIME_INTERVAL(3L * 60 * 1000 * 1000)) {
      LOG_ERROR_RET(OB_SUCCESS, "runtime destructed for too long time.", K(id()), K(ts));
    }
  }
  return ret;
}

void OB_WEAK_SYMBOL print_all_thread(const char* desc)
{
  UNUSED(desc);
}

void ObServerRuntime::destroy()
{
  ::oceanbase::share::g_server_modules_ready = false;
  print_all_thread("SERVER_RUNTIME_BEFORE_DESTROY");
  OBSERVER.obs_destroy_modules();
  ::oceanbase::share::g_server_runtime = &::oceanbase::share::g_bootstrap_server_runtime;
  ObServerRuntimeState::destroy();

  if (nullptr != module_init_ctx_) {
    common::ob_delete(module_init_ctx_);
    module_init_ctx_ = nullptr;
  }
}

void ObServerRuntime::set_max_cpu(double cpu)
{
  max_cpu_ = cpu;
}

void ObServerRuntime::set_min_cpu(double cpu)
{
  min_cpu_ = cpu;
}

int64_t ObServerRuntime::cpu_quota_concurrency() const
{
  return static_cast<int64_t>(config::cpu_quota_concurrency());
}

int64_t ObServerRuntime::min_worker_cnt() const
{
  return 2 + std::max(static_cast<int64_t>(1L),
             static_cast<int64_t>(min_cpu() * cpu_quota_concurrency()));
}

void ObServerRuntime::on_schema_publish()
{
  // Schema publication now notifies the shared publish signal directly.
}
