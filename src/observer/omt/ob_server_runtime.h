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

#ifndef OCEANBASE_OBSERVER_OMT_OB_SERVER_RUNTIME_H_
#define OCEANBASE_OBSERVER_OMT_OB_SERVER_RUNTIME_H_

#include <stdint.h>
#include <cmath>
#include "lib/time/ob_time_utility.h"
#include "lib/list/ob_dlist.h"
#include "lib/queue/ob_priority_queue.h"
#include "lib/queue/ob_fixed_queue.h"
#include "lib/lock/ob_spin_lock.h"
#include "lib/lock/ob_mutex.h"
#include "lib/atomic/ob_atomic.h"
#include "lib/thread/ob_thread_name.h"
#include "lib/rc/ob_rc.h"
#include "rpc/ob_request.h"
#include "share/system_variable/ob_sys_var_class_type.h"
#include "share/ob_thread_pool.h"
#include "share/rc/ob_server_runtime.h"
#include "share/rc/ob_context.h"
#include "storage/meta_store/ob_server_runtime_meta.h"
#include "lib/lock/ob_tc_rwlock.h"      // TCRWLock

namespace oceanbase
{
namespace observer
{
class ObAllVirtualDumpInfo;
}
namespace omt
{
//================================= ObServerRuntime ====================================//
// Except for get_new_request wakeup_paused_worker recv_request, all
// other functions aren't thread safe.
class ObServerRuntime : public share::ObServerRuntimeState
{
  friend class observer::ObAllVirtualDumpInfo;

public:
  ObServerRuntime();
  virtual ~ObServerRuntime();

  ObServerRuntime(const ObServerRuntime &) = delete;
  ObServerRuntime &operator=(const ObServerRuntime &) = delete;

  int init(const ObServerRuntimeMeta &meta);
  void stop()
  {
    ATOMIC_STORE(&stopped_, ObTimeUtility::current_time());
  }
  void start()
  {
    ATOMIC_STORE(&stopped_, 0);
  }
  int try_wait();
  void destroy();
  bool has_stopped() const { return ATOMIC_LOAD(&stopped_) != 0; }

  bool is_hidden();

  int create_modules();

  share::ObServerRuntimeConfig get_runtime_config();
  void set_server_resources(const share::ObServerRuntimeConfig &runtime_config);
  void activate();

  void set_max_cpu(double cpu);
  void set_min_cpu(double cpu);
  int64_t cpu_quota_concurrency() const;
  int64_t min_worker_cnt() const;
  int64_t cur_ddl_thread_count() {return ATOMIC_LOAD(&total_ddl_thread_cnt_);}
  void inc_ddl_thread_count() { ATOMIC_INC(&total_ddl_thread_cnt_); };
  void dec_ddl_thread_count() { ATOMIC_DEC(&total_ddl_thread_cnt_); };
  bool check_ddl_thread_is_limit(const int64_t cpu_quota_concurrency) { return ATOMIC_LOAD(&total_ddl_thread_cnt_) >= static_cast<int64_t>(min_cpu() * cpu_quota_concurrency); }
  int rdlock();
  int wrlock();
  int try_rdlock();
  int try_wrlock();
  int unlock();
  virtual void on_schema_publish() override;

  TO_STRING_KV("id", id(), K_(runtime_meta), K_(min_cpu), K_(max_cpu),
               "stopped", ATOMIC_LOAD(&stopped_), "server_role", role())
public:
private:
  static void* wait(void* runtime);
  int construct_module_init_ctx(const ObServerRuntimeMeta &meta, share::ObServerModuleInitCtx *&ctx);

protected:

  mutable common::TCRWLock meta_lock_;
  ObServerRuntimeMeta runtime_meta_;

protected:
  // number of active workers the runtime has owned. Only active
  // workers can make progress.
  int64_t total_ddl_thread_cnt_;
  void *gc_thread_;
  bool has_created_;
  int64_t stopped_;
  bool modules_stopped_;

public:
  common::ObLatch lock_;

}; // end of class ObServerRuntime

inline int ObServerRuntime::rdlock()
{
  return lock_.rdlock(common::ObLatchIds::SERVER_RUNTIME_LOCK) == common::OB_SUCCESS
      ? common::OB_SUCCESS
      : common::OB_EAGAIN;
}

inline int ObServerRuntime::wrlock()
{
  uint32_t puid = static_cast<uint32_t>(GETTID());
  return lock_.wrlock(common::ObLatchIds::SERVER_RUNTIME_LOCK, INT64_MAX, &puid) == common::OB_SUCCESS
      ? common::OB_SUCCESS
      : common::OB_EAGAIN;
}

inline int ObServerRuntime::try_rdlock()
{
  return lock_.try_rdlock(common::ObLatchIds::SERVER_RUNTIME_LOCK) == common::OB_SUCCESS
      ? common::OB_SUCCESS
      : common::OB_EAGAIN;
}

inline int ObServerRuntime::try_wrlock()
{
  uint32_t puid = static_cast<uint32_t>(GETTID());
  return lock_.try_wrlock(common::ObLatchIds::SERVER_RUNTIME_LOCK, &puid) == common::OB_SUCCESS
      ? common::OB_SUCCESS
      : common::OB_EAGAIN;
}

inline int ObServerRuntime::unlock()
{
  uint32_t puid = static_cast<uint32_t>(GETTID());
  return lock_.unlock(&puid) == common::OB_SUCCESS
      ? common::OB_SUCCESS
      : common::OB_EAGAIN;
}

} // end of namespace omt
} // end of namespace oceanbase

#endif /* OCEANBASE_OBSERVER_OMT_OB_SERVER_RUNTIME_H_ */
