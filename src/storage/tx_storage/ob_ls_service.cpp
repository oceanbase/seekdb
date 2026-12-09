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

#include "ob_ls_service.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "share/ob_debug_sync.h"
#include "share/ob_occam_thread_pool.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/ls/ob_ls.h"
#include "storage/ls/rust_transaction_runtime.h"
#include "share/ls/ob_restore_status.h"
#include "logservice/ob_log_service.h"
#include "storage/ls/ob_ts_mgr.h"
#include "storage/concurrency_control/ob_weak_read_util.h"
#include "storage/meta_store/storage_meta_service.h"
#include "storage/meta_store/ob_local_storage_meta_service.h"
#include "share/ob_share_util.h"
#include "storage/allocator/ob_mds_allocator.h"
#include "storage/meta_mem/ob_storage_meta_mem_mgr.h"
#include "storage/allocator/ob_shared_memory_allocator_mgr.h"  // needed by relocated destructor logic in the throttle helper
#include "share/resource_limit_calculator/ob_resource_limit_calculator.h"  // relocated-definition owner

namespace oceanbase
{
using namespace share;
using namespace wal;
using namespace lib;
using namespace logservice;
namespace storage
{
#define OB_BREAK_FAIL(statement) (OB_UNLIKELY(((++process_point) && break_point == process_point && OB_FAIL(OB_BREAK_BY_TEST)) || OB_FAIL(statement)))

ObLSService::ObLSService()
  : is_inited_(false),
    is_running_(false),
    is_stopped_(false),
    boot_append_mode_(true),
    ls_(nullptr),
    ls_allocator_(),
    change_lock_(common::ObLatchIds::LS_CHANGE_LOCK)
{}

ObLSService::~ObLSService()
{
  destroy();
}

void ObLSService::destroy()
{
  int ret = OB_SUCCESS;
  LOG_INFO("destroy ls service", KP(this));
  if (!is_inited_) {
    return;
  } else if (is_running_ || !is_stopped_) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("should has been stopped before destroy", K(ret), K_(is_running), K_(is_stopped), KP(this));
  }
  if (OB_NOT_NULL(ls_)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("ls service still owns log stream while destroying", K(ret), KP_(ls));
  }
  OB_ASSERT(OB_SUCCESS == ret);
  if (OB_SUCCESS != ret) {
    return;
  }
  ls_allocator_.destroy();
  is_inited_ = false;
}

int ObLSService::stop()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
    LOG_ERROR("ls service not inited, cannot stop.", K(ret));
  } else if (!is_running_ || is_stopped_) {
    // do nothing
  } else {
    // Close admission, then finish all accepted aborts before retiring the LS.
    std::unique_ptr<common::occam::ObOccamThreadPool> rollback_pool;
    {
      std::unique_lock rollback_guard(rollback_pool_lock_);
      rollback_pool = std::move(rollback_pool_);
      rollback_drained_.wait(rollback_guard, [this] { return pending_rollbacks_ == 0; });
    }
    rollback_pool.reset();
    ObLS *ls = nullptr;
    const bool remove_from_disk = false;

    lib::ObMutexGuard change_guard(change_lock_);
    if (OB_FAIL(get_ls(ls))) {
      if (OB_LS_NOT_EXIST == ret) {
        ret = OB_SUCCESS;
      } else {
      }
    } else if (OB_FAIL(stop_and_remove_ls_(ls, remove_from_disk))) {
    }
    is_running_ = false;
    is_stopped_ = true;
  }
  LOG_INFO("stop ls service");
  return ret;
}

int ObLSService::wait()
{
  int ret = OB_SUCCESS;
  if (OB_NOT_NULL(ls_)) {
    auto *t3m = ::oceanbase::share::server_service<ObStorageMetaMemMgr>();
    bool released = false;
    if (OB_ISNULL(t3m)) {
      ret = OB_ERR_UNEXPECTED;
      LOG_ERROR("storage metadata manager is unavailable while waiting for LS", KR(ret));
    } else {
      // stop() removes tablets, but their deferred GC still calls back into
      // the LS-owned MDS manager. Keep the LS alive until those references
      // drain; destroying it earlier leaves dangling MDS recorder links.
      while (OB_SUCC(ret) && !released) {
        if (OB_FAIL(t3m->check_all_meta_mem_released(released, "ls_wait"))) {
          LOG_WARN("check metadata release before destroying LS failed", KR(ret));
        } else if (!released) {
          bool all_tablet_cleaned = false;
          const int gc_ret = t3m->gc_tablets_in_queue(all_tablet_cleaned);
          if (OB_SUCCESS != gc_ret) {
            LOG_WARN("recycle deferred tablets while waiting for LS failed", K(gc_ret));
          }
          ob_usleep(10 * 1000);
        }
      }
      if (OB_SUCC(ret)) free_ls_(ls_);
    }
  }
  return ret;
}

