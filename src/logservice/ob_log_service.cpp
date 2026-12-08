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
#include "lib/file/path_operations.h"
#include "ob_log_service.h"
#include "logservice/wal_handle_guard.h"
#include "logservice/replayservice/ob_log_replay_service.h"
#include "lib/ob_running_mode.h"
#include "share/ob_share_util.h"
#include "share/rc/ob_server_runtime.h"

namespace oceanbase
{
using namespace share;
using namespace common;
using namespace wal;

namespace logservice
{
using namespace oceanbase::share;
using namespace oceanbase::common;

ObLogService::ObLogService() :
  is_inited_(false),
  enable_shared_storage_(false),
  self_(),
  wal_env_(NULL),
  apply_service_(),
  replay_lock_(),
  replay_status_lock_(),
  replay_phase_(ReplayPhase::Disabled),
  replay_service_(nullptr),
  replay_thread_quota_(1),
  log_storage_(NULL),
  update_wal_opts_lock_()
{}

ObLogService::~ObLogService()
{
  destroy();
}

int ObLogService::server_module_init(
    ObLogService *&logservice,
    const int64_t wal_disk_soft_target,
    const char *runtime_clog_dir,
    const char *clog_dir,
    const common::ObAddr &self,
    ObILogStorage *log_storage,
    const bool is_shared_storage_mode,
    const int64_t replay_thread_quota)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(logservice) || OB_ISNULL(runtime_clog_dir) ||
      OB_ISNULL(clog_dir) || OB_ISNULL(log_storage) || OB_UNLIKELY(!self.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
    CLOG_LOG(WARN, "invalid log service composition", K(ret), KP(logservice),
        KP(runtime_clog_dir), KP(clog_dir), KP(log_storage), K(self));
  } else if (OB_FAIL(logservice->init(wal_disk_soft_target, runtime_clog_dir,
                                      self,
                                      log_storage,
                                      is_shared_storage_mode,
                                      replay_thread_quota))) {
  } else if (OB_FAIL(path_operations::fsync_dir(clog_dir))) {
  } else {
    CLOG_LOG(INFO, "ObLogService server_module_init success");
  }
  return ret;
}

void ObLogService::server_module_destroy(ObLogService* &logservice)
{
  common::ob_delete(logservice);
  logservice = nullptr;
}

int ObLogService::start()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(wal_env_->start())) {
  } else if (OB_FAIL(apply_service_.start())) {
  } else {
    FLOG_INFO("ObLogService is started");
  }
  return ret;
}

void ObLogService::stop()
{
  CLOG_LOG(INFO, "begin to stop ObLogService");
  (void)apply_service_.stop();
  {
    lib::ObMutexGuard guard(replay_lock_);
    if (nullptr != replay_service_) {
      replay_service_->stop();
    }
  }
  FLOG_INFO("ObLogService is stopped");
}

void ObLogService::wait()
{
  apply_service_.wait();
  {
    lib::ObMutexGuard guard(replay_lock_);
    if (nullptr != replay_service_) {
      replay_service_->wait();
    }
  }
}

void ObLogService::destroy()
{
  is_inited_ = false;
  self_.reset();
  (void)disable_replay();
  apply_service_.destroy();
  log_storage_ = NULL;
  if (NULL != wal_env_) {
    Env::destroy_wal_env(wal_env_);
    wal_env_ = NULL;
  }
  FLOG_INFO("ObLogService is destroyed");
}

