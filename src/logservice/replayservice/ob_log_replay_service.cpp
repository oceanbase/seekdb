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

#define USING_LOG_PREFIX CLOG
#include "logservice/replayservice/ob_log_replay_service.h"

#include "lib/thread/ob_thread_name.h"
#include "logservice/ob_i_log_storage.h"
#include "logservice/wal_adapter/iterator.h"
#include "share/config/ob_server_config.h"
#include "share/ob_define.h"
#include "share/rc/ob_server_runtime.h"

namespace oceanbase
{
namespace logservice
{
using namespace common;
using namespace wal::wal_rs;

ReplayExecutor::ReplayExecutor(::rust::Box<ReplayHandle> runtime, ObILogStorage &storage,
                               const int64_t threads)
  : lib::Threads(threads), runtime_(std::move(runtime)), storage_(storage)
{
  set_run_wrapper(share::server_runtime());
}

ReplayExecutor::~ReplayExecutor()
{
  stop();
  wait();
}

int ReplayExecutor::start()
{
  const int ret = lib::Threads::start();
  if (OB_SUCCESS == ret) {
    started_.store(true, std::memory_order_release);
  }
  return ret;
}

void ReplayExecutor::stop()
{
  replay_stop_ffi(*runtime_);
  lib::Threads::stop();
}

void ReplayExecutor::set_paused(const bool paused)
{
  replay_pause_ffi(*runtime_, paused);
}

int ReplayExecutor::raise_limit(const share::SCN &scn)
{
  return scn.is_valid()
    ? wal::from_rust_code(replay_raise_limit_ffi(*runtime_, scn.get_val_for_logservice()))
    : OB_INVALID_ARGUMENT;
}

ReplayProgress ReplayExecutor::progress() const
{
  return replay_progress_ffi(*runtime_);
}

static int replay_wait_result(const ReplayWait &result, const wal::LSN &target)
{
  int ret = OB_SUCCESS;
  switch (result.code) {
    case ReplayWaitCode::Reached: break;
    case ReplayWaitCode::Timeout: ret = OB_TIMEOUT; break;
    case ReplayWaitCode::Stopped: ret = OB_NOT_RUNNING; break;
    case ReplayWaitCode::RedoError: ret = result.redo_code; break;
    case ReplayWaitCode::WalError: ret = wal::from_rust_code(result.wal_code); break;
    case ReplayWaitCode::InvalidLog: ret = OB_INVALID_DATA; break;
  }
  if (OB_FAIL(ret)) {
    CLOG_LOG(WARN, "replay did not reach target LSN", K(ret), K(target),
             "failure_lsn", result.position.lsn, "failure_scn", result.position.scn);
  }
  return ret;
}

int ReplayExecutor::wait_through(const wal::LSN &target, const int64_t deadline_us)
{
  const auto timeout_us = std::max<int64_t>(0, deadline_us - ObTimeUtility::current_time());
  return replay_wait_result(replay_wait_ffi(*runtime_, target.val_, timeout_us), target);
}

int ReplayExecutor::seal_through(const wal::LSN &target)
{
  int ret = replay_wait_result(replay_seal_ffi(*runtime_, target.val_), target);
  if (OB_SUCC(ret)) {
    wait();
    ret = replay_wait_result(replay_wait_ffi(*runtime_, target.val_, 0), target);
  }
  return ret;
}

static ReplayOutcome classify_replay_result(const int ret)
{
  switch (ret) {
    case OB_SUCCESS:
      return ReplayOutcome::Applied;
    case OB_ALLOCATE_MEMORY_FAILED:
    case OB_EAGAIN:
    case OB_NOT_RUNNING:
    case OB_IO_ERROR:
    case OB_DISK_HUNG:
      return ReplayOutcome::Retry;
    default:
      return ReplayOutcome::Fatal;
  }
}

void ReplayExecutor::run1()
{
  lib::set_thread_name(REPLAY_SERVICE_THREAD_NAME);
  // Threads::start joins partially created workers itself if creation fails.
  // Delay blocking claims until that failure path can no longer run.
  while (!started_.load(std::memory_order_acquire)
         && !static_cast<const lib::Threads &>(*this).has_set_stop()) {
    ob_usleep(1000);
  }
  if (!started_.load(std::memory_order_acquire)) {
    return;
  }

  auto work = replay_work_ffi();
  while (true) {
    const auto claim = replay_claim_ffi(*runtime_, *work);
    if (ReplayClaimCode::Done == claim) {
      break;
    } else if (ReplayClaimCode::RefreshBudget == claim) {
      replay_budget_ffi(*runtime_, storage_.replay_memstore_headroom(),
                        std::max<int64_t>(0, GMEMCONF.get_server_memory_budget()));
    } else {
      const auto info = replay_task_info_ffi(*work);
      const auto payload = replay_payload_ffi(*work);
      const wal::LSN lsn(info.position.lsn);
      share::SCN scn;
      int ret = scn.convert_for_logservice(info.position.scn);
      if (OB_SUCC(ret)) {
        get_replay_queue_index() = info.lane;
        ret = storage_.replay(info.log_type, reinterpret_cast<const char *>(payload.data()),
                              payload.size(), lsn, scn);
        get_replay_queue_index() = -1;
        get_replay_is_writing_throttling() = false;
      }
      const auto outcome = classify_replay_result(ret);
      if (ReplayOutcome::Fatal == outcome) {
        CLOG_LOG(ERROR, "fatal replay handler error", K(ret), K(lsn), K(scn),
                 "log_type", info.log_type);
      }
      replay_report_ffi(*work, outcome, ret);
    }
  }
}
}
}
