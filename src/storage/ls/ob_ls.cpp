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

#include "storage/multi_data_source/runtime_utility/common_define.h"
#include "share/rc/ob_server_runtime.h"
#define USING_LOG_PREFIX STORAGE

#include <new>
#include "data_plane/ob_log_service_handler.h"
#include "logservice/ob_log_service.h"
#include "storage/compaction/ob_tablet_scheduler.h"
#include "storage/compaction/ob_tablet_merge_ctx.h"
#include "storage/compaction/ob_medium_compaction_func.h"
#include "storage/ls/ob_ls.h"
#include "storage/ls/rust_transaction_runtime.h"
#include "storage/ls/transaction_sstable_writer.h"
#include "storage/compaction/ob_freeze_info_mgr.h"
#include "share/ob_debug_sync.h"
#include "storage/meta_store/storage_meta_service.h"
#include "rust/tablet_storage.h"
#include "storage/ls/ob_i_ls_runtime_adapter.h"
#include "storage/tablet/ob_tablet_iterator.h"
#include "storage/tablet/ob_tablet_obj_load_helper.h"
#include "storage/ls/ob_timestamp_service.h"
#include "storage/ls/ob_trans_id_service.h"
#include "storage/tx_storage/ob_memstore_freezer.h"
#include "storage/tx_storage/ob_ls_service.h"

namespace oceanbase
{
using namespace share;
using namespace logservice;
using namespace transaction;

namespace storage
{

using namespace checkpoint;
using namespace mds;

const share::SCN ObLS::LS_INNER_TABLET_FROZEN_SCN = share::SCN::base_scn();

ObLS::ObLS(storage_io::BlockOwner &block_file)
  : replay_handler_(),
    ls_freezer_(this),
    ls_sync_tablet_seq_handler_(),
    ls_ddl_log_handler_(),
    vector_idx_scheduler_(nullptr),
    block_file_(block_file),
    is_inited_(false),
    running_state_(),
    switch_epoch_(0),
    is_local_append_mode_(false),
    ls_meta_()
{}

ObLS::~ObLS()
{
  destroy();
}

int ObLS::init(const ObRestoreStatus &restore_status,
               const SCN &create_scn,
               const wal::LSN &clog_base_lsn)
{
  int ret = OB_SUCCESS;
  int tmp_ret = OB_SUCCESS;
  ObLogService *logservice = ::oceanbase::share::server_service<::oceanbase::logservice::ObLogService>();
  if (IS_INIT) {
    ret = OB_INIT_TWICE;
  } else if (OB_FAIL(ls_meta_.init(restore_status, create_scn, clog_base_lsn))) {
  } else if (OB_FAIL(ls_freezer_.init(this))) {
  } else {
    common::ObInOutBandwidthThrottle *bandwidth_throttle = GCTX.bandwidth_throttle_;
    if (OB_ISNULL(bandwidth_throttle)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ls_tablet_svr_.init(this))) {
    } else if (OB_FAIL(checkpoint_executor_.init(this, get_log_handler()))) {
    } else if (OB_FAIL(data_checkpoint_.init(this))) {
    } else if (OB_FAIL(checkpoint_units_.register_common_checkpoint(checkpoint::DATA_CHECKPOINT_TYPE, &data_checkpoint_))) {
    } else if (OB_FAIL(ls_sync_tablet_seq_handler_.init(this))) {
    } else if (OB_FAIL(ls_ddl_log_handler_.init(this))) {
    } else if (OB_FAIL(keep_alive_ls_handler_.init(get_log_handler()))) {
    } else if (OB_FAIL(ls_wrs_handler_.init())) {
    } else if (OB_FAIL(tablet_gc_handler_.init(this))) {
    } else if (OB_FAIL(tablet_empty_shell_handler_.init(this))) {
    } else if (OB_FAIL(reserved_snapshot_mgr_.init(this, &log_handler_))) {
    } else if (OB_FAIL(reserved_snapshot_clog_handler_.init(this))) {
    } else if (OB_FAIL(medium_compaction_clog_handler_.init(this))) {
    } else if (OB_FAIL(register_to_service_())) {
    } else {
      is_inited_ = true;
      LOG_INFO("ls init success");
    }
    // do some rollback work
    if (OB_FAIL(ret)) {
      destroy();
    }
  }
  return ret;
}

int ObLS::create_ls(const wal::BaseInfo &wal_base_info)
{
  int ret = OB_SUCCESS;
  int tmp_ret = OB_SUCCESS;
  bool is_wal_exist = false;
  bool need_retry = false;
  static const int64_t SLEEP_TS = 100_ms;
  int64_t retry_cnt = 0;
  ObLogService *logservice = ::oceanbase::share::server_service<::oceanbase::logservice::ObLogService>();
  if (!is_inited_) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(logservice->check_wal_exist(is_wal_exist))) {
  } else if (is_wal_exist) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("wal should not exist now", K(ret), K_(ls_meta));
  } else if (OB_FAIL(logservice->create_ls(wal_base_info, log_handler_))) {
  } else {
    if (OB_FAIL(ret)) {
      do {
        // TODO: yanyuan.cxf every remove disable or stop function need be re-entrant
        need_retry = false;
        if (OB_TMP_FAIL(remove_ls())) {
          need_retry = true;
          LOG_WARN("remove_ls from disk failed", K(tmp_ret), K_(ls_meta));
        }
        if (need_retry) {
          retry_cnt++;
          ob_usleep(SLEEP_TS);
          if (retry_cnt % 100 == 0) {
            LOG_ERROR("remove_ls from disk cost too much time", K(tmp_ret), K(need_retry), K_(ls_meta));
          }
        }
      } while (need_retry);
    }
  }
  return ret;
}

int ObLS::load_ls()
{
  int ret = OB_SUCCESS;
  ObLogService *logservice = ::oceanbase::share::server_service<::oceanbase::logservice::ObLogService>();
  bool is_wal_exist = false;

  if (OB_FAIL(logservice->check_wal_exist(is_wal_exist))) {
  } else if (!is_wal_exist) {
    ret = OB_LOG_MISSING;
    LOG_WARN("wal is missing", KR(ret), K_(ls_meta));
  } else if (OB_FAIL(logservice->add_ls(log_handler_))) {
  } else {
    // TODO: add_ls has no interface to rollback now, something can not rollback.
    if (OB_FAIL(ret)) {
    }
  }
  return ret;
}

int ObLS::remove_ls()
{
  int ret = OB_SUCCESS;
  int tmp_ret = OB_SUCCESS;
  ObLogService *logservice = ::oceanbase::share::server_service<::oceanbase::logservice::ObLogService>();
  if (!is_inited_) {
    ret = OB_NOT_INIT;
  } else {
    if (OB_FAIL(logservice->remove_ls(log_handler_))) {
    }
  }
  LOG_INFO("remove ls from disk", K(ret), K(ls_meta_));
  return ret;
}

int ObLS::set_start_work_state()
{
  return ls_meta_.set_start_work_state();
}

int ObLS::set_start_restore_state()
{
  return ls_meta_.set_start_restore_state();
}

int ObLS::set_remove_state()
{
  return ls_meta_.set_remove_state();
}

ObLSPersistentState ObLS::get_persistent_state() const
{
  return ls_meta_.get_persistent_state();
}

int ObLS::finish_create_ls()
{
  return running_state_.create_finish();
}

int ObLS::stop()
{
  int64_t read_lock = 0;
  int64_t write_lock = LSLOCKALL;

  ObLSLockGuard lock_myself(this, lock_, read_lock, write_lock);
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(stop_())) {
  } else if (OB_FAIL(running_state_.stop())) {
  }
  return ret;
}

int ObLS::stop_()
{
  int ret = OB_SUCCESS;

  keep_alive_ls_handler_.stop();
  if (OB_FAIL(log_handler_.stop())) {
  }
  ls_tablet_svr_.stop();
  stop_vector_idx_scheduler_();

  return ret;
}

void ObLS::wait()
{
  ObTimeGuard time_guard("ObLS::wait", 10 * 1000 * 1000);
  int64_t read_lock = LSLOCKALL;
  int64_t write_lock = 0;
  bool wait_finished = true;
  int64_t start_ts = ObTimeUtility::current_time();
  int64_t retry_times = 0;

  do {
    retry_times++;
    {
      ObLSLockGuard lock_myself(this, lock_, read_lock, write_lock);
    }
    if (!wait_finished) {
      ob_usleep(100 * 1000); // 100 ms
      if (retry_times % 100 == 0) { // every 10 s
        LOG_WARN_RET(OB_ERR_UNEXPECTED, "ls wait not finished.", K(ls_meta_), K(start_ts));
      }
    }
  } while (!wait_finished);
}

void ObLS::wait_()
{
  ObTimeGuard time_guard("ObLS::wait", 10 * 1000 * 1000);
  bool wait_finished = true;
  int64_t start_ts = ObTimeUtility::current_time();
  int64_t retry_times = 0;
  do {
    retry_times++;
    if (vector_idx_scheduler_timer_.inited()) {
      vector_idx_scheduler_timer_.wait();
    }
    if (!wait_finished) {
      ob_usleep(100 * 1000); // 100 ms
      if (retry_times % 100 == 0) { // every 10 s
        LOG_WARN_RET(OB_ERR_UNEXPECTED, "ls wait not finished.", K(ls_meta_), K(start_ts));
      }
    }
  } while (!wait_finished);
}

int ObLS::prepare_for_safe_destroy()
{
  return prepare_for_safe_destroy_();
}

// a class should implement prepare_for_safe_destroy() if it has
// resource which depend on ls. the resource here is refer to all kinds of
// memtables which are delayed GC in t3m due to performance problem.
int ObLS::prepare_for_safe_destroy_()
{
  return ls_tablet_svr_.prepare_for_safe_destroy();
}

void ObLS::destroy()
{
  int tmp_ret = OB_SUCCESS;
  FLOG_INFO("ObLS destroy", K(this), K(*this), K(lbt()));
  if (running_state_.is_running()) {
    if (OB_TMP_FAIL(offline_())) {
    }
  }
  if (OB_TMP_FAIL(stop_())) {
  } else {
    wait_();
    if (OB_TMP_FAIL(prepare_for_safe_destroy_())) {
    }
  }
  unregister_from_service_();
  ls_tablet_svr_.destroy();
  keep_alive_ls_handler_.destroy();
  checkpoint_units_.reset();
  checkpoint_executor_.reset();
  log_handler_.destroy();
  ls_meta_.reset();
  ls_sync_tablet_seq_handler_.reset();
  ls_ddl_log_handler_.reset();
  tablet_gc_handler_.reset();
  tablet_empty_shell_handler_.reset();
  reserved_snapshot_mgr_.destroy();
  reserved_snapshot_clog_handler_.reset();
  medium_compaction_clog_handler_.reset();
  is_inited_ = false;
}

int ObLS::offline_compaction_()
{
  int ret = OB_SUCCESS;
  if (FALSE_IT(ls_freezer_.offline())) {
  } else if (OB_FAIL(::oceanbase::share::server_service<::oceanbase::compaction::ObTabletScheduler>()->check_ls_compaction_finish())) {
  }
  return ret;
}

int ObLS::finish_local_replay_(const int64_t deadline_us)
{
  int ret = OB_SUCCESS;
  wal::LSN end_lsn;
  logservice::ObLogService *log_service = ::oceanbase::share::server_service<::oceanbase::logservice::ObLogService>();
  if (OB_FAIL(log_handler_.get_end_lsn(end_lsn))) {
  } else if (OB_FAIL(log_service->finish_replay(end_lsn, deadline_us))) {
    LOG_WARN("finish local replay failed", K(ret), K(end_lsn), K(deadline_us));
  }
  if (OB_SUCC(ret)) {
    if (!rust_transaction_runtime_) {
      ret = OB_NOT_INIT;
    } else if (OB_FAIL(rust_transaction_runtime_->seal(end_lsn))) {
      LOG_WARN("failed to seal Rust transaction replay", K(ret), K(end_lsn));
    }
  }
  return ret;
}

