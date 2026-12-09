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

#define USING_LOG_PREFIX TABLELOCK
#include "storage/tablelock/ob_table_lock_service.h"
#include "storage/tablelock/ob_table_lock_common.h"
#include "lib/time/ob_clock_generator.h"
#include "rust/table_access.h"
#include "share/ob_server_struct.h"

namespace oceanbase
{
using namespace common;
using namespace share;

namespace transaction
{
namespace tablelock
{
int64_t ObTableLockService::ObOBJLockGarbageCollector::GARBAGE_COLLECT_EXEC_INTERVAL = 10_s;
int64_t ObTableLockService::ObOBJLockGarbageCollector::GARBAGE_COLLECT_TIMEOUT = 10_min;

ObTableLockService::ObOBJLockGarbageCollector::ObOBJLockGarbageCollector()
  : timer_(),
    timer_task_(*this),
    last_success_timestamp_(0) {}
ObTableLockService::ObOBJLockGarbageCollector::~ObOBJLockGarbageCollector() {}

int ObTableLockService::ObOBJLockGarbageCollector::start()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(timer_.init("OBJLockGC", common::ObMemAttr("OBJLockGC")))) {
  } else if (OB_FAIL(timer_.schedule(timer_task_,
                                 GARBAGE_COLLECT_EXEC_INTERVAL,
                                 true /* repeat */,
                                 false /* immediate */))) {
  } else {
    LOG_INFO("ObTableLockService::ObOBJLockGarbageCollector starts successfully", K(ret),
             KPC(this));
  }
  return ret;
}

void ObTableLockService::ObOBJLockGarbageCollector::stop()
{
  if (timer_.inited()) {
    timer_.stop();
  }
  LOG_INFO("ObTableLockService::ObOBJLockGarbageCollector stops successfully", KPC(this));
}

void ObTableLockService::ObOBJLockGarbageCollector::wait()
{
  if (timer_.inited()) {
    timer_.wait();
  }
  LOG_INFO("ObTableLockService::ObOBJLockGarbageCollector waits successfully", KPC(this));
}

void ObTableLockService::ObOBJLockGarbageCollector::destroy()
{
  timer_.destroy();
  LOG_INFO("ObTableLockService::ObOBJLockGarbageCollector destroys successfully", KPC(this));
}

void ObTableLockService::ObOBJLockGarbageCollector::run_gc_once_()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(garbage_collect_())) {
    check_and_report_timeout_();
  } else {
    last_success_timestamp_ = ObClockGenerator::getClock();
  }
}

int ObTableLockService::ObOBJLockGarbageCollector::garbage_collect_()
{
  if (!timer_.inited()) {
    return OB_NOT_INIT;
  }
  return table_access::maintain_object_locks(
      ObTimeUtility::current_time(),
      static_cast<int64_t>(ObLockOBJType::OBJ_TYPE_DBMS_LOCK),
      static_cast<int64_t>(ObLockOBJType::OBJ_TYPE_MYSQL_LOCK_FUNC));
}

void ObTableLockService::ObOBJLockGarbageCollector::check_and_report_timeout_()
{
  int ret = OB_SUCCESS;
  int64_t current_timestamp = ObClockGenerator::getClock();
  if (last_success_timestamp_ > current_timestamp) {
    LOG_ERROR("last success timestamp is not correct", K(current_timestamp),
              K(last_success_timestamp_), KPC(this));
  } else if (current_timestamp - last_success_timestamp_ >
                 GARBAGE_COLLECT_TIMEOUT &&
             last_success_timestamp_ != 0) {
    LOG_ERROR("task failed too many times", K(current_timestamp),
              K(last_success_timestamp_), KPC(this));
  }
}

int ObTableLockService::server_module_init(ObTableLockService *&lock_service)
{
  if (lock_service->initialized_) {
    return OB_INIT_TWICE;
  }
  if (!GCTX.self_addr().is_valid()) {
    return OB_INVALID_ARGUMENT;
  }
  lock_service->initialized_ = true;
  return OB_SUCCESS;
}

int ObTableLockService::start()
{
  return initialized_ ? obj_lock_garbage_collector_.start() : OB_NOT_INIT;
}

void ObTableLockService::stop()
{
  obj_lock_garbage_collector_.stop();
}

void ObTableLockService::wait()
{
  obj_lock_garbage_collector_.wait();
}

void ObTableLockService::destroy()
{
  obj_lock_garbage_collector_.destroy();
  initialized_ = false;
}

} // namespace tablelock
} // namespace transaction
} // namespace oceanbase
