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

#define USING_LOG_PREFIX STORAGE

#include "rust/config.h"
#include "storage/tx_storage/ob_checkpoint_service.h"
#include "share/rc/ob_server_runtime.h"
#include "logservice/ob_log_service.h"
#include "query/change_stream/ob_change_stream_service.h"
#include "share/ob_server_struct.h"
#include "storage/tx_storage/ob_ls_service.h"

namespace oceanbase
{
using namespace share;
using namespace wal;
namespace storage
{
namespace checkpoint
{

int64_t ObCheckPointService::CHECK_CLOG_USAGE_INTERVAL = 2000 * 1000L;
int64_t ObCheckPointService::CHECKPOINT_INTERVAL = 5000 * 1000L;
int64_t ObCheckPointService::TRAVERSAL_FLUSH_INTERVAL = 5000 * 1000L;

// Check the replay backlog on the same cadence as checkpoint publication.
int64_t ObCheckPointService::TRY_ADVANCE_CKPT_INTERVAL = 5LL * 1000LL * 1000LL;

int ObCheckPointService::server_module_init(ObCheckPointService* &m)
{
  return m->init();
}

int ObCheckPointService::init()
{
  int ret = OB_SUCCESS;
  if (IS_INIT) {
    ret = OB_INIT_TWICE;
    LOG_WARN("ObCheckPointService init twice.", K(ret));
  } else if (OB_FAIL(freeze_thread_.init())) {
  } else {
    is_inited_ = true;
    prev_advance_ckpt_task_ts_ = ObClockGenerator::getClock();
  }
  return ret;
}

int ObCheckPointService::start()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(checkpoint_timer_.set_run_wrapper_with_ret(share::server_runtime()))) {
  } else if (OB_FAIL(checkpoint_timer_.init("TxCkpt", ObMemAttr("CheckPointTimer")))) {
  } else if (OB_FAIL(checkpoint_timer_.schedule(checkpoint_task_, CHECKPOINT_INTERVAL, true))) {
  } else if (OB_FAIL(traversal_flush_timer_.set_run_wrapper_with_ret(share::server_runtime()))) {
  } else if (OB_FAIL(traversal_flush_timer_.init("Flush", ObMemAttr("FlushTimer")))) {
  } else if (OB_FAIL(traversal_flush_timer_.schedule(traversal_flush_task_, TRAVERSAL_FLUSH_INTERVAL, true))) {
  } else if (OB_FAIL(check_clog_disk_usage_timer_.set_run_wrapper_with_ret(share::server_runtime()))) {
  } else if (OB_FAIL(check_clog_disk_usage_timer_.init("CKClogDisk", ObMemAttr("DiskUsageTimer")))) {
  } else if (OB_FAIL(check_clog_disk_usage_timer_.schedule(check_clog_disk_usage_task_, CHECK_CLOG_USAGE_INTERVAL, true))) {
  } else if (OB_FAIL(advance_ckpt_timer_.set_run_wrapper_with_ret(share::server_runtime()))) {
  } else if (OB_FAIL(advance_ckpt_timer_.init("AdvanceCKPT", ObMemAttr("AdvanceTimer")))) {
  } else if (OB_FAIL(advance_ckpt_timer_.schedule(advance_ckpt_task_, TRY_ADVANCE_CKPT_INTERVAL, true))) {
  }
  return ret;
}

int ObCheckPointService::stop()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
    LOG_WARN("ObCheckPointService is not initialized", K(ret));
  } else {
    freeze_thread_.stop();
    LOG_INFO("ObCheckPointService stoped");
  }
  checkpoint_timer_.stop();
  traversal_flush_timer_.stop();
  check_clog_disk_usage_timer_.stop();
  advance_ckpt_timer_.stop();
  return ret;
}

void ObCheckPointService::wait()
{
  checkpoint_timer_.wait();
  traversal_flush_timer_.wait();
  check_clog_disk_usage_timer_.wait();
  advance_ckpt_timer_.wait();
  freeze_thread_.wait();
}

int ObCheckPointService::add_ls_freeze_task(
    ObDataCheckpoint *data_checkpoint,
    SCN rec_scn)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(freeze_thread_.add_task(data_checkpoint, rec_scn))) {
  }
  return ret;
}

void ObCheckPointService::destroy()
{
  checkpoint_timer_.destroy();
  traversal_flush_timer_.destroy();
  check_clog_disk_usage_timer_.destroy();
  advance_ckpt_timer_.destroy();
  freeze_thread_.destroy();
  is_inited_ = false;
}