int ObLS::start_local_log_(const int64_t deadline_us, const bool activate_handlers)
{
  const bool rust_runtime_started =
      rust_transaction_runtime_ && rust_transaction_runtime_->running_engine() != nullptr;
  int ret = rust_runtime_started ? OB_SUCCESS : finish_local_replay_(deadline_us);
  if (OB_SUCC(ret) && OB_FAIL(log_handler_.set_local_append_enabled(true))) {
    LOG_WARN("failed to enable local append", K(ret));
  } else if (OB_SUCC(ret)) {
    if (!activate_handlers) {
      is_local_append_mode_ = true;
    } else if (OB_FAIL(activate_local_append_())) {
      const int fence_ret = log_handler_.set_local_append_enabled(false);
      if (OB_SUCCESS != fence_ret) {
        LOG_ERROR("failed to fence local append after activation error", K(ret), K(fence_ret));
      }
    } else {
      is_local_append_mode_ = true;
    }
  }
  return ret;
}

int ObLS::prepare_local_append_(const int64_t deadline_us)
{
  int ret = OB_SUCCESS;
  if (is_local_append_mode_) {
    LOG_INFO("local append infrastructure is already ready", K_(ls_meta));
  } else if (OB_FAIL(start_local_log_(deadline_us, false /*activate_handlers*/))) {
    LOG_WARN("failed to prepare local append infrastructure", K(ret), K_(ls_meta));
  }
  return ret;
}

int ObLS::activate_local_append_()
{
  int ret = OB_SUCCESS;
  if (!rust_transaction_runtime_) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(rust_transaction_runtime_->promote())) {
    LOG_WARN("failed to activate Rust transaction runtime", K(ret), K_(ls_meta));
  } else if (OB_FAIL(local_log_handler_set_.activate())) {
    LOG_WARN("failed to activate local append handlers", K(ret));
  } else {
    checkpoint_executor_.online();
  }
  return ret;
}

int ObLS::fence_local_append_(const int64_t deadline_us)
{
  int ret = OB_SUCCESS;
  // Keep replay disabled: prepare-to-standby only seals this process's append
  // side. The restart path selects and activates the standby replay profile.
  if (OB_FAIL(log_handler_.set_local_append_enabled(false))) {
  } else {
    local_log_handler_set_.deactivate();
    log_handler_.wait_append_sync();
    if (OB_FAIL(log_handler_.wait_fenced_local_append(deadline_us))) {
      LOG_WARN("failed to drain fenced WAL appends", K(ret));
    } else {
      LOG_INFO("local append is fenced for the remaining process lifetime", K_(ls_meta));
    }
  }
  return ret;
}

int ObLS::stop_local_log_(const int64_t deadline_us)
{
  int ret = OB_SUCCESS;
  bool is_done = false;
  wal::LSN end_lsn;
  logservice::ObLogApplyService *apply_service = ::oceanbase::share::server_service<::oceanbase::logservice::ObLogService>()->get_log_apply_service();
  if (OB_FAIL(log_handler_.set_local_append_enabled(false))) {
    return ret;
  }
  local_log_handler_set_.deactivate();
  if (OB_FAIL(apply_service->wait_append_sync())) {
  } else if (OB_FAIL(log_handler_.wait_fenced_local_append(deadline_us))) {
  }
  // A durable WAL tail may still have flush notifications and callbacks to deliver.
  while (OB_SUCC(ret) && !is_done) {
    if (OB_FAIL(apply_service->is_apply_done(is_done, end_lsn))) {
    } else if (!is_done && ObTimeUtility::current_time() >= deadline_us) {
      ret = OB_TIMEOUT;
      LOG_WARN("wait local apply timed out", K(ret), K(end_lsn), K(deadline_us));
    } else if (!is_done) {
      ob_usleep(5 * 1000);
    }
  }
  if (OB_SUCC(ret) && OB_FAIL(apply_service->stop_local_append())) {
    LOG_WARN("failed to stop local apply", K(ret));
  } else if (OB_SUCC(ret)) {
    is_local_append_mode_ = false;
  }
  return ret;
}

int ObLS::offline_()
{
  int ret = OB_SUCCESS;

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (running_state_.is_stopped()) {
    LOG_INFO("ls is stopped state, do nothing", K(ret), K(ls_meta_));
  } else if (OB_FAIL(running_state_.pre_offline())) {
  } else if (OB_FAIL(offline_advance_epoch_())) {
  } else if (FALSE_IT(checkpoint_executor_.offline())) {
    LOG_WARN("checkpoint executor offline failed", K(ret), K(ls_meta_));
  } else if (is_local_append_mode_ && OB_FAIL(stop_local_log_())) {
  } else if (OB_FAIL(log_handler_.offline())) {
  } else if (OB_FAIL(ls_tablet_svr_.set_frozen_for_all_memtables())) {
  }
  // make sure no new dag(tablet_gc_handler may generate new dag) is generated after offline offline_compaction_
  else if (OB_FAIL(tablet_gc_handler_.offline())) {
  } else if (OB_FAIL(offline_compaction_())) {
  } else if (OB_FAIL(ls_wrs_handler_.offline())) {
  } else if (OB_FAIL(ls_ddl_log_handler_.offline())) {
  } else if (OB_FAIL(ls_tablet_svr_.offline())) {
  } else if (OB_FAIL(tablet_empty_shell_handler_.offline())) {
  } else if (OB_FAIL(running_state_.post_offline())) {
  } else {
    rust_transaction_runtime_.reset();
  }

  return ret;
}

int ObLS::offline()
{
  int ret = OB_SUCCESS;
  int64_t read_lock = 0;
  int64_t write_lock = LSLOCKALL;
  int64_t start_ts = ObTimeUtility::current_time();
  int64_t retry_times = 0;

  do {
    retry_times++;
    {
      ObLSLockGuard lock_myself(this, lock_, read_lock, write_lock);
      if (OB_FAIL(offline_())) {
      }
    }
    if (OB_EAGAIN == ret) {
      ob_usleep(100 * 1000); // 100 ms
      if (retry_times % 100 == 0) { // every 10 s
        LOG_WARN_RET(OB_ERR_TOO_MUCH_TIME, "ls offline use too much time.", K(ls_meta_), K(start_ts));
      }
    }
  } while (OB_EAGAIN == ret);
  FLOG_INFO("ls offline end", KR(ret));
  return ret;
}

int ObLS::online_compaction_()
{
  int ret = OB_SUCCESS;
  ls_freezer_.online();
  return ret;
}

int ObLS::offline_advance_epoch_()
{
  int ret = OB_SUCCESS;
  if (ATOMIC_LOAD(&switch_epoch_) & 1) {
    ATOMIC_AAF(&switch_epoch_, 1);
    LOG_INFO("offline advance epoch", K(ret), K(ls_meta_), K_(switch_epoch));
  } else {
    LOG_INFO("offline not advance epoch(maybe repeat call)", K(ret), K(ls_meta_), K_(switch_epoch));
  }
  return ret;
}

int ObLS::online_advance_epoch_()
{
  int ret = OB_SUCCESS;
  if (ATOMIC_LOAD(&switch_epoch_) & 1) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("switch_epoch_ is odd, means online already", K(ret));
  } else {
    ATOMIC_AAF(&switch_epoch_, 1);
    LOG_INFO("online advance epoch", K(ret), K(ls_meta_), K_(switch_epoch));
  }
  return ret;
}

template <typename GetReplay, typename GetLocal, typename GetCheckpoint>
int ObLS::register_log_handlers_(const logservice::ObLogBaseType type,
                                 GetReplay get_replay, GetLocal get_local, GetCheckpoint get_checkpoint)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(replay_handler_.register_handler(type, get_replay()))) {
  } else if (OB_FAIL(local_log_handler_set_.register_handler(
                 type, get_local()))) {
    replay_handler_.unregister_handler(type);
  } else if (OB_FAIL(checkpoint_executor_.register_handler(
                 type, get_checkpoint()))) {
    LOG_WARN("checkpoint handler register failed", K(ret), K(type), K(ls_meta_));
    local_log_handler_set_.unregister_handler(type);
    replay_handler_.unregister_handler(type);
  }
  return ret;
}

int ObLS::register_vector_index_log_handler_(
    const logservice::ObLogBaseType type,
    data_plane::ObIVectorIndexLogHandler &handler)
{
  return register_log_handlers_(type,
      [&handler]() { return &handler.replay_handler(); },
      [&handler]() { return &handler.local_handler(); },
      [&handler]() { return &handler.checkpoint_handler(); });
}

void ObLS::unregister_log_handlers_(
    const logservice::ObLogBaseType type)
{
  replay_handler_.unregister_handler(type);
  local_log_handler_set_.unregister_handler(type);
  checkpoint_executor_.unregister_handler(type);
}

int ObLS::register_composition_log_handler_(
    const logservice::ObLogBaseType type)
{
  int ret = OB_SUCCESS;
  data_plane::ObLogServiceHandler handler;
  ObILSRuntimeAdapter *adapter =
      ::oceanbase::share::server_service<::oceanbase::storage::ObILSRuntimeAdapter>();
  if (OB_ISNULL(adapter)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(adapter->resolve_log_handler(type, handler))) {
  } else if (handler.is_empty()) {
  } else if (OB_UNLIKELY(!handler.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ret = register_log_handlers_(type,
        [&handler]() { return handler.replay_; },
        [&handler]() { return handler.local_; },
        [&handler]() { return handler.checkpoint_; });
  }
  return ret;
}

int ObLS::prepare_rust_transaction_runtime_(const LocalLogMode log_mode)
{
  int ret = OB_SUCCESS;
  std::optional<::rust::Box<wal::wal_rs::Stream>> stream;
  std::vector<uint8_t> checkpoint;
  auto *log_service = ::oceanbase::share::server_service<logservice::ObLogService>();
  if (!is_inited_ || log_service == nullptr) {
    ret = OB_NOT_INIT;
  } else if (rust_transaction_runtime_ || is_local_append_mode_
             || log_service->is_replay_enabled() || log_service->is_replay_handoff_complete()) {
    ret = OB_STATE_NOT_MATCH;
  } else if (OB_FAIL(log_handler_.clone_wal_stream(stream))) {
  } else if (OB_FAIL(STORAGE_META_SERVICE.read_transaction_checkpoint(checkpoint))) {
  } else {
    std::unique_ptr<RustTransactionRuntime> recovery(new (std::nothrow) RustTransactionRuntime());
    if (!recovery) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(recovery->attach(*this, **stream, replay_handler_,
                                         {checkpoint.data(), checkpoint.size()}, ls_meta_.get_clog_base_lsn(),
                                         ls_meta_.get_clog_checkpoint_scn(),
                                         log_mode == LocalLogMode::REPLAY))) {
    } else {
      // The validated image and WAL can recover from this persisted LS point.
      rust_transaction_checkpoint_scn_.atomic_store(ls_meta_.get_clog_checkpoint_scn());
      rust_transaction_runtime_ = std::move(recovery);
    }
  }
  return ret;
}

int ObLS::register_common_service()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(checkpoint_executor_.register_handler(TRANS_SERVICE_LOG_BASE_TYPE, &checkpoint_units_))) {
    LOG_WARN("failed to register Tablet checkpoint units", K(ret));
  }
  REGISTER_TO_LOGSERVICE(STORAGE_SCHEMA_LOG_BASE_TYPE, &ls_tablet_svr_);
  REGISTER_TO_LOGSERVICE(TABLET_SEQ_SYNC_LOG_BASE_TYPE, &ls_sync_tablet_seq_handler_);
  REGISTER_TO_LOGSERVICE(DDL_LOG_BASE_TYPE, &ls_ddl_log_handler_);
  REGISTER_TO_LOGSERVICE(KEEP_ALIVE_LOG_BASE_TYPE, &keep_alive_ls_handler_);
  REGISTER_TO_LOGSERVICE(RESERVED_SNAPSHOT_LOG_BASE_TYPE, &reserved_snapshot_clog_handler_);
  REGISTER_TO_LOGSERVICE(MEDIUM_COMPACTION_LOG_BASE_TYPE, &medium_compaction_clog_handler_);

  REGISTER_REPLAY_CHECKPOINT_HANDLER(TIMESTAMP_LOG_BASE_TYPE, ::oceanbase::share::server_service<::oceanbase::transaction::ObTimestampService>());
  REGISTER_REPLAY_CHECKPOINT_HANDLER(TRANS_ID_LOG_BASE_TYPE, ::oceanbase::share::server_service<::oceanbase::transaction::ObTransIDService>());
  REGISTER_REPLAY_CHECKPOINT_HANDLER(CATALOG_OBJECT_ID_LOG_BASE_TYPE, ::oceanbase::share::server_service<::oceanbase::transaction::CatalogObjectIdLog>());
  if (OB_SUCC(ret) &&
      OB_FAIL(register_composition_log_handler_(MAJOR_FREEZE_LOG_BASE_TYPE))) {
  }
  return ret;
}