int ObLogService::enable_replay(const LSN &lsn, const SCN &scn)
{
  lib::ObMutexGuard guard(replay_lock_);
  int ret = OB_SUCCESS;
  std::optional<::rust::Box<wal_rs::ReplayHandle>> runtime;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (!lsn.is_valid() || !scn.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (nullptr != replay_service_) {
    ret = OB_STATE_NOT_MATCH;
  } else if (OB_FAIL(wal_env_->start_replay(
                 {lsn.val_, scn.get_val_for_logservice()}, SCN::max_scn().get_val_for_logservice(),
                 128UL << 20, 4096, runtime))) {
  } else {
    const int64_t threads = std::clamp<int64_t>(
        std::max<int64_t>(1, replay_thread_quota_) * share::server_cpu_count(), 1, REPLAY_TASK_QUEUE_SIZE);
    auto *executor = OB_NEW(ReplayExecutor, "ReplaySrv", std::move(*runtime), *log_storage_, threads);
    if (OB_ISNULL(executor)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      {
        // Redo handlers may query replay progress from the moment they start.
        ObLockGuard<ObSpinLock> lock(replay_status_lock_);
        replay_service_ = std::shared_ptr<ReplayExecutor>(executor, [](ReplayExecutor *ptr) {
          OB_DELETE(ReplayExecutor, "ReplaySrv", ptr);
        });
        replay_phase_ = ReplayPhase::Active;
      }
      if (OB_FAIL(executor->start())) {
        destroy_replay_();
      }
    }
  }
  return ret;
}

int ObLogService::disable_replay()
{
  lib::ObMutexGuard guard(replay_lock_);
  destroy_replay_();
  return OB_SUCCESS;
}

void ObLogService::destroy_replay_()
{
  auto executor = replay_executor_();
  if (executor) {
    executor->stop();
    executor->wait();
  }
  ObLockGuard<ObSpinLock> lock(replay_status_lock_);
  replay_service_.reset();
  replay_phase_ = ReplayPhase::Disabled;
}

int ObLogService::finish_replay(const LSN &target, const int64_t deadline_us)
{
  auto executor = replay_executor_();
  int ret = OB_SUCCESS;
  if (!target.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!executor) {
    ret = OB_STATE_NOT_MATCH;
  } else if (OB_FAIL(executor->wait_through(target, deadline_us))) {
  } else {
    lib::ObMutexGuard guard(replay_lock_);
    SCN recovered_scn;
    if (executor != replay_service_) {
      ret = OB_STATE_NOT_MATCH;
    } else if (OB_FAIL(executor->seal_through(target))) {
    } else if (OB_FAIL(recovered_scn.convert_for_logservice(executor->progress().max_applied_scn))) {
    } else if (OB_FAIL(apply_service_.start_local_append(recovered_scn))) {
    } else {
      ObLockGuard<ObSpinLock> lock(replay_status_lock_);
      replay_service_.reset();
      replay_phase_ = ReplayPhase::HandedOff;
      CLOG_LOG(INFO, "replay executor released", K(recovered_scn), K(target));
    }
  }
  return ret;
}

std::shared_ptr<ReplayExecutor> ObLogService::replay_executor_() const
{
  ObLockGuard<ObSpinLock> lock(replay_status_lock_);
  return replay_service_;
}

bool ObLogService::is_replay_enabled() const
{
  ObLockGuard<ObSpinLock> lock(replay_status_lock_);
  return ReplayPhase::Disabled != replay_phase_;
}

bool ObLogService::is_replay_handoff_complete() const
{
  ObLockGuard<ObSpinLock> lock(replay_status_lock_);
  return ReplayPhase::HandedOff == replay_phase_;
}

int ObLogService::get_max_replayed_scn(SCN &scn)
{
  auto executor = replay_executor_();
  return executor ? scn.convert_for_logservice(executor->progress().max_applied_scn)
                  : OB_STATE_NOT_MATCH;
}

int ObLogService::get_min_unreplayed_scn(SCN &scn)
{
  auto executor = replay_executor_();
  return executor ? scn.convert_for_logservice(executor->progress().next_unapplied.scn)
                  : OB_STATE_NOT_MATCH;
}

int ObLogService::get_max_decided_scn(SCN &scn)
{
  SCN replayed_scn;
  SCN applied_scn;
  int ret = get_max_replayed_scn(replayed_scn);
  // Apply publishes its watermark before the Replay handle is detached.
  if (OB_SUCCESS == ret || OB_STATE_NOT_MATCH == ret) {
    const int apply_ret = apply_service_.get_max_applied_scn(applied_scn);
    if (OB_SUCCESS != apply_ret) {
      ret = apply_ret;
    } else if (OB_SUCCESS == ret || applied_scn.is_valid()) {
      ret = OB_SUCCESS;
      scn = std::max(SCN::min_scn(), std::max(replayed_scn, applied_scn));
    }
  }
  return ret;
}

int ObLogService::block_submit_replay()
{
  lib::ObMutexGuard guard(replay_lock_);
  if (replay_service_) {
    replay_service_->set_paused(true);
  }
  return OB_SUCCESS;
}

int ObLogService::unblock_submit_replay()
{
  lib::ObMutexGuard guard(replay_lock_);
  if (replay_service_) {
    replay_service_->set_paused(false);
  }
  return OB_SUCCESS;
}

int check_and_prepare_dir(const char *dir)
{
  bool is_exist = false;
  int ret = OB_SUCCESS;
  if (OB_FAIL(common::path_operations::is_exists(dir, is_exist))) {
  } else if (is_exist == true) {
    CLOG_LOG(INFO, "director exist", K(ret), K(dir));
  } else if (OB_FAIL(common::path_operations::create_directory(dir))) {
  } else {
    CLOG_LOG(INFO, "check_and_prepare_dir success", K(ret), K(dir));
  }
  return ret;
}

int ObLogService::init(const int64_t wal_disk_soft_target,
                       const char *base_dir,
                       const common::ObAddr &self,
                       ObILogStorage *log_storage,
                       const bool is_shared_storage_mode,
                       const int64_t replay_thread_quota)
{
  int ret = OB_SUCCESS;

  
  if (OB_FAIL(check_and_prepare_dir(base_dir))) {
  } else if (is_inited_) {
    ret = OB_INIT_TWICE;
    CLOG_LOG(WARN, "ObLogService init twice", K(ret));
  } else if (wal_disk_soft_target < 0 || OB_ISNULL(base_dir) || OB_UNLIKELY(!self.is_valid())
      || OB_ISNULL(log_storage)) {
    ret = OB_INVALID_ARGUMENT;
    CLOG_LOG(WARN, "invalid arguments", K(ret), K(wal_disk_soft_target), KP(base_dir), K(self),
             KP(log_storage));
  } else if (OB_FAIL(Env::create_wal_env(wal_disk_soft_target, base_dir, wal_env_))) {
  } else if (OB_ISNULL(wal_env_)) {
    ret = OB_ERR_UNEXPECTED;
    CLOG_LOG(ERROR, "wal_env_ is NULL", K(ret));
  } else if (OB_FAIL(apply_service_.init(wal_env_, log_storage))) {
  } else {
    replay_thread_quota_ = replay_thread_quota;
    log_storage_ = log_storage;
    enable_shared_storage_ = is_shared_storage_mode;
    self_ = self;
    is_inited_ = true;
    FLOG_INFO("ObLogService init success", K(ret), K(base_dir), K(self),
        KP(log_storage), K(enable_shared_storage_));
  }

  if (OB_FAIL(ret) && OB_INIT_TWICE != ret) {
    destroy();
  }
  return ret;
}

int ObLogService::create_ls(const wal::BaseInfo &wal_base_info,
                            ObLogHandler &log_handler)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
    CLOG_LOG(WARN, "log_service is not inited", K(ret));
  } else if (!wal_base_info.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
    CLOG_LOG(WARN, "invalid wal base info", K(ret), K(wal_base_info));
  } else if (OB_FAIL(create_ls_(wal_base_info, log_handler))) {
  } else {
    FLOG_INFO("ObLogService create_ls success", K(ret), K(wal_base_info), K(log_handler));
  }
  return ret;
}