void ObLSService::run_registered_freeze(uint64_t generation, bool log_stream)
{
  // Keep the log stream alive while executing a queued request.
  lib::ObMutexGuard change_guard(change_lock_);
  if (is_running_ && ls_ != nullptr) {
    ls_->get_freezer()->run_registered_freeze(generation, log_stream);
  }
}

int ObLSService::init(storage_io::BlockOwner &block_file)
{
  int ret = OB_SUCCESS;
  const char *OB_LS_SERVICE = "LSSvr";
  const int64_t LS_ALLOC_TOTAL_LIMIT = 1024 * 1024 * 1024;

  if (IS_INIT) {
    ret = OB_INIT_TWICE;
  } else if (OB_FAIL(ls_allocator_.init(common::OB_MALLOC_NORMAL_BLOCK_SIZE,
                                        OB_LS_SERVICE,
                                        LS_ALLOC_TOTAL_LIMIT))) {
  } else {
    block_file_ = &block_file;
    is_inited_ = true;
  }
  if (OB_FAIL(ret)) {
    ls_allocator_.destroy();
  }
  return ret;
}

int ObLSService::start()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
    LOG_ERROR("ls service is not inited, cannot start.", K(ret));
  } else if (OB_UNLIKELY(is_running_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    auto pool = std::make_unique<common::occam::ObOccamThreadPool>();
    if (OB_FAIL(pool->init(16, 10, "TxnCompletion", share::server_run_wrapper()))) {
      return ret;
    }
    {
      std::lock_guard rollback_guard(rollback_pool_lock_);
      rollback_pool_ = std::move(pool);
    }
    // The append/replay mode follows the boot profile even while startup keeps
    // the write gate closed until all role capabilities are ready.
    boot_append_mode_ = !share::server_is_recovery_mode();
    LOG_INFO("ls service start successfully");
    is_running_ = true;
  }
  return ret;
}

data_plane::LocalRollbackResult ObLSService::rollback_transaction(
    std::unique_ptr<data_plane::ILocalTransaction> &tx, const int64_t deadline_us)
{
  int ret = OB_SUCCESS;
  auto pending = std::make_shared<std::unique_ptr<data_plane::ILocalTransaction>>();
  ObFuture<int> result;
  {
    std::lock_guard rollback_guard(rollback_pool_lock_);
    if (rollback_pool_ == nullptr) {
      return {OB_NOT_RUNNING, false};
    } else {
      *pending = std::move(tx);
      ret = rollback_pool_->commit_task(result, [this, pending]() {
        (void)DEBUG_SYNC(BEFORE_TX_ABORT_DECISION);
        const int status = (*pending)->finish(true);
        pending->reset();
        {
          std::lock_guard rollback_guard(rollback_pool_lock_);
          if (--pending_rollbacks_ == 0) {
            rollback_drained_.notify_all();
          }
        }
        return status;
      });
      if (!result.is_valid()) {
        tx = std::move(*pending);
        return {ret == OB_BUF_NOT_ENOUGH ? OB_EAGAIN : ret, false};
      }
      ++pending_rollbacks_;
    }
  }
  while (!result.is_ready()) {
    const int64_t now = ObTimeUtility::current_time();
    if (now >= deadline_us) {
      return {OB_TIMEOUT, true};
    }
    const int64_t remaining_us = deadline_us - now;
    ret = result.wait_for(remaining_us / 1000 + (remaining_us % 1000 != 0));
    if (ret != OB_SUCCESS && ret != OB_TIMEOUT) {
      return {ret, true};
    }
  }
  int *status = nullptr;
  return {OB_FAIL(result.get(status)) ? ret : *status, true};
}

int ObLSService::dispatch_commit_response(const std::function<void()> &complete)
{
  constexpr size_t batch_size = 8;
  constexpr size_t queue_capacity = 1024;
  std::lock_guard guard(rollback_pool_lock_);
  if (rollback_pool_ == nullptr) {
    return OB_NOT_RUNNING;
  } else if (responses_.size() >= queue_capacity) {
    return OB_EAGAIN;
  }
  responses_.push_back(complete);
  if (response_workers_ > 0 &&
      (response_workers_ >= 16 || responses_.size() <= response_workers_ * batch_size)) {
    return OB_SUCCESS;
  }

  ObFuture<int> result;
  const int ret = rollback_pool_->commit_task(result, [this]() {
    std::function<void()> batch[batch_size];
    for (;;) {
      size_t count = 0;
      {
        std::lock_guard guard(rollback_pool_lock_);
        if (responses_.empty()) {
          --response_workers_;
          if (--pending_rollbacks_ == 0) {
            rollback_drained_.notify_all();
          }
          return OB_SUCCESS;
        }
        while (count < batch_size && !responses_.empty()) {
          batch[count++] = std::move(responses_.front());
          responses_.pop_front();
        }
      }
      for (size_t i = 0; i < count; ++i) {
        batch[i]();
        batch[i] = nullptr;
      }
    }
  });
  if (!result.is_valid()) {
    if (response_workers_ == 0) {
      responses_.pop_back();
      return ret;
    }
  } else {
    ++response_workers_;
    ++pending_rollbacks_;
  }
  return OB_SUCCESS;
}