int ObLS::register_local_services_()
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(register_composition_log_handler_(SYS_DDL_SCHEDULER_LOG_BASE_TYPE))) {
  } else if (OB_FAIL(register_composition_log_handler_(DDL_SERVICE_LAUNCHER_LOG_BASE_TYPE))) {
  } else if (OB_FAIL(register_composition_log_handler_(VEC_INDEX_SERVICE_LOG_BASE_TYPE))) {
  }
  // The directory-cache notification is optional. It does not replay WAL
  // or participate in checkpoints.
  logservice::ObILocalLogHandler *refresh_handler =
      ::oceanbase::share::server_service<::oceanbase::logservice::ObILocalLogHandler>();
  if (OB_SUCC(ret) && nullptr != refresh_handler &&
      OB_FAIL(local_log_handler_set_.register_handler(
          INTERNAL_TABLE_NOTIFIER_LOG_BASE_TYPE, refresh_handler))) {
  }
  if (OB_SUCC(ret)) {
    // The vector index scheduler owns its lifecycle independently.
    if (OB_FAIL(init_vector_idx_scheduler_())) {
    } else {
      if (OB_FAIL(register_vector_index_log_handler_(
              VEC_INDEX_LOG_BASE_TYPE, *vector_idx_scheduler_))) {
      }
    }
  }

  return ret;
}

int ObLS::register_to_service_()
{
  int ret = OB_SUCCESS;
  
  if (OB_FAIL(register_common_service())) {
  } else if (OB_FAIL(register_local_services_())) {
  }

  return ret;
}

int ObLS::init_vector_idx_scheduler_()
{
  int ret = OB_SUCCESS;
  ObILSRuntimeAdapter *adapter =
      ::oceanbase::share::server_service<::oceanbase::storage::ObILSRuntimeAdapter>();
  if (OB_ISNULL(adapter)) {
    ret = OB_NOT_INIT;
  } else if (vector_idx_scheduler_timer_.inited() ||
             OB_NOT_NULL(vector_idx_scheduler_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_FAIL(vector_idx_scheduler_timer_.init(
      "VecIdxSched", common::ObMemAttr("VecIdxSched")))) {
  } else if (OB_FAIL(adapter->create_vector_index_scheduler(
                 *this, vector_idx_scheduler_timer_, vector_idx_scheduler_))) {
  }
  if (OB_SUCCESS != ret) {
    if (OB_NOT_NULL(vector_idx_scheduler_) && OB_NOT_NULL(adapter)) {
      adapter->destroy_vector_index_scheduler(vector_idx_scheduler_);
    }
    if (vector_idx_scheduler_timer_.inited()) {
      vector_idx_scheduler_timer_.stop();
      vector_idx_scheduler_timer_.wait();
      vector_idx_scheduler_timer_.destroy();
    }
  }
  return ret;
}

void ObLS::stop_vector_idx_scheduler_()
{
  if (vector_idx_scheduler_timer_.inited()) {
    vector_idx_scheduler_timer_.stop();
  }
  if (OB_NOT_NULL(vector_idx_scheduler_)) {
    vector_idx_scheduler_->stop();
  }
}

void ObLS::destroy_vector_idx_scheduler_()
{
  if (vector_idx_scheduler_timer_.inited()) {
    vector_idx_scheduler_timer_.wait();
    vector_idx_scheduler_timer_.destroy();
  }
  ObILSRuntimeAdapter *adapter =
      ::oceanbase::share::server_service<::oceanbase::storage::ObILSRuntimeAdapter>();
  if (OB_NOT_NULL(vector_idx_scheduler_)) {
    if (OB_NOT_NULL(adapter)) {
      adapter->destroy_vector_index_scheduler(vector_idx_scheduler_);
    } else {
      FLOG_ERROR_RET(OB_ERR_UNEXPECTED,
          "cannot destroy vector index scheduler without runtime adapter");
    }
  }
}

void ObLS::unregister_common_service_()
{
  rust_transaction_runtime_.reset();
  UNREGISTER_FROM_LOGSERVICE(STORAGE_SCHEMA_LOG_BASE_TYPE, &ls_tablet_svr_);
  UNREGISTER_FROM_LOGSERVICE(TABLET_SEQ_SYNC_LOG_BASE_TYPE, &ls_sync_tablet_seq_handler_);
  UNREGISTER_FROM_LOGSERVICE(DDL_LOG_BASE_TYPE, &ls_ddl_log_handler_);
  UNREGISTER_FROM_LOGSERVICE(KEEP_ALIVE_LOG_BASE_TYPE, &keep_alive_ls_handler_);
  UNREGISTER_FROM_LOGSERVICE(RESERVED_SNAPSHOT_LOG_BASE_TYPE, &reserved_snapshot_clog_handler_);
  UNREGISTER_FROM_LOGSERVICE(MEDIUM_COMPACTION_LOG_BASE_TYPE, &medium_compaction_clog_handler_);
  UNREGISTER_REPLAY_CHECKPOINT_HANDLER(TIMESTAMP_LOG_BASE_TYPE);
  UNREGISTER_REPLAY_CHECKPOINT_HANDLER(TRANS_ID_LOG_BASE_TYPE);
  UNREGISTER_REPLAY_CHECKPOINT_HANDLER(CATALOG_OBJECT_ID_LOG_BASE_TYPE);
  unregister_log_handlers_(MAJOR_FREEZE_LOG_BASE_TYPE);
}

void ObLS::unregister_local_services_()
{
  unregister_log_handlers_(SYS_DDL_SCHEDULER_LOG_BASE_TYPE);
  unregister_log_handlers_(DDL_SERVICE_LAUNCHER_LOG_BASE_TYPE);
  local_log_handler_set_.unregister_handler(INTERNAL_TABLE_NOTIFIER_LOG_BASE_TYPE);
  unregister_log_handlers_(VEC_INDEX_SERVICE_LOG_BASE_TYPE);
  unregister_log_handlers_(VEC_INDEX_LOG_BASE_TYPE);
  destroy_vector_idx_scheduler_();
}

void ObLS::unregister_from_service_()
{
  unregister_common_service_();
  unregister_local_services_();
}

int ObLS::online()
{
  int64_t read_lock = 0;
  int64_t write_lock = LSLOCKALL;
  ObLSLockGuard lock_myself(this, lock_, read_lock, write_lock);
  return online_without_lock();
}

int ObLS::online_without_lock()
{
  return online_without_lock_(LocalLogMode::APPEND);
}

int ObLS::online_in_replay_mode_without_lock()
{
  return online_without_lock_(LocalLogMode::REPLAY);
}

int ObLS::prepare_restored_transaction_runtime()
{
  return rust_transaction_runtime_ ? OB_SUCCESS : prepare_rust_transaction_runtime_(LocalLogMode::REPLAY);
}

int ObLS::online_local_log_(const LocalLogMode log_mode)
{
  int ret = OB_SUCCESS;
  if (LocalLogMode::APPEND == log_mode) {
    if (OB_FAIL(start_local_log_())) {
      LOG_WARN("failed to start local append", K(ret));
    }
  } else if (OB_FAIL(log_handler_.set_local_append_enabled(false))) {
    LOG_WARN("failed to fence local append in replay mode", K(ret));
  } else {
    local_log_handler_set_.deactivate();
    is_local_append_mode_ = false;
    LOG_INFO("local log handlers entered replay mode", K_(ls_meta));
  }
  return ret;
}

int ObLS::prepare_online_()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ls_tablet_svr_.online())) {
  } else if (OB_FAIL(ls_ddl_log_handler_.online())) {
  } else if (OB_FAIL(log_handler_.online(ls_meta_.get_clog_base_lsn(),
                                         ls_meta_.get_clog_checkpoint_scn()))) {
  } else if (OB_FAIL(ls_wrs_handler_.online())) {
  } else if (OB_FAIL(online_compaction_())) {
  }
  return ret;
}

int ObLS::online_without_lock_(const LocalLogMode log_mode)
{
  int ret = OB_SUCCESS;
  const bool rust_runtime_started =
      rust_transaction_runtime_ && rust_transaction_runtime_->running_engine() != nullptr;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (running_state_.is_running()) {
    LOG_INFO("ls is running state, do nothing", K(ret));
  } else if (!rust_transaction_runtime_ && OB_FAIL(prepare_rust_transaction_runtime_(log_mode))) {
  } else if (!rust_runtime_started && OB_FAIL(prepare_online_())) {
  } else if (OB_FAIL(online_local_log_(log_mode))) {
  } else if (FALSE_IT(tablet_gc_handler_.online())) {
  } else if (FALSE_IT(tablet_empty_shell_handler_.online())) {
  } else if (OB_FAIL(online_advance_epoch_())) {
  } else if (OB_FAIL(running_state_.online())) {
  }

  FLOG_INFO("ls online end", KR(ret));
  return ret;
}

int ObLS::set_ls_meta(const ObLSMeta &ls_meta)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (!ls_meta.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ls_meta_ = ls_meta;
    ObAllIDMeta all_id_meta;
    if (OB_FAIL(ls_meta_.get_all_id_meta(all_id_meta))) {
    } else if (OB_FAIL(ObIDService::update_id_service(all_id_meta))) {
    }
  }
  return ret;
}

int ObLS::update_meta_for_physical_restore(const ObLSMeta &source_meta)
{
  int ret = OB_SUCCESS;
  ObAllIDMeta all_id_meta;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
    LOG_WARN("ls is not inited", K(ret));
  } else if (OB_FAIL(ls_meta_.update_for_physical_restore(source_meta))) {
    LOG_WARN("failed to update ls meta for physical restore", K(ret), K(source_meta));
  } else if (OB_FAIL(ls_meta_.get_all_id_meta(all_id_meta))) {
    LOG_WARN("failed to get restored id meta", K(ret), K_(ls_meta));
  } else if (OB_FAIL(ObIDService::update_id_service(all_id_meta))) {
    LOG_WARN("failed to update id services after physical restore", K(ret), K(all_id_meta));
  }
  return ret;
}
int ObLS::get_ls_meta(ObLSMeta &ls_meta) const
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else {
    ls_meta = ls_meta_;
  }
  return ret;
}

int ObLS::get_physical_restore_base(
    ObLSMeta &ls_meta,
    SCN &checkpoint_scn,
    std::vector<uint8_t> &transaction_checkpoint)
{
  int ret = OB_SUCCESS;
  ObAllIDMeta id_meta;
  checkpoint_scn.reset();
  transaction_checkpoint.clear();
  if (OB_FAIL(get_ls_meta(ls_meta))) {
    LOG_WARN("failed to snapshot ls meta for physical restore", K(ret));
  } else if (OB_FAIL(checkpoint_executor_.get_physical_restore_checkpoint_scn(
                 checkpoint_scn))) {
    LOG_WARN("failed to get physical restore checkpoint", K(ret), K(ls_meta));
  } else if (OB_FAIL(ls_meta.get_all_id_meta(id_meta))) {
    LOG_WARN("failed to get id state from physical restore meta", K(ret), K(ls_meta));
  } else {
    for (int64_t service_type = 0;
         OB_SUCC(ret) && service_type < ObIDService::MAX_SERVICE_TYPE;
         ++service_type) {
      int64_t limited_id = 0;
      SCN latest_log_scn;
      if (OB_FAIL(id_meta.get_id_meta(service_type, limited_id, latest_log_scn))) {
        LOG_WARN("failed to get physical restore id checkpoint",
            K(ret), K(service_type), K(id_meta));
      } else if (latest_log_scn.is_valid_and_not_min()
                 && latest_log_scn < checkpoint_scn) {
        checkpoint_scn = latest_log_scn;
      }
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(read_rust_transaction_restore_checkpoint_(transaction_checkpoint))) {
    } else {
      namespace native_tx = transaction::transaction_rs;
      const auto position = native_tx::inspect_transaction_checkpoint(
          {transaction_checkpoint.data(), transaction_checkpoint.size()});
      SCN transaction_scn;
      if (position.code != native_tx::Code::Ok) {
        ret = OB_CHECKSUM_ERROR;
      } else if (OB_FAIL(transaction_scn.convert_for_logservice(position.replay_scn))) {
      } else {
        checkpoint_scn = SCN::min(checkpoint_scn, transaction_scn);
      }
    }
  }
  return ret;
}