int ObLogService::remove_ls(ObLogHandler &log_handler)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
    CLOG_LOG(WARN, "log_service is not inited", K(ret));
  } else if (OB_FAIL(apply_service_.remove_status())) {
  } else if (OB_FAIL(disable_replay())) {
  } else {
    // NB: can not execute destroy, otherwise, each interface in log_handler or restore_handler
    // may return OB_NOT_INIT.
    // TODO by runlin: create_ls don't init ObLogHandler and ObLogRestoreHandler.
    //
    // In normal case(for gc), stop has been executed, this stop has no effect.
    // In abnormal case(create ls failed, need remove ls directlly), there is no possibility for dead lock.
    log_handler.stop();
    if (OB_FAIL(wal_env_->remove())) {
    } else {
      FLOG_INFO("ObLogService remove_ls success", K(ret));
    }
  }

  return ret;
}

int ObLogService::check_wal_exist(bool &exist) const
{
  int ret = OB_SUCCESS;
  Handle handle;
  exist = true;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
    CLOG_LOG(WARN, "ObLogService is not inited", K(ret));
  } else if (OB_FAIL(wal_env_->open(handle))) {
    if (OB_ENTRY_NOT_EXIST == ret ) {
      ret = OB_SUCCESS;
      exist = false;
    } else {
      CLOG_LOG(WARN, "open wal failed", K(ret));
    }
  }

  if (true == handle.is_valid()) {
    wal_env_->close(handle);
  }
  return ret;
}