int ObLSService::inner_create_ls_(const ObRestoreStatus &restore_status,
                                  const SCN &create_scn,
                                  const wal::LSN &clog_base_lsn,
                                  ObLS *&ls)
{
  int ret = OB_SUCCESS;
  const char *OB_LS_MODE = "ObLS";
  ObMemAttr memattr(OB_LS_MODE);
  void *buf = NULL;
  if (OB_ISNULL(buf = ls_allocator_.alloc(sizeof(ObLS), memattr))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (FALSE_IT(ls = new (buf) ObLS(*block_file_))) {

  } else if (OB_FAIL(ls->init(restore_status, create_scn, clog_base_lsn))) {
  }
  if (OB_FAIL(ret) && NULL != ls) {
    ls->~ObLS();
    ls_allocator_.free(ls);
    ls = NULL;
  }
  return ret;
}

void ObLSService::free_ls_(ObLS *ls)
{
  if (OB_NOT_NULL(ls)) {
    if (ls_ == ls) {
      ls_ = nullptr;
    }
    ls->~ObLS();
    ls_allocator_.free(ls);
  }
}

int ObLSService::publish_ls_(ObLS *ls)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(ls)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_NOT_NULL(ls_)) {
    ret = OB_INIT_TWICE;
    LOG_WARN("the local log stream already exists", K(ret), KP(ls), KP_(ls));
  } else {
    ls_ = ls;
    LOG_INFO("publish local log stream", KP(ls));
  }
  return ret;
}

int ObLSService::create_ls()
{
  int ret = OB_SUCCESS;
  LOG_INFO("create_ls begin");
  DEBUG_SYNC(BEFORE_CREATE_USER_LS);

  ObCreateLSCommonArg arg;
  arg.server_role_ = share::PRIMARY_SERVER_ROLE;
  arg.restore_status_ = ObRestoreStatus(ObRestoreStatus::Status::NONE);
  arg.create_scn_ = SCN::base_scn();
  arg.wal_base_info_.generate_by_default();
  arg.wal_base_info_.prev_log_info_.scn_ = arg.create_scn_;
  if (OB_FAIL(create_ls_(arg))) {
  }
  FLOG_INFO("create_ls finish", K(ret));
  return ret;
}

int ObLSService::create_ls_for_restore(
    const wal::BaseInfo &wal_base_info,
    const SCN &restore_checkpoint_scn,
    const std::vector<uint8_t> &transaction_checkpoint)
{
  int ret = OB_SUCCESS;
  uint64_t transaction_replay_lsn = 0;
  ObCreateLSCommonArg arg;
  if (!wal_base_info.is_valid() || !restore_checkpoint_scn.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
    LOG_WARN("invalid physical restore replay base",
        K(ret), K(wal_base_info), K(restore_checkpoint_scn));
  } else {
    namespace native_tx = transaction::transaction_rs;
    const auto position = native_tx::inspect_transaction_checkpoint(
        {transaction_checkpoint.data(), transaction_checkpoint.size()});
    if (position.code != native_tx::Code::Ok) {
      ret = OB_CHECKSUM_ERROR;
    } else if (position.replay_lsn < wal_base_info.curr_lsn_.val_ ||
               position.replay_scn < restore_checkpoint_scn.get_val_for_logservice()) {
      ret = OB_STATE_NOT_MATCH;
    } else {
      transaction_replay_lsn = position.replay_lsn;
    }
  }
  if (OB_SUCC(ret)) {
    arg.server_role_ = share::RESTORE_SERVER_ROLE;
    arg.restore_status_ = ObRestoreStatus(ObRestoreStatus::Status::RESTORE_DOING);
    arg.create_scn_ = restore_checkpoint_scn;
    arg.wal_base_info_ = wal_base_info;
  }
  if (OB_SUCC(ret) && OB_FAIL(create_ls_(arg))) {
  } else if (OB_SUCC(ret)) {
    ret = STORAGE_META_SERVICE.write_transaction_checkpoint(
        transaction_replay_lsn, {transaction_checkpoint.data(), transaction_checkpoint.size()});
  }
  return ret;
}