int ObLS::try_sync_reserved_snapshot(
    const int64_t new_reserved_snapshot,
    const bool update_flag)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (!is_stopped()) {
    ret = reserved_snapshot_mgr_.try_sync_reserved_snapshot(new_reserved_snapshot, update_flag);
  }
  return ret;
}

static int check_native_tablet_writers(
    const ObTabletID &tablet, const bool schema, const uint64_t boundary, ObTransID &block_tx_id)
{
  namespace native_tx = transaction::transaction_rs;
  int ret = OB_SUCCESS;
  block_tx_id.reset();
  auto *service = share::server_service<ObLSService>();
  TransactionEngineLease lease;
  const int64_t deadline = ObTimeUtility::current_time() + 100000;
  if (!tablet.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(service)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(service->lease_transaction_engine(lease, deadline))) {
  } else {
    const auto blocker = lease.get()->tablet_write_blocker(tablet.id(), schema, boundary);
    if (blocker.code == native_tx::Code::Fenced) {
      ret = OB_NOT_MASTER;
    } else if (blocker.code != native_tx::Code::Ok) {
      ret = OB_ERR_UNEXPECTED;
    } else if (blocker.transaction_id != 0) {
      block_tx_id = ObTransID(blocker.transaction_id);
      ret = OB_EAGAIN;
    }
  }
  return ret;
}

int ObLS::check_modify_schema_elapsed(
    const ObTabletID &tablet, const int64_t schema_version, ObTransID &block_tx_id)
{
  return schema_version <= 0 ? OB_INVALID_ARGUMENT
      : check_native_tablet_writers(tablet, true, schema_version, block_tx_id);
}

int ObLS::check_modify_time_elapsed(
    const ObTabletID &tablet, const int64_t timestamp, ObTransID &block_tx_id)
{
  SCN boundary;
  const int ret = boundary.convert_from_ts(timestamp);
  return ret == OB_SUCCESS
      ? check_native_tablet_writers(tablet, false, boundary.get_val_for_tx(), block_tx_id) : ret;
}

int ObLS::get_ls_info(ObLSVTInfo &ls_info)
{
  int ret = OB_SUCCESS;
  bool tx_blocked = false;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else {
    auto *service = share::server_service<ObLSService>();
    TransactionEngineLease lease;
    tx_blocked = !share::server_is_write_enabled() || service == nullptr
        || service->lease_transaction_engine(lease, ObTimeUtility::current_time() + 100000) != OB_SUCCESS
        || lease.get()->read_current()->status() != transaction::transaction_rs::Code::Ok;
    // The primary database uses the weak-read timestamp; the standby database
    // uses its readable SCN.
    ls_info.weak_read_scn_ = ls_wrs_handler_.get_ls_weak_read_ts();
    if (OB_SUCC(ret)) {
      ls_info.tablet_count_ = ls_tablet_svr_.get_tablet_count();
      ls_info.checkpoint_scn_ = ls_meta_.get_clog_checkpoint_scn();
      ls_info.checkpoint_lsn_ = ls_meta_.get_clog_base_lsn().val_;
      ls_info.tablet_change_checkpoint_scn_ = ls_meta_.get_tablet_change_checkpoint_scn();
      ls_info.tx_blocked_ = tx_blocked;
      if (tx_blocked) {
        TRANS_LOG(INFO, "current ls is blocked", K(ls_info));
      }
    }
  }
  return ret;
}


ObLS::RDLockGuard::RDLockGuard(RWLock &lock, const int64_t abs_timeout_us)
  : lock_(lock), ret_(OB_SUCCESS), start_ts_(0)
{
  ObTimeGuard tg("ObLS::rwlock", LOCK_CONFLICT_WARN_TIME);
  if (OB_UNLIKELY(OB_SUCCESS != (ret_ = lock_.rdlock(ObLatchIds::LS_LOCK,
                                                     abs_timeout_us)))) {
    STORAGE_LOG_RET(WARN, ret_, "Fail to read lock, ", K_(ret));
  } else {
    start_ts_ = ObTimeUtility::current_time();
  }
}

static OB_INLINE void release_ls_guard_lock(common::ObLatch &lock, int &ret, int64_t &start_ts)
{
  if (OB_LIKELY(OB_SUCCESS == ret)) {
    if (OB_UNLIKELY(OB_SUCCESS != (ret = lock.unlock()))) {
      STORAGE_LOG_RET(WARN, ret, "Fail to unlock, ", K(ret));
    }
  }
  const int64_t end_ts = ObTimeUtility::current_time();
  if (end_ts - start_ts > 5 * 1000 * 1000) {
    STORAGE_LOG_RET(WARN, OB_ERR_TOO_MUCH_TIME, "ls lock cost too much time", K(start_ts),
                    "cost_us", end_ts - start_ts, K(lbt()));
  }
  start_ts = INT64_MAX;
}

ObLS::RDLockGuard::~RDLockGuard()
{
  release_ls_guard_lock(lock_, ret_, start_ts_);
}

ObLS::WRLockGuard::WRLockGuard(RWLock &lock, const int64_t abs_timeout_us)
  : lock_(lock), ret_(OB_SUCCESS), start_ts_(0)
{
  ObTimeGuard tg("ObLS::rwlock", LOCK_CONFLICT_WARN_TIME);
  if (OB_UNLIKELY(OB_SUCCESS != (ret_ = lock_.wrlock(ObLatchIds::LS_LOCK,
                                                     abs_timeout_us)))) {
    STORAGE_LOG_RET(WARN, ret_, "Fail to read lock, ", K_(ret));
  } else {
    start_ts_ = ObTimeUtility::current_time();
  }
}

ObLS::WRLockGuard::~WRLockGuard()
{
  release_ls_guard_lock(lock_, ret_, start_ts_);
}

int ObLS::update_tablet_table_store(
    const ObTabletID &tablet_id,
    const ObUpdateTableStoreParam &param,
    ObTabletHandle &handle)
{
  int ret = OB_SUCCESS;
  RDLockGuard guard(meta_rwlock_);

  return update_tablet_table_store_without_lock_(tablet_id, param, handle);
}

int ObLS::update_tablet_table_store_without_lock_(
    const ObTabletID &tablet_id,
    const ObUpdateTableStoreParam &param,
    ObTabletHandle &handle)
{
  int ret = OB_SUCCESS;

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid() || !param.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ls_tablet_svr_.update_tablet_table_store(tablet_id, param, handle))) {
  }
  return ret;
}

int ObLS::update_tablet_table_store(
    const ObTabletHandle &old_tablet_handle,
    const ObIArray<storage::ObITable *> &tables)
{
  int ret = OB_SUCCESS;
  RDLockGuard guard(meta_rwlock_);
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!old_tablet_handle.is_valid() || 0 == tables.count())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const common::ObTabletID &tablet_id = old_tablet_handle.get_obj()->get_tablet_meta().tablet_id_;
    if (OB_FAIL(ls_tablet_svr_.update_tablet_table_store(old_tablet_handle, tables))) {
    }
  }
  return ret;
}

int ObLS::build_tablet_with_batch_tables(
    const ObTabletID &tablet_id,
    const ObBatchUpdateTableStoreParam &param)
{
  int ret = OB_SUCCESS;
  const int64_t MAX_RETRY_NUM = 3;
  const int64_t SLEEP_TS = 100 * 1000L; //100ms;

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else {
    ret = OB_EAGAIN;
    int64_t retry_count = 0;
    while (OB_EAGAIN == ret && retry_count < MAX_RETRY_NUM) {
      if (OB_FAIL(inner_build_tablet_with_batch_tables_(tablet_id, param))) {
        if (OB_EAGAIN != ret) {
          LOG_ERROR("failed to build tablet with batch tables", KR(ret), K(tablet_id));
        } else {
          ob_usleep(SLEEP_TS);
        }
      }
      ++retry_count;
    }
  }
  return ret;
}

int ObLS::inner_build_tablet_with_batch_tables_(
    const ObTabletID &tablet_id,
    const ObBatchUpdateTableStoreParam &param)
{
  int ret = OB_SUCCESS;
  RDLockGuard guard(meta_rwlock_);
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (!tablet_id.is_valid() || !param.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ls_tablet_svr_.build_tablet_with_batch_tables(tablet_id, param))) {
  }
  return ret;
}

int ObLS::build_new_tablet_from_mds_table(
    compaction::ObTabletMergeCtx &ctx,
    const common::ObTabletID &tablet_id,
    const ObTableHandleV2 &mds_mini_sstable_handle,
    const share::SCN &flush_scn,
    ObTabletHandle &handle)
{
  int ret = OB_SUCCESS;
  RDLockGuard guard(meta_rwlock_);
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid() || !flush_scn.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ls_tablet_svr_.build_new_tablet_from_mds_table(ctx, tablet_id, mds_mini_sstable_handle, flush_scn, handle))) {
  }
  return ret;
}

int ObLS::finish_storage_meta_replay()
{
  int64_t read_lock = 0;
  int64_t write_lock = LSLOCKALL;
  ObLSLockGuard lock_myself(this, lock_, read_lock, write_lock);

  // After local metadata is loaded, the LS must be offline.
  return running_state_.create_finish();
}

int ObLS::replay_get_tablet_no_check(
    const common::ObTabletID &tablet_id,
    const SCN &scn,
    const bool replay_allow_tablet_not_exist,
    ObTabletHandle &handle) const
{
  int ret = OB_SUCCESS;
  const ObTabletMapKey key(tablet_id);
  const SCN tablet_change_checkpoint_scn = ls_meta_.get_tablet_change_checkpoint_scn();
  SCN max_scn;
  ObTabletHandle tablet_handle;

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid() || !scn.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObTabletCreateDeleteHelper::get_tablet(key, tablet_handle))) {
    if (OB_TABLET_NOT_EXIST != ret) {
    } else if (scn <= tablet_change_checkpoint_scn) {
      ret = OB_OBSOLETE_CLOG_NEED_SKIP;
    } else if (OB_FAIL(::oceanbase::share::server_service<::oceanbase::logservice::ObLogService>()->get_max_replayed_scn(max_scn))) {
    }
    // double check for this scenario:
    // 1. get_tablet return OB_TABLET_NOT_EXIST
    // 2. create tablet
    // 3. get_max_replayed_scn > scn
    else if (OB_FAIL(ObTabletCreateDeleteHelper::get_tablet(key, tablet_handle))) {
      if (OB_TABLET_NOT_EXIST != ret) {
      } else if (!max_scn.is_valid()) {
        ret = OB_ERR_UNEXPECTED;
      } else if (scn > SCN::scn_inc(max_scn) || !replay_allow_tablet_not_exist) {
        ret = OB_EAGAIN;
        LOG_INFO("tablet does not exist, but need retry", KR(ret), K(key), K(scn),
            K(tablet_change_checkpoint_scn), K(max_scn), K(replay_allow_tablet_not_exist));
      } else {
        ret = OB_OBSOLETE_CLOG_NEED_SKIP;
        LOG_INFO("tablet already gc, but scn is more than tablet_change_checkpoint_scn", KR(ret),
            K(key), K(scn), K(tablet_change_checkpoint_scn), K(max_scn));
      }
    }
  }

  if (OB_SUCC(ret)) {
    handle = tablet_handle;
  }

  return ret;
}

