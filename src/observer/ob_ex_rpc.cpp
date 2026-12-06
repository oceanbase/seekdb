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
// ex_rpc in-process dispatch.
//  - sync_call: runs the op on the server runtime ReqWorker (real ObThWorker:
//    full check_status / interrupt / trace / big stack / per-op timeout) and waits,
//    exactly reproducing the former loopback sync RPC (recv_request to self + wait).
//  - async_call: fire-and-forget on the same runtime ReqWorker (no separate pool).
#include "share/ob_ex_rpc.h"
#include "share/rc/ob_server_runtime.h"
#include "share/rpc/ob_server_task.h"
#include "rpc/frame/ob_req_processor.h"
#include "observer/omt/ob_server_runtime_controller.h"
#include "share/ob_server_struct.h"
#include "lib/worker.h"
#include "lib/lock/ob_futex.h"
#include "lib/time/ob_clock_generator.h"
#include "lib/profile/ob_trace_id.h"
#include <time.h>

namespace oceanbase {
namespace ex_rpc {
using namespace oceanbase::common;
using namespace oceanbase::lib;

int sync_call_internal(int64_t, std::function<int()>)
{
  return OB_NOT_SUPPORTED;
}

int async_call_internal(std::function<void()>)
{
  return OB_NOT_SUPPORTED;
}

} // namespace ex_rpc
} // namespace oceanbase