int ObLogService::add_ls(ObLogHandler &log_handler)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
    CLOG_LOG(WARN, "log_service is not inited", K(ret));
  } else if (OB_FAIL(apply_service_.create_status())) {
  } else if (OB_FAIL(log_handler.init(self_, &apply_service_, this, wal_env_))) {
  } else {
    FLOG_INFO("add_ls success", K(ret), KP(this));
  }

  return ret;
}

int ObLogService::open_wal(wal::HandleGuard &wal_handle_guard)
{
  int ret = OB_SUCCESS;
  wal::Handle wal_handle;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
    CLOG_LOG(WARN, "log_service is not inited", K(ret));
  } else if (OB_FAIL(wal_env_->open(wal_handle))) {
  } else if (FALSE_IT(wal_handle_guard.set(wal_handle, wal_env_))) {
  } else {
  }

  if (OB_FAIL(ret)) {
    if (true == wal_handle.is_valid()) {
      wal_env_->close(wal_handle);
    }
  }

  return ret;
}

int ObLogService::update_replayable_point(const SCN &replayable_point)
{
  lib::ObMutexGuard guard(replay_lock_);
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
    CLOG_LOG(WARN, "log_service is not inited", K(ret));
  } else if (nullptr != replay_service_) {
    ret = replay_service_->raise_limit(replayable_point);
  } else {
    ret = OB_STATE_NOT_MATCH;
  }
  return ret;
}

int ObLogService::get_wal_disk_usage(int64_t &used_size_byte, int64_t &total_size_byte)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else {
    ret = wal_env_->get_disk_usage(used_size_byte, total_size_byte);
  }
  return ret;
}

//log_disk_usage_limit_size cannot be proactively detected, it can only be passed in when triggered by the upper layer
int ObLogService::update_log_disk_usage_limit_size(const int64_t log_disk_usage_limit_size)
{
  int ret = OB_SUCCESS;
  ObSpinLockGuard guard(update_wal_opts_lock_);
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(wal_env_->update_disk_soft_target(log_disk_usage_limit_size))) {
  } else {
    CLOG_LOG(INFO, "update_log_disk_usage_limit_size success", K(log_disk_usage_limit_size));
  }
  return ret;
}

int ObLogService::get_wal_disk_soft_target(int64_t &disk_soft_target)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else {
    ret = wal_env_->get_disk_soft_target(disk_soft_target);
  }
  return ret;
}

int ObLogService::stat_wal(Stat &wal_stat)
{
  int ret = OB_SUCCESS;
  HandleGuard guard;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(open_wal(guard))) {
  } else if (OB_FAIL(guard.get_wal_handle()->stat(wal_stat))) {
  }
  return ret;
}