void ObCheckPointService::ObCheckpointTask::runTimerTask()
{
  STORAGE_LOG(INFO, "====== checkpoint timer task ======");
  int ret = OB_SUCCESS;
  DEBUG_SYNC(BEFORE_CHECKPOINT_TASK);
  ObLS *tenant_ls = nullptr;
  query::ObIChangeStreamService *cs_service = nullptr;
  wal::LSN checkpoint_lsn;
  wal::LSN cs_min_dep_lsn;
  if (OB_FAIL(::oceanbase::share::server_service<::oceanbase::storage::ObLSService>()->get_ls(tenant_ls))) {
  } else if (OB_FAIL(tenant_ls->get_data_checkpoint()->check_can_move_to_active_in_newcreate())) {
  } else if (OB_FAIL(tenant_ls->get_checkpoint_executor()->update_clog_checkpoint())) {
  } else if (OB_ISNULL(cs_service =
          share::server_service<query::ObIChangeStreamService>())) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(cs_service->get_min_dep_lsn(cs_min_dep_lsn))) {
  } else {
    checkpoint_lsn = tenant_ls->get_clog_base_lsn();
    if (cs_min_dep_lsn < checkpoint_lsn) {
      FLOG_INFO("[CHECKPOINT] constrain base_lsn by change_stream_min_dep_lsn",
          K(checkpoint_lsn), K(cs_min_dep_lsn));
      checkpoint_lsn = cs_min_dep_lsn;
    }

    if (OB_FAIL(tenant_ls->get_log_handler()->advance_base_lsn(checkpoint_lsn))) {
    } else {
      FLOG_INFO("[CHECKPOINT] advance wal base lsn successfully", K(checkpoint_lsn));
      STORAGE_LOG(INFO, "succeed to update_clog_checkpoint");
    }
  }
}

int ObCheckPointService::flush_to_recycle_clog_()
{
  int ret = OB_SUCCESS;
  int tmp_ret = OB_SUCCESS;

  ObLS *tenant_ls = nullptr;
  bool flushed = false;
  if (OB_FAIL(::oceanbase::share::server_service<::oceanbase::storage::ObLSService>()->get_ls(tenant_ls))) {
  } else if (tenant_ls->get_data_checkpoint()->is_flushing()) {
  } else if (OB_TMP_FAIL(tenant_ls->get_checkpoint_executor()->update_clog_checkpoint())) {
  } else if (OB_TMP_FAIL(tenant_ls->flush_to_recycle_clog())) {
  } else {
    flushed = true;
  }

  return ret;
}

void ObCheckPointService::ObTraversalFlushTask::runTimerTask()
{
  STORAGE_LOG(INFO, "====== traversal_flush timer task ======");
  int ret = OB_SUCCESS;
  ObCurTraceId::init(GCTX.self_addr());
  ObLS *tenant_ls = nullptr;
  if (OB_FAIL(::oceanbase::share::server_service<::oceanbase::storage::ObLSService>()->get_ls(tenant_ls))) {
  } else if (OB_FAIL(tenant_ls->get_checkpoint_executor()->traversal_flush())) {
  } else {
    STORAGE_LOG(INFO, "succeed to traversal_flush");
  }
  ObCurTraceId::reset();
}

void ObCheckPointService::ObCheckClogDiskUsageTask::runTimerTask()
{
  STORAGE_LOG(INFO, "====== check clog disk timer task ======");
  int ret = OB_SUCCESS;
  bool need_flush = false;
  logservice::ObLogService *log_service = ::oceanbase::share::server_service<::oceanbase::logservice::ObLogService>();
  if (OB_ISNULL(log_service)) {
    ret = OB_ERR_UNEXPECTED;
    STORAGE_LOG(ERROR, "unexpected error, ObLogService is nullptr", KP(log_service));
  } else if (OB_FAIL(log_service->check_need_do_checkpoint(need_flush))) {
  } else if (need_flush) {
    (void)checkpoint_service_.flush_to_recycle_clog_();
  }
}

static bool needs_replay_flush(ObLS &ls)
{
  constexpr int64_t REPLAY_THRESHOLD_BYTES = 32L << 20;
  if (ls.is_offline() || ls.get_data_checkpoint()->is_flushing()) {
    return false;
  }

  // Measure from the recovery checkpoint. A change stream can retain older
  // WAL that is not needed for recovery and cannot be freed by a flush.
  const LSN checkpoint = ls.get_clog_base_lsn();
  LSN end;
  return checkpoint.is_valid()
      && OB_SUCCESS == ls.get_log_handler()->get_end_lsn(end)
      && end.is_valid() && end > checkpoint && end - checkpoint >= REPLAY_THRESHOLD_BYTES;
}

void ObCheckPointService::ObAdvanceCkptTask::runTimerTask()
{
  constexpr int64_t MIN_REPLAY_FLUSH_INTERVAL_US = 10L * 1000 * 1000;
  const int64_t interval = config::_advance_checkpoint_interval();
  if (interval == 0) {
    return;
  }

  auto *service = share::server_service<ObCheckPointService>();
  const int64_t now = ObClockGenerator::getClock();
  const int64_t elapsed = now - service->prev_advance_ckpt_task_ts();
  const bool periodic = elapsed > interval;
  if (!periodic && elapsed < MIN_REPLAY_FLUSH_INTERVAL_US) {
    return;
  }

  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  if (OB_FAIL(share::server_service<ObLSService>()->get_ls(ls))) {
    STORAGE_LOG(WARN, "failed to get LS for checkpoint", KR(ret));
  } else if (periodic || needs_replay_flush(*ls)) {
    // Only request persistence. The normal checkpoint task publishes the
    // minimum safe SCN after all outstanding writes have been accounted for.
    if (OB_FAIL(ls->advance_checkpoint_by_flush(
            SCN::max_scn(), INT64_MAX, false /* is_global_freeze */, ObFreezeSourceFlag::CLOG_CHECKPOINT))) {
      STORAGE_LOG(WARN, "failed to request checkpoint flush", KR(ret), K(periodic));
    } else {
      service->set_prev_advance_ckpt_task_ts(now);
      STORAGE_LOG(INFO, "requested checkpoint flush", K(periodic), K(elapsed));
    }
  }
}

} // checkpoint
} // storage
} // oceanbase