int ObLSService::update_ls_meta_for_physical_restore(const ObLSMeta &source_meta)
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
    LOG_WARN("ls service is not inited", K(ret));
  } else if (!source_meta.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
    LOG_WARN("invalid source ls meta", K(ret), K(source_meta));
  } else if (OB_FAIL(get_ls(ls))) {
    LOG_WARN("failed to get ls for physical restore meta update", K(ret));
  } else {
    ObLSLockGuard lock_ls(ls);
    if (OB_FAIL(ls->update_meta_for_physical_restore(source_meta))) {
      LOG_WARN("failed to update ls meta for physical restore", K(ret), K(source_meta));
    }
  }
  return ret;
}

int ObLSService::post_create_ls_(const bool is_restore, ObLS *ls)
{
  int ret = OB_SUCCESS;
  bool need_online = false;
  if (OB_FAIL(ls->check_ls_need_online(need_online))) {
  } else if (need_online) {
    if ((is_restore || !boot_append_mode_)
        && OB_FAIL(ls->online_in_replay_mode_without_lock())) {
      LOG_ERROR("failed to start ls in replay mode", K(ret), K(is_restore), K_(boot_append_mode));
    } else if (!is_restore && boot_append_mode_
               && OB_FAIL(ls->online_without_lock())) {
      LOG_ERROR("failed to start ls in append mode", K(ret));
    }
  }
  if (OB_SUCC(ret) && is_restore) {
    if (OB_FAIL(ls->set_start_restore_state())) {
    }
  } else if (OB_SUCC(ret) && OB_FAIL(ls->set_start_work_state())) {
    LOG_ERROR("ls set start work state failed", KR(ret), KPC(ls));
  }

  return ret;
}

int ObLSService::replay_create_ls(const ObLSMeta &ls_meta)
{
  int ret = OB_SUCCESS;
  lib::ObMutexGuard change_guard(change_lock_);
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!ls_meta.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(replay_create_ls_(ls_meta))) {
  }

  return ret;
}

int ObLSService::finish_ls_recovery()
{
  // NOTE: we only gc the ls that not create finished or removed.
  // the migrate failed ls will be gc at ObGarbageCollector.
  int ret = OB_SUCCESS;
  int tmp_ret = OB_SUCCESS;
  static const int64_t SLEEP_TS = 100_ms;
  ObLSPersistentState ls_status;
  ObLS *ls = nullptr;
  bool need_free = false;
  lib::ObMutexGuard change_guard(change_lock_);
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(get_ls(ls))) {
    if (OB_LS_NOT_EXIST == ret) {
      ret = OB_SUCCESS;
    } else {
    }
  // this must be succeed
  } else {
    ls_status = ls->get_persistent_state();
    if (ls_status.is_need_gc()) {
      do {
        if (OB_TMP_FAIL(ls->stop())) {
        } else {
          ls->wait();
        }
        if (OB_SUCCESS != tmp_ret) {
          ob_usleep(SLEEP_TS);
        }
      } while(tmp_ret != OB_SUCCESS);
    }
    {
      ObLSLockGuard lock_ls(ls);
      if (ls_status.is_init_state()) {
        remove_ls_(ls, true/*remove_from_disk*/);
        need_free = true;
      } else if (ls_status.is_zombie_state()) {
        remove_ls_(ls, true/*remove_from_disk*/);
        need_free = true;
      }
    }
    if (need_free) {
      free_ls_(ls);
    }
  }

  return ret;
}

int ObLSService::online_ls()
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  if (OB_FAIL(get_ls(ls))) {
    if (OB_LS_NOT_EXIST == ret) {
      ret = OB_SUCCESS;
    } else {
    }
  } else {
    ObLSLockGuard lock_ls(ls);
    if (OB_FAIL(post_create_ls_(false, ls))) {
    }
  }

  return ret;
}

int ObLSService::replay_create_ls_(const ObLSMeta &ls_meta)
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  ObLSCreateState state = ObLSCreateState::CREATE_STATE_INIT;

  if (OB_SUCCESS == (ret = get_ls(ls))) {
    ObLSLockGuard lock_ls(ls);
    if (OB_FAIL(ls->set_ls_meta(ls_meta))) {
    } else {
      LOG_INFO("updated existing ls for replay", K(ls_meta));
    }
  } else if (OB_LS_NOT_EXIST != ret) {
    LOG_WARN("fail to get ls before replay create", K(ret), K(ls_meta));
  } else if (FALSE_IT(ret = OB_SUCCESS)) {
  } else if (OB_FAIL(inner_create_ls_(ObRestoreStatus(ObRestoreStatus::Status::NONE),
                                      ls_meta.get_clog_checkpoint_scn(),
                                      ls_meta.get_clog_base_lsn(),
                                      ls))) {
  } else {
    state = ObLSCreateState::CREATE_STATE_LS_ALLOCATED;
    ObLSLockGuard lock_ls(ls);
    if (OB_FAIL(ls->set_ls_meta(ls_meta))) {
    } else if (OB_FAIL(publish_ls_(ls))) {
    } else if (FALSE_IT(state = ObLSCreateState::CREATE_STATE_PUBLISHED)) {
    } else if (OB_FAIL(ls->load_ls())) {
    } else {
      LOG_INFO("success replay create ls", K(ret), K(ls_meta));
    }
  }
  if (OB_FAIL(ret)) {
    del_ls_after_create_ls_failed_(state, ls);
  }
  return ret;
}

