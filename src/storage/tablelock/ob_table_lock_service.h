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

#ifndef OCEANBASE_STORAGE_TABLELOCK_OB_TABLE_LOCK_SERVICE_H_
#define OCEANBASE_STORAGE_TABLELOCK_OB_TABLE_LOCK_SERVICE_H_

#include <stdint.h>

#include "lib/task/ob_timer.h"

namespace oceanbase
{
namespace common
{
class ObMySQLProxy;
}
namespace query
{
class ObIDeadlockSessionService;
}

namespace transaction
{

namespace tablelock
{

// Runs the SQL session owner check for object locks held by the Rust engine.
class ObTableLockService final
{
public:
  ObTableLockService()
    : session_service_(nullptr) {}
  ~ObTableLockService() {}
  int init(query::ObIDeadlockSessionService &session_service);
  static int server_module_init(
      ObTableLockService* &lock_service,
      query::ObIDeadlockSessionService &session_service);
  int start();
  void stop();
  void wait();
  void destroy();
  query::ObIDeadlockSessionService &get_deadlock_session_service()
  {
    OB_ASSERT(nullptr != session_service_);
    return *session_service_;
  }

private:
  class ObOBJLockGarbageCollector
  {
  public:
    ObOBJLockGarbageCollector();
    ~ObOBJLockGarbageCollector();
    int init(common::ObMySQLProxy &sql_proxy);
    int start();
    void stop();
    void wait();
    void destroy();

    TO_STRING_KV(KP(this),
                 K_(last_success_timestamp));
  private:
    class TimerTask : public common::ObTimerTask
    {
    public:
      explicit TimerTask(ObOBJLockGarbageCollector &collector) : collector_(collector) {}
      virtual ~TimerTask() = default;
      void runTimerTask() override { collector_.run_gc_once_(); }
    private:
      ObOBJLockGarbageCollector &collector_;
    };
  private:
    void run_gc_once_();
    int garbage_collect_();
    void check_and_report_timeout_();
  public:
    static int64_t GARBAGE_COLLECT_EXEC_INTERVAL;
    static int64_t GARBAGE_COLLECT_TIMEOUT;
  private:
    common::ObTimer timer_;
    TimerTask timer_task_;
    int64_t last_success_timestamp_;
    common::ObMySQLProxy *sql_proxy_;
  };

  DISALLOW_COPY_AND_ASSIGN(ObTableLockService);

  query::ObIDeadlockSessionService *session_service_;
  ObOBJLockGarbageCollector obj_lock_garbage_collector_;
};
}
}
}

#endif /* OCEANBASE_STORAGE_TABLELOCK_OB_TABLE_LOCK_SERVICE_H_ */