int ObLS::replay_get_tablet(
    const common::ObTabletID &tablet_id,
    const SCN &scn,
    const bool is_update_mds_table,
    ObTabletHandle &handle,
    const transaction::ObTransID *row_owner) const
{
  int ret = OB_SUCCESS;
  ObTabletHandle tablet_handle;
  ObTablet *tablet = nullptr;
  ObTabletCreateDeleteMdsUserData data;
  const bool replay_allow_tablet_not_exist = true;
  mds::MdsWriter writer;// will be removed later
  mds::TwoPhaseCommitState trans_stat;// will be removed later
  share::SCN trans_version;// will be removed later

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(replay_get_tablet_no_check(tablet_id, scn, replay_allow_tablet_not_exist, tablet_handle))) {
  } else if (tablet_id.is_ls_inner_tablet()) {
    // do nothing
  } else if (OB_ISNULL(tablet = tablet_handle.get_obj())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (tablet->is_empty_shell()) {
    ObTabletStatus::Status tablet_status = ObTabletStatus::MAX;
    if (OB_FAIL(tablet->get_latest(data, writer, trans_stat, trans_version))) {
    } else if (OB_UNLIKELY(mds::TwoPhaseCommitState::ON_COMMIT != trans_stat)) {
      ret = OB_ERR_UNEXPECTED;
      LOG_WARN("tablet is empty shell but user data is uncommitted, unexpected", K(ret), KPC(tablet));
    } else if (OB_UNLIKELY(!data.tablet_status_.is_deleted_for_gc())) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      ret = OB_OBSOLETE_CLOG_NEED_SKIP;
      LOG_INFO("tablet is already deleted, need skip", KR(ret), K(tablet_id), K(scn));
    }
  } else if ((!is_update_mds_table && scn > tablet->get_clog_checkpoint_scn())
      || (is_update_mds_table && scn > tablet->get_mds_checkpoint_scn())) {
    if (OB_FAIL(tablet->get_latest(data, writer, trans_stat, trans_version))) {
      if (OB_EMPTY_RESULT == ret) {
        ret = OB_EAGAIN;
        LOG_INFO("read empty mds data, should retry", KR(ret), K(tablet_id), K(scn));
      } else {
      }
    } else if (mds::TwoPhaseCommitState::ON_COMMIT != trans_stat) {
      if (ObTabletStatus::NORMAL == data.tablet_status_
          && data.create_commit_version_ == ObTransVersion::INVALID_TRANS_VERSION) {
        // The creator's backfill redo precedes the commit of this same transaction.
        const bool own_creation = row_owner != nullptr && !is_update_mds_table
            && data.data_type_ == ObTabletMdsUserDataType::CREATE_TABLET
            && trans_stat < mds::TwoPhaseCommitState::ON_COMMIT && writer == mds::MdsWriter(*row_owner);
        if (!own_creation) {
          ret = OB_EAGAIN;
          LOG_INFO("latest transaction has not committed yet, should retry", KR(ret), K(tablet_id),
              K(scn), "clog_checkpoint_scn", tablet->get_clog_checkpoint_scn(), K(data));
        }
      }
    }
  }

  if (OB_SUCC(ret)) {
    handle = tablet_handle;
  }

  return ret;
}

int ObLS::logstream_freeze(const bool is_sync,
                           const int64_t input_abs_timeout_ts,
                           const ObFreezeSourceFlag source)
{
  int ret = OB_SUCCESS;

  if (!is_valid_freeze_source(source)) {
    ret = OB_ERR_UNEXPECTED;
    TRANS_LOG(ERROR, "unexpected freeze source", K(source));
  } else if (is_sync) {
    const int64_t abs_timeout_ts = (0 == input_abs_timeout_ts)
                                       ? ObClockGenerator::getClock() + ObFreezer::SYNC_FREEZE_DEFAULT_RETRY_TIME
                                       : input_abs_timeout_ts;
    ret = logstream_freeze_task(abs_timeout_ts, true /* materialize_transaction_rows */);
  } else {
    const bool is_ls_freeze = true;
    (void)ls_freezer_.submit_an_async_freeze_task(is_ls_freeze);
  }

  if (OB_SUCC(ret)) {
    ::oceanbase::share::server_service<::oceanbase::storage::ObMemstoreFreezer>()->record_freezer_source_event(source);
  }

  return ret;
}

int ObLS::logstream_freeze_task(const int64_t abs_timeout_ts, const bool materialize_transaction_rows)
{
  int ret = OB_SUCCESS;
  const int64_t start_time = ObClockGenerator::getClock();
  {
    int64_t read_lock = LSLOCKALL;
    int64_t write_lock = 0;
    ObLSLockGuard lock_myself(this, lock_, read_lock, write_lock, abs_timeout_ts);
    if (!lock_myself.locked()) {
      ret = OB_TIMEOUT;
      STORAGE_LOG(WARN, "lock ls failed, please retry later", K(ret), K(ls_meta_));
    } else if (IS_NOT_INIT) {
      ret = OB_NOT_INIT;
      STORAGE_LOG(WARN, "ls is not inited", K(ret));
    } else if (OB_UNLIKELY(is_offline())) {
      ret = OB_LS_OFFLINE;
      STORAGE_LOG(WARN, "offline ls not allowed freeze", K(ret), K_(ls_meta));
    } else if (materialize_transaction_rows && OB_FAIL(materialize_rust_tablets_(0, abs_timeout_ts))) {
    } else if (OB_FAIL(ls_freezer_.logstream_freeze())) {
    }
  }

  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(ls_freezer_.wait_ls_freeze_finish())) {
  }

  const int64_t ls_freeze_task_spend_time = ObClockGenerator::getClock() - start_time;
  STORAGE_LOG(INFO,
              "[Freezer] logstream freeze task finish",
              K(ret),
              K(ls_freeze_task_spend_time),
              KTIME(abs_timeout_ts));
  return ret;
}

/**
 * @brief for single tablet freeze
 *
 */
int ObLS::tablet_freeze(const ObTabletID &tablet_id,
                        const bool is_sync,
                        const int64_t input_abs_timeout_ts,
                        const bool need_rewrite_meta,
                        const ObFreezeSourceFlag source)
{
  int ret = OB_SUCCESS;

  if (!is_valid_freeze_source(source)) {
    ret = OB_ERR_UNEXPECTED;
    TRANS_LOG(ERROR, "unexpected freeze source", K(source));
  } else if (tablet_id.is_ls_inner_tablet()) {
    ret = ls_freezer_.ls_inner_tablet_freeze(tablet_id);
  } else {
    ObSEArray<ObTabletID, 1> tablet_ids;
    if (OB_FAIL(tablet_ids.push_back(tablet_id))) {
    } else {
      ret = tablet_freeze(tablet_ids,
                          is_sync,
                          input_abs_timeout_ts,
                          need_rewrite_meta,
                          source);
    }
  }
  return ret;
}

int ObLS::tablet_freeze(const ObIArray<ObTabletID> &tablet_ids,
                        const bool is_sync,
                        const int64_t input_abs_timeout_ts,
                        const bool need_rewrite_meta,
                        const ObFreezeSourceFlag source)
{
  int ret = OB_SUCCESS;
  int64_t freeze_epoch = ATOMIC_LOAD(&switch_epoch_);

  if (!is_valid_freeze_source(source)) {
    ret = OB_ERR_UNEXPECTED;
    TRANS_LOG(ERROR, "unexpected freeze source", K(source));
  } else if (need_rewrite_meta && (!is_sync)) {
    ret = OB_NOT_SUPPORTED;
    STORAGE_LOG(ERROR,
                "tablet freeze for rewrite meta must be sync freeze ",
                KR(ret),
                K(need_rewrite_meta),
                K(is_sync),
                K(tablet_ids));
  } else if (is_sync) {
    const int64_t start_time = ObClockGenerator::getClock();
    const int64_t abs_timeout_ts =
        (0 == input_abs_timeout_ts) ? start_time + ObFreezer::SYNC_FREEZE_DEFAULT_RETRY_TIME : input_abs_timeout_ts;
    bool rust_materialization_pending = source == ObFreezeSourceFlag::USER_MINOR_FREEZE;
    bool is_retry_code = false;
    bool is_not_timeout = false;
    do {
      ret = tablet_freeze_task(tablet_ids, need_rewrite_meta, is_sync, abs_timeout_ts,
                               freeze_epoch, &rust_materialization_pending);
      const int64_t current_time = ObClockGenerator::getClock();
      if (OB_FAIL(ret) &&
          current_time - start_time > 10LL * 1000LL * 1000LL &&
          REACH_TIME_INTERVAL(5LL * 1000LL * 1000LL)) {
        STORAGE_LOG(WARN, "sync tablet freeze for long time", KR(ret), KTIME(start_time), KTIME(abs_timeout_ts));
      }

      is_retry_code = OB_EAGAIN == ret || OB_MINOR_FREEZE_NOT_ALLOW == ret || OB_ALLOCATE_MEMORY_FAILED == ret;
      is_not_timeout = current_time < abs_timeout_ts;
      if (rust_materialization_pending && ret == OB_EAGAIN && is_not_timeout) {
        ob_usleep(1000);
      }
    } while (is_retry_code && is_not_timeout);
    if (rust_materialization_pending && ret == OB_EAGAIN && !is_not_timeout) {
      ret = OB_TIMEOUT;
    }
  } else {
    //Async tablet freeze. Must record tablet ids before submit task
    const bool is_ls_freeze = false;
    (void)record_async_freeze_tablets_(tablet_ids, freeze_epoch);
    (void)ls_freezer_.submit_an_async_freeze_task(is_ls_freeze);
  }

  if (OB_SUCC(ret)) {
    ::oceanbase::share::server_service<::oceanbase::storage::ObMemstoreFreezer>()->record_freezer_source_event(source);
  }

  return ret;
}

int ObLS::tablet_freeze_task(const ObIArray<ObTabletID> &tablet_ids,
                             const bool need_rewrite_meta,
                             const bool is_sync,
                             const int64_t abs_timeout_ts,
                             const int64_t freeze_epoch,
                             bool *rust_materialization_pending)
{
  int ret = OB_SUCCESS;

  const int64_t start_time = ObClockGenerator::getClock();
  ObSEArray<ObTableHandleV2, 32> frozen_memtable_handles;
  ObSEArray<ObTabletID, 32> freeze_failed_tablets;
  {
    int64_t read_lock = LSLOCKALL;
    int64_t write_lock = 0;
    ObLSLockGuard lock_myself(this, lock_, read_lock, write_lock, abs_timeout_ts);
    if (!lock_myself.locked()) {
      ret = OB_TIMEOUT;
      STORAGE_LOG(WARN, "lock failed, please retry later", K(ret), K(ls_meta_));
    } else if (IS_NOT_INIT) {
      ret = OB_NOT_INIT;
      STORAGE_LOG(WARN, "ls is not inited", K(ret));
    } else if (OB_UNLIKELY(is_offline())) {
      ret = OB_LS_OFFLINE;
      STORAGE_LOG(WARN, "ls has offlined", K(ret), K_(ls_meta));
    } else {
      if (rust_materialization_pending != nullptr && *rust_materialization_pending) {
        for (int64_t i = 0; OB_SUCC(ret) && i < tablet_ids.count(); ++i) {
          ret = materialize_rust_tablet_(tablet_ids.at(i), 0 /* minimum */, abs_timeout_ts);
        }
        if (OB_SUCC(ret)) {
          *rust_materialization_pending = false;
        }
      }
      if (OB_SUCC(ret) && OB_FAIL(ls_freezer_.tablet_freeze(
              tablet_ids, need_rewrite_meta, frozen_memtable_handles, freeze_failed_tablets))) {
        if (REACH_TIME_INTERVAL(1LL * 1000LL * 1000LL)) {
          STORAGE_LOG(WARN, "tablet freeze failed", KR(ret), K(tablet_ids), K(freeze_failed_tablets));
        }
      }
    }
  }

  // ATTENTION : if frozen memtable handles not empty, must wait freeze finish
  if (!frozen_memtable_handles.empty()) {
    (void)ls_freezer_.wait_tablet_freeze_finish(frozen_memtable_handles, freeze_failed_tablets);
  }

  // handle freeze failed tablets
  if (!freeze_failed_tablets.empty()) {
    if (OB_SUCC(ret)) {
      // some tablet freeze failed need retry
      ret = OB_EAGAIN;
    }
    if (!is_sync) {
      (void)record_async_freeze_tablets_(freeze_failed_tablets, freeze_epoch);
    }
  }

  if (OB_SUCC(ret)) {
    const int64_t tablet_freeze_task_spend_time = ObClockGenerator::getClock() - start_time;
    STORAGE_LOG(INFO,
                "[Freezer] tablet freeze task success",
                K(ret),
                K(need_rewrite_meta),
                K(is_sync),
                K(tablet_freeze_task_spend_time),
                KTIME(abs_timeout_ts));
  }
  return ret;
}