int ObLSService::get_ls(ObLS *&ls)
{
  int ret = OB_SUCCESS;
  ls = nullptr;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(ls_)) {
    ret = OB_LS_NOT_EXIST;
  } else {
    ls = ls_;
  }

  return ret;
}

bool ObLSService::get_rust_read_retention_floor(int64_t &version)
{
  ObLS *ls = nullptr;
  if (OB_SUCCESS != get_ls(ls)) {
    return false;
  }
  TransactionEngineLease lease;
  const int64_t deadline = ObTimeUtility::current_time() + 1000;
  version = 0;
  if (OB_SUCCESS == lease_transaction_engine(lease, deadline)) {
    const uint64_t floor = lease.get()->oldest_readable_version();
    if (floor <= INT64_MAX) {
      version = static_cast<int64_t>(floor);
    }
  }
  return true;
}

template <typename Visit>
int ObLSService::with_transaction_runtime_(const int64_t deadline_us, Visit visit)
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  ObMutexGuardWithTimeout change_guard(change_lock_, deadline_us);
  if (OB_FAIL(change_guard.get_ret())) {
  } else if (!is_running_ || is_stopped_) {
    ret = OB_NOT_RUNNING;
  } else if (OB_FAIL(get_ls(ls))) {
  } else {
    ObLSLockGuard lock_ls(ls, ls->lock_, LSLOCKALL, 0, deadline_us);
    if (!lock_ls.locked()) {
      ret = OB_TIMEOUT;
    } else if (!ls->running_state_.is_running() || !ls->rust_transaction_runtime_) {
      ret = OB_EAGAIN;
    } else {
      ret = visit(*ls, *ls->rust_transaction_runtime_);
    }
  }
  return ret;
}

int ObLSService::lease_transaction_engine(TransactionEngineLease &lease,
                                          const int64_t deadline_us)
{
  lease.reset();
  return with_transaction_runtime_(deadline_us, [&](ObLS &, RustTransactionRuntime &runtime) {
    return runtime.lease_engine(lease);
  });
}

static int transaction_replay_frontier(const bool local_append, SCN &replayed_scn)
{
  if (local_append) {
    return OB_SUCCESS;
  }
  auto *log_service = share::server_service<logservice::ObLogService>();
  return log_service == nullptr ? OB_NOT_INIT : log_service->get_max_replayed_scn(replayed_scn);
}

int ObLSService::admit_transaction_read(
    std::optional<::rust::Box<transaction::transaction_rs::SnapshotHandle>> &snapshot,
    const int64_t deadline_us, const bool include_applied_wal)
{
  snapshot.reset();
  return with_transaction_runtime_(deadline_us, [&](ObLS &ls, RustTransactionRuntime &runtime) {
    SCN replayed_scn;
    const int ret = transaction_replay_frontier(ls.is_local_append_mode_, replayed_scn);
    return ret == OB_SUCCESS ? runtime.admit_read(replayed_scn, snapshot, include_applied_wal) : ret;
  });
}

int ObLSService::refresh_bounded_transaction_read(const int64_t deadline_us)
{
  return with_transaction_runtime_(deadline_us, [&](ObLS &ls, RustTransactionRuntime &runtime) {
    SCN replayed_scn;
    const int ret = transaction_replay_frontier(ls.is_local_append_mode_, replayed_scn);
    return ret == OB_SUCCESS ? runtime.refresh_bounded_read(replayed_scn) : ret;
  });
}

int ObLSService::admit_bounded_transaction_read(
    std::optional<::rust::Box<transaction::transaction_rs::SnapshotHandle>> &snapshot,
    const int64_t max_stale_us, const int64_t deadline_us)
{
  snapshot.reset();
  const int64_t allowed_stale_us = transaction::ObWeakReadUtil::enable_monotonic_weak_read()
      ? -1 : max_stale_us;
  return with_transaction_runtime_(deadline_us, [&](ObLS &ls, RustTransactionRuntime &runtime) {
    SCN replayed_scn;
    const int ret = transaction_replay_frontier(ls.is_local_append_mode_, replayed_scn);
    return ret == OB_SUCCESS ? runtime.admit_bounded_read(replayed_scn, allowed_stale_us, snapshot) : ret;
  });
}

