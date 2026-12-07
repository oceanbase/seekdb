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

#define USING_LOG_PREFIX LIB
#include "worker.h"

using namespace oceanbase::common;
using namespace oceanbase::lib;

  OB_SERIALIZE_MEMBER(ObRuntimeContext, log_reduction_mode_);


namespace oceanbase {
namespace lib {

void * OB_WEAK_SYMBOL alloc_worker()
{
  static TLOCAL(Worker, worker);
  return (&worker);
}

int OB_WEAK_SYMBOL common_yield()
{
  // do nothing;
  return OB_SUCCESS;
}

}  // namespace lib
}  // namespace oceanbase
__thread Worker *Worker::self_;

Worker::Worker()
    : group_(nullptr),
      allocator_(nullptr),
      session_(nullptr),
      cur_request_(nullptr),
      worker_level_(INT32_MAX),
      curr_request_level_(0),
      is_th_worker_(false),
      timeout_ts_(INT64_MAX),
      ntp_offset_(0),
      disable_wait_(false)
{
  worker_node_.get_data() = this;
}

Worker::~Worker()
{
  if (self_ == this) {
    // We only remove this worker not other worker since the reason
    // described in SET stage.
    self_ = nullptr;
  }
}

Worker::Status Worker::check_wait()
{
  Worker::Status ret_status = WS_NOWAIT;
  int ret = common_yield();
  if (OB_SUCCESS != ret && OB_CANCELED != ret) {
    ret_status = WS_INVALID;
  }
  return ret_status;
}

bool Worker::sched_wait()
{
  return true;
}

bool Worker::sched_run(int64_t waittime)
{
  UNUSED(waittime);
  check_status();
  return true;
}


int64_t Worker::get_timeout_remain() const
{
  return timeout_ts_ - ObTimeUtility::current_time();
}

int64_t Worker::deadline_for_thread()
{
  const auto *worker = self_;
  return worker != nullptr ? worker->get_timeout_ts() : INT64_MAX;
}

int64_t Worker::remaining_timeout_for_thread()
{
  return deadline_for_thread() - ObTimeUtility::current_time();
}

bool Worker::is_timeout() const
{
  // The deadline must be compared against the precise clock: ObClockGenerator::getClock()
  // only advances once per sampling tick, so a deadline that falls inside the current
  // tick window was invisible here while get_timeout_remain() above already reported it
  // as expired. Both checks describe the same deadline and must agree.
  return ObTimeUtility::current_time() >= timeout_ts_;
}