void ObLS::record_async_freeze_tablets_(const ObIArray<ObTabletID> &tablet_ids, const int64_t epoch)
{
  for (int64_t i = 0; i < tablet_ids.count(); i++) {
    AsyncFreezeTabletInfo tablet_info;
    tablet_info.tablet_id_ = tablet_ids.at(i);
    tablet_info.epoch_ = epoch;
    (void)ls_freezer_.record_async_freeze_tablet(tablet_info);
  }
}

int ObLS::materialize_rust_tablets_(const uint64_t minimum, const int64_t deadline_us, const bool installed_only)
{
  using transaction::transaction_rs::Code;
  TransactionEngineLease lease;
  int ret = rust_transaction_runtime_->lease_engine(lease);
  if (OB_FAIL(ret)) {
  } else {
    const auto plan = lease.get()->tablets_for_freeze(minimum);
    if (plan.code == Code::ApplyPending) {
      ret = OB_EAGAIN;
    } else if (plan.code == Code::Fenced || plan.code == Code::LocalAppendDisabled) {
      ret = OB_NOT_MASTER;
    } else if (plan.code != Code::Ok) {
      ret = OB_IO_ERROR;
    } else {
      for (const uint64_t id : plan.tablets) {
        if (ObClockGenerator::getClock() >= deadline_us) {
          ret = OB_TIMEOUT;
        } else {
          ret = installed_only ? resume_installed_rust_eviction_(ObTabletID(id), deadline_us, lease)
                               : materialize_rust_tablet_(ObTabletID(id), minimum, deadline_us);
          if (ret == OB_TABLET_NOT_EXIST) {
            ret = OB_EAGAIN;
          }
        }
        if (OB_FAIL(ret)) {
          LOG_WARN("could not materialize transaction rows", KR(ret), K(id), K(minimum));
          break;
        }
      }
    }
  }
  return ret;
}

static int evict_transaction_rows(const TransactionEngineLease &lease, const ObTabletID &tablet_id,
                                  const TransactionRowCoverage &coverage, const int64_t deadline_us,
                                  const transaction::transaction_rs::FrozenTabletHandle *frozen,
                                  const bool no_pending_sstables = false)
{
  using namespace transaction::transaction_rs;
  const TabletCoverage installed{tablet_id.id(), coverage.from_version_, coverage.through_version_,
                                 coverage.replay_lsn_};
  do {
    if (ObClockGenerator::getClock() >= deadline_us) {
      return OB_TIMEOUT;
    }
    const auto progress = frozen == nullptr ? lease.get()->evict_installed_tablet_rows(installed, no_pending_sstables)
                                            : lease.get()->evict_published_tablet_rows(*frozen, installed, no_pending_sstables);
    if (progress.code == Code::PhysicalMergeRequired && frozen == nullptr) {
      // Another publication can supersede the pinned root while resuming eviction.
      return OB_SUCCESS;
    } else if (progress.code == Code::ApplyPending) {
      return OB_EAGAIN;
    } else if (progress.code == Code::LocalAppendDisabled || progress.code == Code::Fenced) {
      return OB_NOT_MASTER;
    } else if (progress.code != Code::Ok) {
      const int ret = OB_STATE_NOT_MATCH;
      LOG_WARN("could not evict published transaction rows", KR(ret), K(tablet_id), K(coverage), K(progress.code));
      return ret;
    } else if (!progress.more) {
      return OB_SUCCESS;
    }
  } while (true);
}

static int native_flush_status(const tablet_storage_rs::Status status)
{
  using tablet_storage_rs::StorageCode;
  using transaction::transaction_rs::Code;
  switch (status.storage) {
    case StorageCode::Ok: return OB_SUCCESS;
    case StorageCode::Busy:
    case StorageCode::StaleRoot: return OB_EAGAIN;
    case StorageCode::NotRegistered:
    case StorageCode::Corrupt: return OB_CHECKSUM_ERROR;
    case StorageCode::Unsupported: return OB_NOT_SUPPORTED;
    case StorageCode::Limit: return OB_SIZE_OVERFLOW;
    case StorageCode::TimedOut: return OB_TIMEOUT;
    case StorageCode::Transaction:
      switch (status.transaction) {
        case Code::ApplyPending:
        case Code::PhysicalMergeRequired: return OB_EAGAIN;
        case Code::Fenced:
        case Code::LocalAppendDisabled: return OB_NOT_MASTER;
        default: return OB_STATE_NOT_MATCH;
      }
    default: return OB_IO_ERROR;
  }
}

static uint64_t native_maintenance_timeout(int64_t deadline_us)
{
  const int64_t now = ObClockGenerator::getClock();
  return deadline_us > now ? deadline_us - now : 0;
}

static int flush_native_tablet(const tablet_storage_rs::StoreHandle &store, const TransactionEngineLease &lease,
                               const ObTabletID &tablet_id, uint64_t minimum, int64_t deadline_us)
{
  const auto result = store.flush_tablet(*lease.get(), tablet_id.id(), minimum, native_maintenance_timeout(deadline_us));
  if (result.published_through > 0 && result.published_through < INT64_MAX) {
    auto *freeze_info = share::server_service<ObFreezeInfoMgr>();
    if (freeze_info != nullptr) {
      freeze_info->get_snapshot_gc_scn_renewal_state().update_target_scn(result.published_through);
    }
  }
  return native_flush_status(result.status);
}

static int major_sum_column(const ObTablet &tablet, uint32_t &column_id)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator allocator("MajorSumSchema");
  ObStorageSchema *physical = nullptr;
  column_id = 0;
  if (OB_FAIL(tablet.load_storage_schema(allocator, physical))) {
  } else if (schema::is_fts_index_aux(physical->get_index_type())) {
    auto &schema_service = schema::ObMultiVersionSchemaService::get_instance();
    schema::ObSchemaGetterGuard guard;
    const schema::ObTableSchema *schema = nullptr;
    uint64_t table_id = OB_INVALID_ID;
    int64_t schema_version = 0;
    if (OB_FAIL(schema_service.get_runtime_schema_guard(guard))) {
    } else if (OB_FAIL(guard.get_schema_version(schema_version))) {
    } else if (OB_FAIL(compaction::ObMediumCompactionScheduleFunc::get_table_id(
        schema_service, tablet.get_tablet_id(), schema_version, table_id))) {
    } else if (OB_FAIL(guard.get_table_schema(table_id, schema))) {
    } else if (schema == nullptr) {
      ret = OB_EAGAIN;
    } else {
      for (auto it = schema->column_begin(); it != schema->column_end(); ++it) {
        if ((*it)->get_skip_index_attr().has_bm25_token_freq_param()) {
          column_id = static_cast<uint32_t>((*it)->get_column_id());
          break;
        }
      }
      if (column_id == 0) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }
  ObTabletObjLoadHelper::free(allocator, physical);
  return ret;
}

int ObLS::flush_native_tablet_through(const tablet_storage_rs::StoreHandle &store,
                                     const ObTablet &tablet, const uint64_t cutoff)
{
  int ret = OB_SUCCESS;
  const int64_t deadline = ObClockGenerator::getClock() + ObFreezer::SYNC_FREEZE_DEFAULT_RETRY_TIME;
  ObLSLockGuard guard(this, lock_, LSLOCKALL, 0, deadline);
  TransactionEngineLease lease;
  if (!guard.locked()) {
    ret = OB_TIMEOUT;
  } else if (IS_NOT_INIT || !rust_transaction_runtime_) {
    ret = OB_NOT_INIT;
  } else if (is_offline()) {
    ret = OB_LS_OFFLINE;
  } else if (OB_FAIL(rust_transaction_runtime_->lease_engine(lease))) {
  } else {
    {
      const std::lock_guard checkpoint_guard(rust_transaction_checkpoint_mutex_);
      ret = flush_native_tablet(store, lease, tablet.get_tablet_id(), cutoff, deadline);
    }
    uint32_t column_id = 0;
    if (OB_SUCC(ret) && OB_FAIL(major_sum_column(tablet, column_id))) {
    } else if (OB_SUCC(ret) && column_id != 0) {
      ret = native_flush_status(store.schedule_major_sum(
          tablet.get_tablet_id().id(), cutoff, column_id, native_maintenance_timeout(deadline)));
    }
  }
  return ret;
}

int ObLS::finish_native_major_merge(const tablet_storage_rs::StoreHandle &store,
                                    const ObTablet &tablet, uint64_t cutoff)
{
  int ret = flush_native_tablet_through(store, tablet, cutoff);
  if (OB_SUCC(ret)) {
    ret = native_flush_status(store.install_major_baseline(tablet.get_tablet_id().id(), cutoff));
  }
  return ret;
}