int ObLSService::lookup_transaction_outcome(const uint64_t transaction_id,
    transaction::transaction_rs::TransactionResult &outcome, const int64_t deadline_us)
{
  if (transaction_id == 0) {
    return OB_INVALID_ARGUMENT;
  }
  return with_transaction_runtime_(deadline_us, [&](ObLS &, RustTransactionRuntime &runtime) {
    return runtime.lookup_outcome(transaction_id, outcome);
  });
}

int ObLSService::get_transaction_snapshot_version(SCN &version)
{
  int ret = OB_SUCCESS;
  std::optional<::rust::Box<transaction::transaction_rs::SnapshotHandle>> view;
  if (OB_FAIL(admit_transaction_read(view, ObTimeUtility::current_time() + 100000))) {
  } else if ((*view)->version() >= OB_MAX_SCN_TS_NS) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ret = version.convert_for_tx(static_cast<int64_t>((*view)->version()));
  }
  return ret;
}

int ObLSService::get_weak_read_snapshot_version(const int64_t max_stale_us, SCN &version)
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  if (OB_FAIL(get_ls(ls))) {
  } else {
    version = ls->get_ls_wrs_handler()->get_ls_weak_read_ts();
    if (!version.is_valid_and_not_min()) {
      ret = transaction::ObWeakReadUtil::generate_min_weak_read_version(version);
    }
  }
  if (OB_SUCC(ret) && max_stale_us >= 0
      && !transaction::ObWeakReadUtil::enable_monotonic_weak_read()) {
    SCN gts;
    SCN staleness_boundary;
    if (OB_FAIL(OB_TS_MGR.get_gts(gts))) {
    } else {
      const int64_t now = std::max(ObTimeUtility::current_time(), gts.convert_to_ts());
      staleness_boundary.convert_from_ts(now - max_stale_us);
      version = SCN::max(version, staleness_boundary);
    }
  }
  return ret;
}

namespace
{
int check_rust_transaction_drain(const transaction::transaction_rs::Code code)
{
  using transaction::transaction_rs::Code;
  switch (code) {
    case Code::Ok: return OB_SUCCESS;
    case Code::ApplyPending: return OB_EAGAIN;
    case Code::Fenced:
    case Code::AdmissionClosed:
    case Code::LocalAppendDisabled: return OB_NOT_MASTER;
    case Code::WalError: return OB_IO_ERROR;
    default: return OB_ERR_UNEXPECTED;
  }
}
}

int ObLSService::fence_local_transactions(const int64_t deadline_us)
{
  int ret = OB_SUCCESS;
  TransactionEngineLease lease;
  if (OB_FAIL(lease_transaction_engine(lease, deadline_us))) {
    LOG_WARN("failed to lease local transaction engine while fencing transactions", K(ret));
  } else {
    ret = check_rust_transaction_drain(lease.get()->close_admission());
  }
  while (OB_SUCC(ret)) {
    if (OB_FAIL(check_rust_transaction_drain(lease.get()->check_transactions_drained()))) {
      if (OB_EAGAIN == ret && ObTimeUtility::current_time() < deadline_us) {
        ret = OB_SUCCESS;
        ob_usleep(1000);
      } else if (OB_EAGAIN == ret) {
        ret = OB_TIMEOUT;
        LOG_WARN("timed out draining local transactions", K(ret), K(deadline_us));
      } else {
        LOG_WARN("failed to check local transaction drain", K(ret));
      }
    } else {
      break;
    }
  }
  return ret;
}

int ObLSService::fence_local_append(const int64_t deadline_us)
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  if (OB_FAIL(get_ls(ls))) {
    LOG_WARN("failed to get local log stream while fencing append", K(ret));
  } else if (OB_ISNULL(ls)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObLSLockGuard lock_ls(ls, ls->lock_, 0, LSLOCKALL, deadline_us);
    if (!lock_ls.locked()) {
      ret = OB_TIMEOUT;
    } else if (OB_FAIL(ls->fence_local_append_(deadline_us))) {
      LOG_WARN("failed to fence local append", K(ret));
    }
  }
  return ret;
}

int ObLSService::prepare_local_append(const int64_t deadline_us)
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  if (OB_FAIL(get_ls(ls))) {
    LOG_WARN("failed to get local log stream", K(ret));
  } else if (OB_ISNULL(ls)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObLSLockGuard lock_ls(ls, ls->lock_, 0, LSLOCKALL, deadline_us);
    if (!lock_ls.locked()) {
      ret = OB_TIMEOUT;
    } else if (OB_FAIL(ls->prepare_local_append_(deadline_us))) {
      LOG_WARN("failed to prepare local append", K(ret));
    }
  }
  return ret;
}