int ObLogService::stat_apply(LSApplyStat &apply_stat)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else {
    ret = apply_service_.stat(apply_stat);
  }
  return ret;
}

int ObLogService::stat_replay(LSReplayStat &replay_stat)
{
  int ret = OB_SUCCESS;
  auto executor = replay_executor_();
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (!executor) {
    ret = OB_ITER_END;
  } else {
    const auto progress = executor->progress();
    replay_stat.enabled_ = true;
    replay_stat.pending_cnt_ = progress.pending_records;
    replay_stat.unsubmitted_lsn_ = LSN(progress.next_unsubmitted.lsn);
    wal::HandleGuard handle;
    if (OB_FAIL(replay_stat.unsubmitted_scn_.convert_for_logservice(progress.next_unsubmitted.scn))) {
    } else if (OB_FAIL(open_wal(handle))) {
    } else {
      ret = handle.get_wal_handle()->get_end_lsn(replay_stat.end_lsn_);
    }
  }
  return ret;
}

int ObLogService::create_ls_(const wal::BaseInfo &wal_base_info,
                             ObLogHandler &log_handler)
{
  int ret = OB_SUCCESS;
  Handle wal_handle;
  bool wal_exist = true;
  if (false == wal_base_info.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
    CLOG_LOG(WARN, "invalid argument", K(ret), K(wal_base_info));
  } else if (OB_FAIL(check_wal_exist(wal_exist))) {
  } else if (wal_exist) {
    ret = OB_ENTRY_EXIST;
    CLOG_LOG(WARN, "wal has eixst", K(ret), K(wal_base_info));
  } else {
    if (OB_FAIL(wal_env_->create(wal_base_info, wal_handle))) {
    } else if (OB_FAIL(apply_service_.create_status())) {
    } else if (OB_FAIL(log_handler.init(self_, &apply_service_, this, wal_env_))) {
    } else {
      CLOG_LOG(INFO, "ObLogService create_ls success", K(ret), K(log_handler));
    }
    if (wal_handle.is_valid() && nullptr != wal_env_) {
      wal_env_->close(wal_handle);
    }
    if (OB_FAIL(ret)) {
      CLOG_LOG(ERROR, "create_ls failed!!!", KR(ret));
      disable_replay();
      apply_service_.remove_status();
      log_handler.destroy();
      wal_env_->close(wal_handle);
      wal_env_->remove();
    }
  }
  return ret;
}


int ObLogService::check_need_do_checkpoint(bool &need_do_checkpoint)
{
  int ret = OB_SUCCESS;
  need_do_checkpoint = false;
  int64_t total_size = 0;
  int64_t used_size = 0;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
    CLOG_LOG(WARN, "log_service is not inited", K(ret));
  } else if (OB_FAIL(wal_env_->get_disk_usage(used_size, total_size))) {
  } else {
    int64_t unrecyclable_log_disk_size = 0;
    const int64_t CHECKPOINT_PERCENTAGE = enable_shared_storage_ ? 60 : 30;
    if (OB_FAIL(get_unrecyclable_log_disk_size(unrecyclable_log_disk_size))) {
    } else {
      need_do_checkpoint = (unrecyclable_log_disk_size * 100 >= total_size * CHECKPOINT_PERCENTAGE);
    }
  }
  return ret;
}

int ObLogService::get_unrecyclable_log_disk_size(int64_t &unrecyclable_log_disk_size)
{
  int ret = OB_SUCCESS;
  unrecyclable_log_disk_size = 0;
  if (OB_ISNULL(log_storage_)) {
    ret = OB_ERR_UNEXPECTED;
    CLOG_LOG(WARN, "log storage is null", K(ret));
  } else if (OB_FAIL(log_storage_->get_unrecyclable_log_disk_size(
      unrecyclable_log_disk_size))) {
  }
  return ret;
}

}//end of namespace logservice
}//end of namespace oceanbase