int ObLS::resume_installed_rust_eviction_(const ObTabletID &tablet_id, const int64_t deadline_us,
                                          TransactionEngineLease &lease, const bool no_pending_sstables)
{
  ObTabletHandle pinned;
  const tablet_storage_rs::StoreHandle *native_store = nullptr;
  int ret = get_tablet(tablet_id, pinned, ObTabletCommon::DEFAULT_GET_TABLET_NO_WAIT,
                       ObMDSGetTabletMode::READ_WITHOUT_CHECK);
  if (ret == OB_TABLET_NOT_EXIST) {
    ret = OB_SUCCESS;
  } else if (OB_FAIL(ret)) {
  } else if (OB_ISNULL(pinned.get_obj())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (pinned.get_obj()->get_tablet_addr().is_disked()
      && !pinned.get_obj()->is_empty_shell() && !tablet_id.is_ls_inner_tablet()
      && OB_FAIL(STORAGE_META_SERVICE.get_native_row_store(tablet_id, native_store))) {
  } else if (native_store != nullptr) {
    ret = native_flush_status(native_store->resume_reclamation(
        *lease.get(), tablet_id.id(), native_maintenance_timeout(deadline_us)));
  } else {
    const auto &tablet = *pinned.get_obj();
    const auto &meta = tablet.get_tablet_meta();
    const auto &coverage = meta.transaction_row_coverage_;
    if (tablet.get_tablet_addr().is_disked() && !meta.is_empty_shell_
        && meta.tablet_id_ == tablet_id && meta.has_readable_transaction_row_coverage()) {
      ret = evict_transaction_rows(lease, tablet_id, coverage, deadline_us, nullptr, no_pending_sstables);
    }
  }
  return ret;
}

static bool has_transaction_sstable_support(const ObStorageSchema &schema)
{
  const auto type = schema.get_index_type();
  return schema.is_user_data_table()
      || schema.get_table_type() == share::schema::SYSTEM_TABLE
      || share::schema::is_aux_lob_table(schema.get_table_type())
      || share::schema::is_index_support_empty_table_opt(type)
      || share::schema::ObSimpleTableSchemaV2::is_spatial_index(type)
      || share::schema::is_local_fts_index(type)
      || share::schema::is_multivalue_index_aux(type)
      || share::schema::is_vec_delta_buffer_type(type)
      || share::schema::is_vec_index_snapshot_data_type(type)
      || share::schema::is_vec_index_id_type(type)
      || share::schema::is_vec_rowkey_vid_type(type)
      || share::schema::is_vec_vid_rowkey_type(type)
      || share::schema::is_local_hybrid_vec_index(type)
      || share::schema::is_local_vec_ivf_index(type)
      || type == share::schema::INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY;
}

static int64_t transaction_freeze_lower_bound(const ObTablet &tablet, const ObTabletTableStore &store)
{
  const auto start = tablet.get_clog_checkpoint_scn().get_val_for_tx();
  const auto *meta_major = store.get_meta_major_sstable();
  const auto major = MAX(tablet.get_last_major_snapshot_version(),
      meta_major == nullptr ? 0 : meta_major->get_snapshot_version());
  // A logical major snapshot can advance without covering local row writes.
  return tablet.get_tablet_meta().transaction_row_coverage_.is_valid() ? start : MAX(start, major);
}

int ObLS::writeback_transaction_tablet(const ObTabletID &id)
{
  const int64_t deadline = ObClockGenerator::getClock() + ObFreezer::SYNC_FREEZE_DEFAULT_RETRY_TIME;
  ObLSLockGuard guard(this, lock_, LSLOCKALL, 0, deadline);
  if (!guard.locked() || IS_NOT_INIT || is_offline() || !is_local_append_mode_ || !rust_transaction_runtime_) {
    return OB_EAGAIN;
  }
  return materialize_rust_tablet_(id, 0, deadline, nullptr, nullptr, 0, false, false);
}

int64_t ObLS::prepare_transaction_writeback(const int64_t limit, common::ObIArray<ObTabletID> &writeback)
{
  using transaction::transaction_rs::Code;
  constexpr int64_t writeback_bytes = 40L << 20;
  constexpr int64_t idle_writeback_bytes = 16L << 20;
  int64_t bytes = 0;
  TransactionEngineLease lease;
  ObLSLockGuard guard(this, lock_, LSLOCKALL, 0, ObClockGenerator::getClock() + 10000);
  if (limit <= 0 || !guard.locked() || IS_NOT_INIT || is_offline() || !is_local_append_mode_
      || !rust_transaction_runtime_ || rust_transaction_runtime_->lease_engine(lease) != OB_SUCCESS) {
    return bytes;
  }

  const auto due = lease.get()->tablets_for_eviction();
  if (!due.empty()) {
    std::unique_lock checkpoint_guard(rust_transaction_checkpoint_mutex_, std::try_to_lock);
    if (checkpoint_guard.owns_lock()) {
      for (const uint64_t id : due) {
        const int rc = resume_installed_rust_eviction_(ObTabletID(id),
            ObClockGenerator::getClock() + ObFreezer::SYNC_FREEZE_DEFAULT_RETRY_TIME, lease, !rust_transaction_pending_sstables_);
        if (rc != OB_SUCCESS && rc != OB_EAGAIN) {
          LOG_WARN_RET(rc, "could not resume transaction row eviction", K(id));
        }
      }
    }
  }

  const uint64_t retained = lease.get()->retained_row_bytes();
  if (retained < static_cast<uint64_t>(MIN(limit, idle_writeback_bytes))) {
    return bytes;
  }
  const bool sample = retained < static_cast<uint64_t>(limit);
  // Start one batch with room for concurrent writes while its SSTables are built.
  const bool active_pressure = retained >= static_cast<uint64_t>(limit - limit / 4);
  const auto plan = lease.get()->tablets_for_freeze(0);
  if (plan.code != Code::Ok) {
    return bytes;
  }
  const uint64_t idle_batch_bytes = static_cast<uint64_t>(MAX(idle_writeback_bytes, limit / 4));
  uint64_t idle_bytes = 0;
  for (const uint64_t id : plan.tablets) {
    const ObTabletID tablet_id(id);
    ObTabletHandle pinned;
    if (tablet_id.is_ls_inner_tablet()
        || get_tablet(tablet_id, pinned) != OB_SUCCESS) {
      continue;
    }
    auto &tablet = *pinned.get_obj();
    const auto &meta = tablet.get_tablet_meta();
    if (!meta.local_status_.is_none()
        || tablet.has_truncate_info() || (meta.fork_info_.is_valid() && !meta.fork_info_.is_complete())) {
      continue;
    }

    ObArenaAllocator allocator("RustFreezeSize");
    ObStorageSchema *schema = nullptr;
    ObTabletMemberWrapper<ObTabletTableStore> store;
    if (tablet.load_storage_schema(allocator, schema) == OB_SUCCESS && has_transaction_sstable_support(*schema)
        && tablet.fetch_table_store(store) == OB_SUCCESS) {
      const auto lower = transaction_freeze_lower_bound(tablet, *store.get_member());
      if (lower >= 0) {
        bool idle = false;
        const auto dirty = lease.get()->unpublished_tablet_bytes(id, lower, limit - bytes, sample, idle);
        const bool eligible = idle ? idle_bytes < idle_batch_bytes : !sample || active_pressure;
        if (eligible && dirty >= (idle ? idle_writeback_bytes : writeback_bytes)) {
          const auto *last = static_cast<const blocksstable::ObSSTable *>(
              store.get_member()->get_minor_sstables().get_boundary_table(true /* last */));
          blocksstable::ObSSTableMetaHandle metadata;
          // A sparse update can require a full predecessor image in the new MINI.
          // Allow small updates to accumulate after a large physical publication.
          if (last == nullptr || (last->get_meta(metadata) == OB_SUCCESS
              && dirty >= static_cast<uint64_t>(metadata.get_sstable_meta().get_basic_meta().original_size_ / 2))) {
            const int rc = writeback.push_back(tablet_id);
            if (rc != OB_SUCCESS) {
              LOG_WARN_RET(rc, "could not enqueue transaction tablet for writeback", K(rc), K(tablet_id));
            } else if (idle) {
              idle_bytes += dirty;
            }
          }
        }
        if (!sample) {
          bytes += dirty;
        }
        if (bytes == limit) {
          break;
        }
      }
    }
  }
  return bytes;
}

int ObLS::materialize_rust_tablet_(const ObTabletID &tablet_id, const uint64_t minimum,
                                   const int64_t deadline_us,
                                   const TransactionEffectSource *effect_source,
                                   const share::schema::ObTableSchema *effect_schema,
                                   const int64_t effect_storage_schema_version,
                                    const bool allow_truncate_info, const bool include_pending)
{
  namespace native_tx = transaction::transaction_rs;
  int ret = OB_SUCCESS;
  TransactionEngineLease lease;
  ObTabletHandle pinned;
  const tablet_storage_rs::StoreHandle *native_store = nullptr;
  ObArenaAllocator allocator("RustTabFreeze");
  ObStorageSchema *schema = nullptr;
  ObStorageSchema updated_schema;
  ObTableHandleV2 candidate;
  if (effect_source == nullptr && OB_FAIL(rust_transaction_runtime_->lease_engine(lease))) {
  } else if (OB_FAIL(get_tablet(tablet_id, pinned))) {
  } else if (tablet_id.is_ls_inner_tablet()) {
  } else if (pinned.get_obj()->get_tablet_addr().is_disked()
      && !pinned.get_obj()->is_empty_shell()
      && OB_FAIL(STORAGE_META_SERVICE.get_native_row_store(tablet_id, native_store))) {
  } else if (native_store != nullptr) {
    if (effect_source != nullptr) {
      ret = OB_NOT_SUPPORTED;
    } else {
      const std::lock_guard checkpoint_guard(rust_transaction_checkpoint_mutex_);
      ret = flush_native_tablet(*native_store, lease, tablet_id, minimum, deadline_us);
    }
  } else if (OB_FAIL(pinned.get_obj()->load_storage_schema(allocator, schema))) {
  } else if (!has_transaction_sstable_support(*schema)) {
    if (effect_source != nullptr) {
      const auto lower = pinned.get_obj()->get_clog_checkpoint_scn().get_val_for_tx();
      if (lower < 0) {
        ret = OB_STATE_NOT_MATCH;
      } else {
        auto rows = effect_source->freeze(tablet_id.id(), lower, minimum);
        if (rows->status() != native_tx::Code::Ok || !rows->is_empty()) {
          ret = OB_NOT_SUPPORTED;
        }
      }
    }
  // A durable effect exports the source Tablet's own rows at its fixed cutoff.
  // The fork copy later merges inherited SSTables with the Tablet's local minors.
  } else if (!pinned.get_obj()->get_tablet_meta().local_status_.is_none()
      || (!allow_truncate_info && pinned.get_obj()->has_truncate_info())
      || (effect_source == nullptr && pinned.get_obj()->get_tablet_meta().fork_info_.is_valid()
          && !pinned.get_obj()->get_tablet_meta().fork_info_.is_complete())) {
    ret = minimum == 0 ? OB_SUCCESS : OB_EAGAIN;
  } else {
    auto &tablet = *pinned.get_obj();
    const auto start = tablet.get_clog_checkpoint_scn();
    const auto &previous = tablet.get_tablet_meta().transaction_row_coverage_;
    if (minimum != 0 && previous.is_valid() && previous.through_version_ >= minimum) {
      return OB_SUCCESS;
    }
    ObTabletMemberWrapper<ObTabletTableStore> store;
    ObSEArray<ObTableHandleV2, 8> memtables;
    if (OB_FAIL(tablet.fetch_table_store(store)) || OB_FAIL(tablet.get_memtables(memtables))) {
      return ret;
    }
    const blocksstable::ObSSTable *meta_major = store.get_member()->get_meta_major_sstable();
    const auto lower = transaction_freeze_lower_bound(tablet, *store.get_member());
    if (lower < 0) {
      return minimum == 0 ? OB_SUCCESS : OB_EAGAIN;
    }
    if (previous.is_valid()) {
      if (static_cast<uint64_t>(lower) != previous.through_version_
          || (meta_major != nullptr && meta_major->get_physical_write_upper() > lower)) {
        return minimum == 0 ? OB_SUCCESS : OB_EAGAIN;
      }
      const auto &majors = store.get_member()->get_major_sstables();
      for (int64_t i = 0; i < majors.count(); ++i) {
        const auto *major = majors.at(i);
        const auto certified = major->get_transaction_coverage_through();
        if (major->get_physical_write_upper() > lower
            && (certified == 0 || certified > previous.through_version_)) {
          return minimum == 0 ? OB_SUCCESS : OB_EAGAIN;
        }
      }
    }
    if (store.get_member()->get_ddl_memtable_count() != 0
        || !store.get_member()->get_ddl_sstables().empty()) {
      return minimum == 0 ? OB_SUCCESS : OB_EAGAIN;
    }
    for (int64_t i = 0; i < memtables.count(); ++i) {
      if (!memtables.at(i).get_table()->is_empty()) {
        return minimum == 0 ? OB_SUCCESS : OB_EAGAIN;
      }
    }
    const auto &minors = store.get_member()->get_minor_sstables();
    bool contains_pending = false;
    for (int64_t i = 0; i < minors.count(); ++i) {
      const auto *sstable = minors.at(i);
      contains_pending |= sstable->contain_uncommitted_row();
      const auto upper = sstable->contain_uncommitted_row() ? sstable->get_max_merged_trans_version()
          : MAX(sstable->get_max_merged_trans_version(), sstable->get_upper_trans_version());
      const auto certified = sstable->get_transaction_coverage_through();
      if ((sstable->contain_uncommitted_row() && !previous.is_valid())
          || (upper > lower && (!previous.is_valid() || certified == 0 || certified > previous.through_version_))) {
        return minimum == 0 ? OB_SUCCESS : OB_EAGAIN;
      }
    }
    std::unique_lock checkpoint_guard(rust_transaction_checkpoint_mutex_, std::defer_lock);
    if (effect_source == nullptr) {
      // Reclamation must observe either the old root or the newly selected SSTable.
      checkpoint_guard.lock();
    }
    auto installed_coverage = previous;
    auto frozen = effect_source == nullptr ? lease.get()->freeze_tablet(tablet_id.id(), lower, !contains_pending, include_pending)
        : effect_source->freeze(tablet_id.id(), lower, minimum);
    SCN end;
    const auto status = frozen->status();
    if (status == native_tx::Code::ApplyPending) {
      ret = OB_EAGAIN;
    } else if (status == native_tx::Code::PhysicalMergeRequired || status == native_tx::Code::InvalidVersion) {
      // This Tablet can still recover from the complete transaction checkpoint.
      ret = minimum == 0 ? OB_SUCCESS : OB_EAGAIN;
    } else if (status == native_tx::Code::Fenced || status == native_tx::Code::LocalAppendDisabled) {
      ret = OB_NOT_MASTER;
    } else if (status != native_tx::Code::Ok) {
      ret = OB_IO_ERROR;
    } else if (OB_FAIL(end.convert_for_logservice(frozen->replay_scn()))) {
    } else if (frozen->replay_scn() < minimum) {
      ret = OB_EAGAIN;
    } else if (OB_FAIL(build_transaction_sstable(*this, pinned, deadline_us, *schema, updated_schema,
        start, end, *frozen, allocator, candidate, effect_schema, effect_storage_schema_version))) {
      if (ret == OB_NOT_SUPPORTED && minimum == 0) {
        ret = OB_SUCCESS;
      }
    } else if (candidate.is_valid()) {
      const blocksstable::ObSSTable *sstable = nullptr;
      ObTabletHandle installed;
      if (OB_FAIL(candidate.get_sstable(sstable))) {
      } else {
        ObUpdateTableStoreParam param(tablet.get_snapshot_version(), tablet.get_multi_version_start(),
                                      updated_schema.is_valid() ? &updated_schema : schema, sstable, false);
        param.expected_tablet_ = &tablet;
        param.transaction_row_coverage_ = {
          previous.is_valid() ? previous.from_version_ : static_cast<uint64_t>(lower),
          static_cast<uint64_t>(end.get_val_for_tx()),
          frozen->replay_lsn()
        };
        if (sstable->contain_uncommitted_row()) {
          DEBUG_SYNC(BEFORE_PENDING_SSTABLE_ROOT_INSTALL);
        }
        if (OB_FAIL(param.init_with_compaction_info(
                ObCompactionTableStoreParam(compaction::MINI_MERGE, end, false, false)))) {
        } else if (OB_FAIL(update_tablet_table_store(tablet_id, param, installed))) {
        } else if (OB_ISNULL(installed.get_obj())) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          if (sstable->contain_uncommitted_row()) {
            DEBUG_SYNC(AFTER_PENDING_SSTABLE_ROOT_INSTALL);
            rust_transaction_pending_sstables_ = true;
          }
          installed_coverage = installed.get_obj()->get_tablet_meta().transaction_row_coverage_;
          // The native MINI bypasses the memtable merge context that requests
          // snapshot GC renewal for normal minor compaction.
          auto *freeze_info = share::server_service<ObFreezeInfoMgr>();
          const int64_t published_version = sstable->get_max_merged_trans_version();
          if (freeze_info != nullptr && published_version > 0 && published_version < INT64_MAX) {
            freeze_info->get_snapshot_gc_scn_renewal_state().update_target_scn(published_version);
          }
        }
      }
    }
    if (OB_SUCC(ret) && effect_source == nullptr && status == native_tx::Code::Ok && installed_coverage.is_valid()) {
      ret = evict_transaction_rows(lease, tablet_id, installed_coverage, deadline_us, &*frozen,
                                   !rust_transaction_pending_sstables_);
    }
  }
  return ret;
}