int ObLSService::activate_local_append()
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  if (OB_FAIL(get_ls(ls))) {
    LOG_WARN("failed to get local log stream", K(ret));
  } else if (OB_ISNULL(ls)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObLSLockGuard lock_ls(ls);
    if (OB_FAIL(ls->activate_local_append_())) {
      LOG_WARN("failed to activate local append", K(ret));
    }
  }
  return ret;
}

int ObLSService::stop_and_remove_ls_(ObLS *ls, const bool remove_from_disk)
{
  int ret = OB_SUCCESS;
  int64_t process_point = 0; // for test
  if (OB_ISNULL(ls)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_BREAK_FAIL(ls->offline())) {
  } else if (OB_BREAK_FAIL(ls->stop())) {
  } else if (FALSE_IT(ls->wait())) {
  } else {
    {
      ObLSLockGuard lock_ls(ls);
      if (remove_from_disk && OB_BREAK_FAIL(ls->set_remove_state())) {
      } else {
        remove_ls_(ls, remove_from_disk);
      }
    }
  }
  return ret;
}

void ObLSService::remove_ls_(ObLS *ls, const bool remove_from_disk)
{
  int ret = OB_SUCCESS;
  static const int64_t SLEEP_TS = 100_ms;
  int64_t retry_cnt = 0;
  int64_t success_step = 0;

  do {
    // Remove tablets before removing the LS from disk so no tablet update can
    // race with the teardown.
    ret = OB_SUCCESS;
    if (success_step < 1) {
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(ls->prepare_for_safe_destroy())) {
      } else {
        success_step = 1;
      }
    }
    if (success_step < 2 && OB_SUCC(ret)) {
      success_step = 2;
    }
    if (success_step < 3 && OB_SUCC(ret)) {
      if (remove_from_disk && OB_FAIL(ls->remove_ls())) {
        LOG_WARN("remove ls from disk failed", K(ret), K(remove_from_disk));
      } else {
        success_step = 3;
      }
    }
    if (OB_FAIL(ret)) {
      retry_cnt++;
      ob_usleep(SLEEP_TS);
      if (retry_cnt % 100 == 0) {
        LOG_ERROR("remove_ls_ cost too much time", K(ret), KP(ls), K(success_step));
      }
    }
  } while (OB_FAIL(ret));
}

int ObLSService::create_ls_(const ObCreateLSCommonArg &arg)
{
  int ret = OB_SUCCESS;
  int64_t abs_timeout_ts = INT64_MAX;
  ObLSCreateState state = ObLSCreateState::CREATE_STATE_INIT;
  ObLS *ls = NULL;
  int64_t process_point = 0;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!STORAGE_META_SERVICE.is_started())) {
    ret = OB_NOT_RUNNING;
    LOG_WARN("ls service does not service before local metadata recovery finishes", K(ret));
  } else if (OB_BREAK_FAIL(ObShareUtil::get_abs_timeout(DEFAULT_LOCK_TIMEOUT /* default timeout */,
                                                  abs_timeout_ts))) {
  } else {
    ObMutexGuardWithTimeout change_guard(change_lock_, abs_timeout_ts);
    if (OB_UNLIKELY(!is_running_)) {
      ret = OB_NOT_RUNNING;
    } else if (OB_BREAK_FAIL(change_guard.get_ret())) {
      ret = OB_EAGAIN;
    } else if (OB_NOT_NULL(ls_)) {
      ret = OB_INIT_TWICE;
      LOG_WARN("the local log stream already exists", K(ret));
    } else if (OB_BREAK_FAIL(inner_create_ls_(arg.restore_status_,
                                              arg.create_scn_,
                                              arg.wal_base_info_.curr_lsn_,
                                              ls))) {
    } else {
      state = ObLSCreateState::CREATE_STATE_LS_ALLOCATED;
      ObLSLockGuard lock_ls(ls);
      const ObLSMeta &ls_meta = ls->get_ls_meta();
      if (OB_BREAK_FAIL(publish_ls_(ls))) {
        LOG_WARN("publish log stream failed", K(ret), K(ls_meta));
      } else if (FALSE_IT(state = ObLSCreateState::CREATE_STATE_PUBLISHED)) {
      } else if (OB_BREAK_FAIL(ls->create_ls(arg.wal_base_info_))) {
        LOG_WARN("enable ls wal failed", K(ret), K(ls_meta));
      } else if (FALSE_IT(state = ObLSCreateState::CREATE_STATE_WAL_ENABLED)) {
      } else if (OB_BREAK_FAIL(ls->finish_create_ls())) {
      } else if (FALSE_IT(state = ObLSCreateState::CREATE_STATE_FINISH)) {
      } else if (OB_BREAK_FAIL(post_create_ls_(arg.server_role_.is_restore(), ls))) {
      }
    }
    if (OB_BREAK_FAIL(ret)) {
      del_ls_after_create_ls_failed_(state, ls);
    }
  }
  return ret;
}

