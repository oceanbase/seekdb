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

#include "lib/time/ob_clock_generator.h"
#include "share/ob_server_struct.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/tablelock/ob_table_lock_live_detector.h"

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
    last_success_timestamp_(0),
    sql_proxy_(nullptr) {}
ObTableLockService::ObOBJLockGarbageCollector::~ObOBJLockGarbageCollector() {}

int ObTableLockService::ObOBJLockGarbageCollector::init(common::ObMySQLProxy &sql_proxy)
{
  int ret = OB_SUCCESS;
  if (OB_NOT_NULL(sql_proxy_)) {
    ret = OB_INIT_TWICE;
  } else {
    sql_proxy_ = &sql_proxy;
  }
  return ret;
}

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
  sql_proxy_ = nullptr;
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
  int ret = OB_SUCCESS;
  if (!timer_.inited()) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(sql_proxy_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(ObTableLockDetector::do_detect_and_clear(*sql_proxy_))) {
  }
  return ret;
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

int ObTableLockService::server_module_init(
    ObTableLockService* &lock_service,
    query::ObIDeadlockSessionService &session_service)
{
  return lock_service->init(session_service);
}

int ObTableLockService::init(
    query::ObIDeadlockSessionService &session_service)
{
  int ret = OB_SUCCESS;

  if (OB_NOT_NULL(session_service_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_UNLIKELY(!GCTX.self_addr().is_valid()) ||
             OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_INVALID_ARGUMENT;
    LOG_WARN("invalid argument", K(ret), K(GCTX.self_addr()),
             KP(GCTX.sql_proxy_));
  } else {
    if (OB_FAIL(obj_lock_garbage_collector_.init(*GCTX.sql_proxy_))) {
    } else {
      session_service_ = &session_service;
    }
  }

  if (OB_FAIL(ret)) {
    destroy();
  }

  return ret;
}

int ObTableLockService::start()
{
  obj_lock_garbage_collector_.start();
  return OB_SUCCESS;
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
  session_service_ = nullptr;
}

} // namespace tablelock
} // namespace transaction
} // namespace oceanbase