int ObLS::materialize_effect_source(const ObTabletID &source_tablet, const uint64_t through,
                                    const TransactionEffectSource &effect_source,
                                    const share::schema::ObTableSchema &effect_schema,
                                    const int64_t effect_storage_schema_version,
                                    const bool allow_truncate_info)
{
  if (!source_tablet.is_valid()
      || source_tablet.is_ls_inner_tablet() || through == 0 || effect_storage_schema_version <= 0) {
    return OB_INVALID_ARGUMENT;
  }
  int ret = OB_EAGAIN;
  for (int attempt = 0; attempt < 3 && ret == OB_EAGAIN; ++attempt) {
    ret = materialize_rust_tablet_(source_tablet, through, INT64_MAX, &effect_source, &effect_schema,
                                  effect_storage_schema_version, allow_truncate_info);
  }
  return ret;
}

int ObLS::prepare_data_for_major_freeze(const SCN &cutoff, const int64_t deadline_us)
{
  int ret = OB_SUCCESS;
  {
    ObLSLockGuard guard(this, lock_, LSLOCKALL, 0, deadline_us);
    if (!guard.locked()) {
      ret = OB_TIMEOUT;
    } else if (is_offline()) {
      ret = OB_LS_OFFLINE;
    } else {
      ret = materialize_rust_tablets_(cutoff.get_val_for_tx(), deadline_us);
    }
  }
  return ret;
}

int ObLS::read_rust_transaction_restore_checkpoint_(std::vector<uint8_t> &image)
{
  constexpr int64_t RETRY_DEADLINE_US = 10L * 1000L * 1000L;
  constexpr int64_t RETRY_INTERVAL_US = 10L * 1000L;
  int ret = OB_SUCCESS;
  ObLSLockGuard guard(this, lock_, LSLOCKALL, 0);
  if (!guard.locked() || is_offline()) {
    ret = OB_EAGAIN;
  } else {
    const std::lock_guard checkpoint_guard(rust_transaction_checkpoint_mutex_);
    const int64_t deadline = ObTimeUtility::current_time() + RETRY_DEADLINE_US;
    int64_t retry_count = 0;
    while (true) {
      ret = publish_rust_transaction_checkpoint_();
      if (ret != OB_EAGAIN || ObTimeUtility::current_time() >= deadline) {
        break;
      }
      if (retry_count == 0) {
        LOG_INFO("waiting for WAL application before restore checkpoint", K(deadline));
      }
      ++retry_count;
      ob_usleep(RETRY_INTERVAL_US);
    }
    if (OB_SUCC(ret)) {
      ret = STORAGE_META_SERVICE.read_transaction_checkpoint(image);
    }
    if (retry_count > 0) {
      LOG_INFO("restore checkpoint publication retry finished", KR(ret), K(retry_count));
    }
  }
  return ret;
}

int ObLS::flush_rust_transaction_checkpoint_()
{
  // Maintenance can change the image without advancing the WAL. Serialize
  // capture and publication so an older image cannot replace it at the same LSN.
  const std::lock_guard checkpoint_guard(rust_transaction_checkpoint_mutex_);
  return publish_rust_transaction_checkpoint_();
}

int ObLS::pending_row_resolution_scn(uint64_t &scn)
{
  using transaction::transaction_rs::Code;
  TransactionEngineLease lease;
  if (!rust_transaction_runtime_) {
    return OB_EAGAIN;
  }
  int ret = rust_transaction_runtime_->lease_engine(lease);
  if (OB_SUCC(ret)) {
    const auto result = lease.get()->pending_row_resolution_scn();
    if (result.code == Code::Ok) {
      scn = result.version;
    } else {
      ret = result.code == Code::ApplyPending ? OB_EAGAIN : OB_STATE_NOT_MATCH;
    }
  }
  return ret;
}

int ObLS::resolve_pending_row(
    const uint64_t id, const uint64_t sequence, bool &pending, int64_t &commit_version)
{
  return rust_transaction_runtime_ ? rust_transaction_runtime_->resolve_pending_row(
      id, sequence, pending, commit_version) : OB_EAGAIN;
}

int ObLS::publish_rust_transaction_checkpoint_()
{
  if (!rust_transaction_runtime_) {
    return OB_EAGAIN;
  }
  TransactionEngineLease lease;
  int ret = rust_transaction_runtime_->lease_engine(lease);
  if (ret != OB_SUCCESS) {
    return ret;
  }
  using transaction::transaction_rs::Code;
  uint64_t oldest_pending = UINT64_MAX;
  if (rust_transaction_pending_sstables_) {
    if (OB_FAIL(ls_tablet_svr_.oldest_pending_sstable_boundary(oldest_pending))) {
      return ret;
    }
    rust_transaction_pending_sstables_ = oldest_pending != UINT64_MAX;
  }
  const auto checkpoint = lease.get()->checkpoint(oldest_pending);
  if (checkpoint->status() == Code::ApplyPending) {
    return OB_EAGAIN;
  }
  if (checkpoint->status() == Code::Fenced) {
    return OB_NOT_MASTER;
  }
  if (checkpoint->status() != Code::Ok) {
    return OB_IO_ERROR;
  }

  SCN replay_scn;
  if (OB_FAIL(replay_scn.convert_for_logservice(checkpoint->replay_scn()))) {
  } else if (OB_FAIL(STORAGE_META_SERVICE.write_transaction_checkpoint(
      checkpoint->replay_lsn(), checkpoint->bytes(), true /* refresh_at_same_lsn */))) {
  } else if (lease.get()->acknowledge_checkpoint(*checkpoint) != Code::Ok) {
    ret = OB_STATE_NOT_MATCH;
  } else {
    rust_transaction_checkpoint_scn_.inc_update(replay_scn);
    LOG_INFO("published transaction checkpoint", K(replay_scn),
        "replay_lsn", checkpoint->replay_lsn(),
        "mvcc_retained_row_bytes", lease.get()->retained_row_bytes(),
        "checkpoint_bytes", checkpoint->bytes().size());
  }
  return ret;
}

int ObLS::update_tablet_to_empty_shell(const ObTabletID &tablet_id)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(DEBUG_SYNC(BEFORE_TABLET_EMPTY_SHELL))) {
    return ret;
  }
  // Serialize with checkpoint capture, selection and acknowledgment.
  const std::lock_guard checkpoint_guard(rust_transaction_checkpoint_mutex_);
  return ls_tablet_svr_.update_tablet_to_empty_shell(tablet_id);
}

bool ObLS::checkpoint_allows_tablet_release_(const ObTabletID &tablet_id)
{
  TransactionEngineLease lease;
  return rust_transaction_runtime_ && rust_transaction_runtime_->lease_engine(lease) == OB_SUCCESS
      && lease.get()->can_release_tablet(tablet_id.id());
}

int ObLS::advance_checkpoint_by_flush(SCN recycle_scn,
                                      const int64_t abs_timeout_ts,
                                      const bool is_global_freeze,
                                      const ObFreezeSourceFlag source)
{
  int ret = OB_SUCCESS;
  {
    ObLSLockGuard guard(this, lock_, LSLOCKALL, 0, abs_timeout_ts);
    if (!guard.locked()) {
      return OB_TIMEOUT;
    }
    if (OB_FAIL(materialize_rust_tablets_(0, abs_timeout_ts, !is_global_freeze /* installed_only */))) {
      return ret;
    } else if (OB_FAIL(flush_rust_transaction_checkpoint_())) {
      return ret;
    }
  }
  if (is_global_freeze) {
    ObDataCheckpoint::set_global_freeze();
    LOG_INFO("set global freeze");
  }
  ObDataCheckpoint::set_freeze_source(source);
  ret = checkpoint_executor_.advance_checkpoint_by_flush(recycle_scn);
  ObDataCheckpoint::reset_freeze_source();
  ObDataCheckpoint::reset_global_freeze();
  return ret;
}

int ObLS::flush_to_recycle_clog()
{
  int ret = OB_SUCCESS;
  int64_t read_lock = LSLOCKALL;
  int64_t write_lock = 0;

  ObLSLockGuard lock_myself(this, lock_, read_lock, write_lock);
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(is_offline())) {
    ret = OB_MINOR_FREEZE_NOT_ALLOW;
  } else if (OB_FAIL(flush_rust_transaction_checkpoint_())) {
  } else if (FALSE_IT(ObDataCheckpoint::set_freeze_source(ObFreezeSourceFlag::CLOG_CHECKPOINT))) {
  } else if (OB_FAIL(checkpoint_executor_.advance_checkpoint_by_flush(SCN::invalid_scn() /*recycle_scn*/))) {
  }
  ObDataCheckpoint::reset_freeze_source();
  return ret;
}

int ObLS::check_ls_need_online(bool &need_online)
{
  int ret = OB_SUCCESS;
  need_online = true;
  if (OB_FAIL(ls_meta_.check_ls_need_online(need_online))) {
  }
  return ret;
}

int ObLS::set_restore_status(const ObRestoreStatus &restore_status)
{
  int ret = OB_SUCCESS;
  WRLockGuard guard(meta_rwlock_);

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "ls is not inited", K(ret), K(ls_meta_));
  } else if (!restore_status.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
    LOG_WARN("set restore status get invalid argument", K(ret), K(restore_status));
  // restore status should be update after ls stopped, to make sure restore task
  // will be finished later.
  } else if (!ls_meta_.get_persistent_state().can_update_ls_meta()) {
    ret = OB_STATE_NOT_MATCH;
    STORAGE_LOG(WARN, "state not match, cannot update ls meta", K(ret), K(ls_meta_));
  } else if (OB_FAIL(ls_meta_.set_restore_status(restore_status))) {
  }
  return ret;
}

}
}