void ObLSService::del_ls_after_create_ls_failed_(ObLSCreateState& in_ls_create_state, ObLS *ls)
{
  int ret = OB_SUCCESS;
  int tmp_ret = OB_SUCCESS;
  bool need_retry = false;
  const bool remove_from_disk = true;
  ObLSCreateState ls_create_state = in_ls_create_state;
  if (OB_NOT_NULL(ls)) {
    do {
      need_retry = false;
      tmp_ret = OB_SUCCESS;
      if (ls_create_state >= ObLSCreateState::CREATE_STATE_FINISH) {
        if (OB_TMP_FAIL(stop_and_remove_ls_(ls, remove_from_disk))) {
          need_retry = true;
          LOG_WARN("safe remove ls failed", K(tmp_ret));
        } else {
          free_ls_(ls);
          ls_create_state = ObLSCreateState::CREATE_STATE_INIT;
        }
      } else {
        if (ls_create_state >= ObLSCreateState::CREATE_STATE_WAL_ENABLED) {
          if (OB_TMP_FAIL(ls->remove_ls())) {
            need_retry = true;
            LOG_WARN("ls inner remove failed", K(tmp_ret));
          } else {
            ls_create_state = ObLSCreateState::CREATE_STATE_PUBLISHED;
          }
        }
        if (OB_TMP_FAIL(tmp_ret)) {
        } else if (ls_create_state >= ObLSCreateState::CREATE_STATE_PUBLISHED) {
          ls_ = nullptr;
          ls_create_state = ObLSCreateState::CREATE_STATE_LS_ALLOCATED;
        }
        if (OB_TMP_FAIL(tmp_ret)) {
        } else if (ls_create_state >= ObLSCreateState::CREATE_STATE_LS_ALLOCATED) {
          if (OB_TMP_FAIL(ls->prepare_for_safe_destroy())) {
            need_retry = true;
            LOG_WARN("prepare failed ls for destroy failed", K(tmp_ret), KPC(ls));
          } else {
            free_ls_(ls);
            ls_create_state = ObLSCreateState::CREATE_STATE_INIT;
          }
        }
      }
    } while (need_retry);
  }
  in_ls_create_state = ls_create_state;
}

} // storage
} // oceanbase


// Storage allocator throttling needs the LS runtime and therefore lives with
// the storage composition that supplies those services.
namespace oceanbase
{
namespace share
{

template <typename Allocator>
static void finish_tx_share_throttle(TxShareThrottleTool *throttle_tool_,
                                     bool for_replay,
                                     int64_t abs_expire_time,
                                     int64_t &(*throttled_alloc)())
{
  int ret = OB_SUCCESS;
  storage::ObLS *ls = nullptr;
  ObThrottleInfoGuard share_ti_guard;
  ObThrottleInfoGuard module_ti_guard;

  if (OB_ISNULL(throttle_tool_)) {
    MDS_LOG_RET(ERROR, OB_ERR_UNEXPECTED, "throttle tool is unexpected nullptr", KP(throttle_tool_));
  } else if (throttle_tool_->is_throttling<Allocator>(share_ti_guard, module_ti_guard)) {
    if (OB_FAIL(server_service<storage::ObLSService>()->get_ls(ls))) {
    } else {
      (void)TxShareMemThrottleUtil::do_throttle<Allocator>(
          for_replay, abs_expire_time, throttled_alloc(),
          server_service<storage::ObMemstoreFreezer>()->exist_ls_throttle_is_skipping(),
          ls->is_offline(), *throttle_tool_, share_ti_guard, module_ti_guard);
    }

    if (throttle_tool_->still_throttling<Allocator>(share_ti_guard, module_ti_guard)) {
      (void)throttle_tool_->skip_throttle<Allocator>(throttled_alloc(), share_ti_guard, module_ti_guard);
      if (module_ti_guard.is_valid()) {
        module_ti_guard.throttle_info()->reset();
      }
    }
    throttled_alloc() = 0;
  }
}

ObMdsThrottleGuard::~ObMdsThrottleGuard()
{
  finish_tx_share_throttle<ObMdsAllocator>(throttle_tool_, for_replay_, abs_expire_time_, mds_throttled_alloc);
}

} // namespace share
} // namespace oceanbase

// from share::ObShareUtil demoted  storage free function(A-set member-split cleanup)
namespace oceanbase
{
namespace storage
{
using namespace oceanbase::share;
int get_sys_ls_readable_scn(SCN &readable_scn)
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  if (OB_FAIL(::oceanbase::share::server_service<::oceanbase::storage::ObLSService>()->get_ls(ls))) {
  } else if (OB_FAIL(ls->get_max_decided_scn(readable_scn))) {
  }
  return ret;
}
}  // namespace storage
}  // namespace oceanbase
