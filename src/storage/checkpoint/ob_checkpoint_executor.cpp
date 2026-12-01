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

#include "ob_checkpoint_executor.h"
#include "storage/ls/ob_ls.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/tx_storage/ob_checkpoint_service.h"
#include "logservice/ob_log_service.h"
#include "share/ob_structured_event_logger.h"

namespace oceanbase
{
using namespace share;
using namespace logservice;
using namespace wal;
namespace storage
{
namespace checkpoint
{

inline
void get_min_rec_scn_common_checkpoint_type_by_index_(int index,
                                                      char *common_checkpoint_type)
{
  int ret = OB_SUCCESS;
  if (index == 0) {
    strncpy(common_checkpoint_type, "ALL_EMPTY", common::MAX_CHECKPOINT_TYPE_BUF_LENGTH);
  } else if (OB_FAIL(common_checkpoint_type_to_string(ObCommonCheckpointType(index),
                                              common_checkpoint_type,
                                              common::MAX_CHECKPOINT_TYPE_BUF_LENGTH))) {
    STORAGE_LOG(WARN, "common_checkpoint_type_to_string failed", K(index), K(ret));
    strncpy(common_checkpoint_type,
            "UNKNOWN_COMMON_CHECKPOINT_TYPE",
            common::MAX_CHECKPOINT_TYPE_BUF_LENGTH);
  }
}

SCN ObCommonCheckpointSet::get_rec_scn()
{
  SCN min_rec_scn = SCN::max_scn();
  int min_rec_scn_common_checkpoint_type_index = 0;
  char common_checkpoint_type[common::MAX_CHECKPOINT_TYPE_BUF_LENGTH];
  RLockGuard guard(rwlock_);
  for (int i = 1; i < ObCommonCheckpointType::MAX_BASE_TYPE; i++) {
    if (OB_NOT_NULL(common_checkpoints_[i])) {
      SCN rec_scn = common_checkpoints_[i]->get_rec_scn();
      if (rec_scn.is_valid() && rec_scn < min_rec_scn) {
        min_rec_scn = rec_scn;
        min_rec_scn_common_checkpoint_type_index = i;
      }
    }
  }
  get_min_rec_scn_common_checkpoint_type_by_index_(min_rec_scn_common_checkpoint_type_index,
                                                   common_checkpoint_type);

  STORAGE_LOG(INFO, "[CHECKPOINT] ObCommonCheckpointSet::get_rec_scn",
            K(common_checkpoint_type),
            KPC(common_checkpoints_[min_rec_scn_common_checkpoint_type_index]),
            K(min_rec_scn));

  return min_rec_scn;
}

int ObCommonCheckpointSet::flush(SCN &recycle_scn)
{
  int ret = OB_SUCCESS;
  int tmp_ret = OB_SUCCESS;
  RLockGuard guard(rwlock_);
  for (int i = 1; i < ObCommonCheckpointType::MAX_BASE_TYPE; i++) {
    // only flush the common_checkpoint that whose clog need recycle
    if (OB_NOT_NULL(common_checkpoints_[i])
        && !common_checkpoints_[i]->is_flushing()
        && recycle_scn >= common_checkpoints_[i]->get_rec_scn()) {
      STORAGE_LOG(INFO,
                "common_checkpoints flush",
                K(i),
                K(common_checkpoints_[i]));
      if (OB_SUCCESS != (tmp_ret = common_checkpoints_[i]->flush(recycle_scn))) {
      }
    }
  }
  return ret;
}

int ObCommonCheckpointSet::flush_ls_inner_tablet(const ObTabletID &tablet_id)
{
  int ret = OB_SUCCESS;
  if (!tablet_id.is_ls_inner_tablet()) {
    STORAGE_LOG(INFO, "not a ls inner tablet", KR(ret), K(tablet_id));
  } else {
    for (int i = 1; i < ObCommonCheckpointType::MAX_BASE_TYPE; i++) {
      if (OB_NOT_NULL(common_checkpoints_[i]) && common_checkpoints_[i]->get_tablet_id() == tablet_id &&
          OB_FAIL(common_checkpoints_[i]->flush(SCN::max_scn(), true))) {
        STORAGE_LOG(WARN, "obCommonCheckpoint flush failed", KR(ret), KP(common_checkpoints_[i]));
        break;
      }
    }
  }
  return ret;
}

int ObCommonCheckpointSet::get_common_checkpoint_info(
    ObIArray<ObCommonCheckpointVTInfo> &common_checkpoint_array)
{
  int ret = OB_SUCCESS;
  common_checkpoint_array.reset();
  RLockGuard guard(rwlock_);
  for (int i = 1; i < ObCommonCheckpointType::MAX_BASE_TYPE; i++) {
    ObCommonCheckpoint *common_checkpoint = common_checkpoints_[i];
    if (OB_ISNULL(common_checkpoint)) {
      // ignore ret
      STORAGE_LOG(WARN, "the common_checkpoint should not be null", K(i));
    } else {
      ObCommonCheckpointVTInfo info;
      info.rec_scn = common_checkpoint->get_rec_scn(info.tablet_id);
      info.checkpoint_type = i;
      info.is_flushing = common_checkpoint->is_flushing();
      common_checkpoint_array.push_back(info);
    }
  }

  return ret;
}

int ObCommonCheckpointSet::register_common_checkpoint(const ObCommonCheckpointType &type,
                                              ObCommonCheckpoint* common_checkpoint)
{
  int ret = OB_SUCCESS;

  if (!is_valid_log_base_type(type) || NULL == common_checkpoint) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "invalid arguments", K(ret), K(type), K(common_checkpoint));
  } else {
    WLockGuard guard(rwlock_);
    if (OB_NOT_NULL(common_checkpoints_[type])) {
      STORAGE_LOG(WARN, "repeat register common_checkpoint", K(ret), K(type), K(common_checkpoint));
    } else {
      common_checkpoints_[type] = common_checkpoint;
    }
  }

  return ret;
}

int ObCommonCheckpointSet::unregister_common_checkpoint(const ObCommonCheckpointType &type,
                                                const ObCommonCheckpoint* common_checkpoint)
{
  int ret = OB_SUCCESS;

  if (!is_valid_log_base_type(type) || OB_ISNULL(common_checkpoint)) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "invalid arguments", K(ret), K(type), K(common_checkpoint));
  } else {
    WLockGuard guard(rwlock_);
    if (OB_ISNULL(common_checkpoints_[type])) {
      // ignore ret
      STORAGE_LOG(WARN, "common_checkpoint is null, no need unregister", K(type),
                  K(common_checkpoint));
    } else if (common_checkpoints_[type] != common_checkpoint) {
      ret = OB_ERR_UNEXPECTED;
      STORAGE_LOG(WARN, "common checkpoint not equal, not unregister", K(type),
                  K(common_checkpoints_[type]), K(common_checkpoint));
    } else {
      common_checkpoints_[type] = nullptr;
    }
  }

  return ret;
}

int ObCommonCheckpointSet::traversal_flush()
{
  int ret = OB_SUCCESS;
  int tmp_ret = OB_SUCCESS;
  RLockGuard guard(rwlock_);
  for (int i = 1; i < ObCommonCheckpointType::MAX_BASE_TYPE; i++) {
    if (OB_NOT_NULL(common_checkpoints_[i]) &&
        OB_SUCCESS != (tmp_ret = common_checkpoints_[i]->flush(SCN::max_scn(), false))) {
      STORAGE_LOG(WARN, "obCommonCheckpoint flush failed", K(tmp_ret), KP(common_checkpoints_[i]));
    }
  }
  return ret;
}

void ObCommonCheckpointSet::reset()
{
  common::SpinWLockGuard guard(rwlock_);
  for (auto &checkpoint : common_checkpoints_) {
    checkpoint = nullptr;
  }
}

ObCheckpointExecutor::ObCheckpointExecutor()
    : rwlock_(common::ObLatchIds::CLOG_CKPT_RWLOCK),
      update_checkpoint_enabled_(false),
      reuse_recycle_scn_times_(0),
      prev_clog_checkpoint_lsn_(),
      prev_recycle_scn_(),
      update_clog_checkpoint_times_(0),
      last_add_server_history_time_(0)
{
  reset();
}

ObCheckpointExecutor::~ObCheckpointExecutor()
{
  reset();
}

void ObCheckpointExecutor::reset()
{
  for (int i = 0; i < ObLogBaseType::MAX_LOG_BASE_TYPE; i++) {
    handlers_[i] = NULL;
  }
  ls_ = NULL;
  loghandler_ = NULL;
  reuse_recycle_scn_times_ = 0;
  prev_clog_checkpoint_lsn_.reset();
  prev_recycle_scn_.set_invalid();
  update_clog_checkpoint_times_ = 0;
  last_add_server_history_time_ = 0;
}

int ObCheckpointExecutor::register_handler(const ObLogBaseType &type,
                                           ObICheckpointSubHandler *handler)
{
  int ret = OB_SUCCESS;

  if (!is_valid_log_base_type(type) || NULL == handler) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "invalid arguments", K(ret), K(type), K(handler));
  } else {
    if (OB_NOT_NULL(handlers_[type])) {
      STORAGE_LOG(WARN, "repeat register into checkpoint_executor", K(ret), K(type), K(handler));
    } else {
      handlers_[type] = handler;
    }
  }

  return ret;
}

void ObCheckpointExecutor::unregister_handler(const ObLogBaseType &type)
{
  int ret = OB_SUCCESS;

  if (!is_valid_log_base_type(type)) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "invalid arguments", K(ret), K(type));
  } else {
    handlers_[type] = NULL;
  }
}

int ObCheckpointExecutor::init(ObLS *ls, ObILogHandler *loghandler)
{
  int ret = OB_SUCCESS;
  ls_ = ls;
  loghandler_ = loghandler;
  return ret;
}

void ObCheckpointExecutor::start()
{
  online();
}

void ObCheckpointExecutor::online()
{
  WLockGuard guard(rwlock_);
  update_checkpoint_enabled_ = true;
}

void ObCheckpointExecutor::offline()
{
  WLockGuard guard(rwlock_);
  update_checkpoint_enabled_ = false;
}

void ObCheckpointExecutor::get_min_rec_scn(int &log_type, SCN &min_rec_scn) const
{
  const bool rust_transactions = ls_ != nullptr
      && ls_->get_ls_meta().get_transaction_format() == TransactionFormat::RUST_V1;
  if (rust_transactions) {
    const SCN transaction_scn = ls_->rust_transaction_checkpoint_scn();
    if (transaction_scn < min_rec_scn) {
      min_rec_scn = transaction_scn;
      log_type = RUST_TRANS_SERVICE_LOG_BASE_TYPE;
    }
  }
  for (int i = 1; i < ObLogBaseType::MAX_LOG_BASE_TYPE; i++) {
    if (OB_NOT_NULL(handlers_[i])) {
      SCN rec_scn = handlers_[i]->get_rec_scn();
      if (rust_transactions && !rec_scn.is_valid()) {
        rec_scn.set_min();
      }
      if ((rust_transactions || rec_scn > SCN::min_scn()) && rec_scn < min_rec_scn) {
        min_rec_scn = rec_scn;
        log_type = i;
      }
    }
  }
}

int ObCheckpointExecutor::get_physical_restore_checkpoint_scn(SCN &checkpoint_scn) const
{
  int ret = OB_SUCCESS;
  SCN max_callbacked_scn;
  ObFreezer *freezer = nullptr;
  checkpoint_scn.reset();

  RLockGuard guard(rwlock_);
  if (OB_ISNULL(ls_) || OB_ISNULL(loghandler_)
      || OB_ISNULL(freezer = ls_->get_freezer())) {
    ret = OB_ERR_UNEXPECTED;
    STORAGE_LOG(WARN, "physical restore checkpoint dependencies are null",
        K(ret), KP(ls_), KP(loghandler_), KP(freezer));
  } else if (OB_FAIL(loghandler_->get_end_scn(checkpoint_scn))) {
    STORAGE_LOG(WARN, "failed to get log end scn for physical restore", K(ret));
  } else if (OB_FAIL(freezer->get_max_consequent_callbacked_scn(max_callbacked_scn))) {
    STORAGE_LOG(WARN, "failed to get max callbacked scn for physical restore", K(ret));
  } else {
    checkpoint_scn = MIN(checkpoint_scn, max_callbacked_scn);
    for (int i = 1; i < ObLogBaseType::MAX_LOG_BASE_TYPE; ++i) {
      // ID services are constrained by the exact ObLSMeta snapshot returned with
      // this checkpoint. Other handlers restore their state from SSTables.
      if (ObLogBaseType::TIMESTAMP_LOG_BASE_TYPE == i
          || ObLogBaseType::TRANS_ID_LOG_BASE_TYPE == i
          || OB_ISNULL(handlers_[i])) {
      } else {
        const SCN rec_scn = handlers_[i]->get_rec_scn();
        if (rec_scn > SCN::min_scn() && rec_scn < checkpoint_scn) {
          checkpoint_scn = rec_scn;
        }
      }
    }
    if (!checkpoint_scn.is_valid() || checkpoint_scn.is_max()) {
      ret = OB_ERR_UNEXPECTED;
      STORAGE_LOG(WARN, "invalid physical restore checkpoint", K(ret), K(checkpoint_scn));
    }
  }
  return ret;
}

inline void get_min_rec_scn_service_type_by_index_(int index, char* service_type, const int64_t str_len)
{
  int ret = OB_SUCCESS;
  if (index == 0) {
    strncpy(service_type ,"MAX_DECIDED_SCN", str_len);
  } else if (OB_FAIL(log_base_type_to_string(ObLogBaseType(index), service_type, str_len))) {
    STORAGE_LOG(WARN, "log_base_type_to_string failed", K(ret), K(index));
    strncpy(service_type ,"UNKNOWN_SERVICE_TYPE", str_len);
  }
  if (str_len > 0) {
    service_type[str_len - 1] = '\0';
  }
}

void ObCheckpointExecutor::add_server_event_history_for_update_clog_checkpoint(
    const SCN &checkpoint_scn,
    const char *service_type)
{
  int ret = OB_SUCCESS;
  if (update_clog_checkpoint_times_ > 0) {
    int64_t cur_time = ObClockGenerator::getClock();
    if (cur_time - last_add_server_history_time_ > ADD_SERVER_HISTORY_INTERVAL) {
      last_add_server_history_time_ = cur_time;
      SERVER_EVENT_ADD("checkpoint", "update_clog_checkpoint", K(checkpoint_scn), K(service_type), K_(update_clog_checkpoint_times));
      update_clog_checkpoint_times_ = 0;
    }
  }
}

int ObCheckpointExecutor::update_clog_checkpoint()
{
  int ret = OB_SUCCESS;
  WLockGuard guard_for_update_clog_checkpoint(rwlock_for_update_clog_checkpoint_);
  RLockGuard guard(rwlock_);
  if (update_checkpoint_enabled_) {
    ObFreezer *freezer = ls_->get_freezer();
    if (OB_NOT_NULL(freezer)) {
      SCN checkpoint_scn;
      checkpoint_scn.set_max();
      if (OB_FAIL(freezer->get_max_consequent_callbacked_scn(checkpoint_scn))) {
      } else {
        // used to record which handler provide the smallest rec_scn
        int min_rec_scn_service_type_index = 0;
        const int64_t buf_len = common::MAX_SERVICE_TYPE_BUF_LENGTH;
        char service_type[buf_len];
        get_min_rec_scn(min_rec_scn_service_type_index, checkpoint_scn);
        get_min_rec_scn_service_type_by_index_(min_rec_scn_service_type_index, service_type, buf_len);

        const SCN checkpoint_scn_in_ls_meta = ls_->get_clog_checkpoint_scn();
        LSN clog_checkpoint_lsn;
        if (checkpoint_scn == checkpoint_scn_in_ls_meta) {
          STORAGE_LOG(INFO, "[CHECKPOINT] clog checkpoint no change", K(checkpoint_scn),
                      K(checkpoint_scn_in_ls_meta), K(service_type));
        } else if (checkpoint_scn < checkpoint_scn_in_ls_meta) {
          if (min_rec_scn_service_type_index == 0) {
            STORAGE_LOG(INFO, "[CHECKPOINT] expexted when no log callbacked or replayed",
                        K(checkpoint_scn), K(checkpoint_scn_in_ls_meta));
          } else {
            STORAGE_LOG(ERROR, "[CHECKPOINT] can not advance clog checkpoint", K(checkpoint_scn),
                        K(checkpoint_scn_in_ls_meta), K(service_type));
          }
        } else if (OB_FAIL(loghandler_->locate_by_scn_coarsely(checkpoint_scn, clog_checkpoint_lsn))) {
          if (OB_NOT_INIT == ret) {
            STORAGE_LOG(WARN, "wal has been disabled", K(ret), K(checkpoint_scn));
            ret = OB_SUCCESS;
          } else if (OB_NEED_RETRY == ret || OB_ENTRY_NOT_EXIST == ret) {
            STORAGE_LOG(WARN, "locate_by_scn_coarsely need retry", K(checkpoint_scn));
            ret = OB_SUCCESS;
          } else {
            STORAGE_LOG(ERROR, "locate lsn by logts failed", K(ret),
                        K(checkpoint_scn), K(checkpoint_scn_in_ls_meta));
          }
        } else if (OB_FAIL(ls_->set_clog_checkpoint(clog_checkpoint_lsn, checkpoint_scn, true/*persist_change*/))) {
        } else {
          update_clog_checkpoint_times_++;
          FLOG_INFO("[CHECKPOINT] update clog checkpoint successfully",
                    K(clog_checkpoint_lsn), K(checkpoint_scn),
                    K(service_type));
        }
        add_server_event_history_for_update_clog_checkpoint(checkpoint_scn, service_type);
      }
    } else {
      STORAGE_LOG(WARN, "freezer should not null");
    }
  } else {
    STORAGE_LOG(WARN, "update_checkpoint is not enabled");
  }

  return ret;
}

int ObCheckpointExecutor::advance_checkpoint_by_flush(const share::SCN input_recycle_scn)
{
  int ret = OB_SUCCESS;
  SCN recycle_scn = input_recycle_scn;
  SCN max_decided_scn;

  RLockGuard guard(rwlock_);
  if (update_checkpoint_enabled_) {
    if (OB_FAIL(loghandler_->get_max_decided_scn(max_decided_scn))) {
    } else if (!recycle_scn.is_valid() && OB_FAIL(calculate_recycle_scn_(max_decided_scn, recycle_scn))) {
      if (OB_EAGAIN != ret) {
        STORAGE_LOG(WARN, "calculate recycle scn failed", KR(ret));
      }
    } else if (OB_FAIL(check_need_flush_(max_decided_scn, recycle_scn))) {
    } else {
      STORAGE_LOG(INFO, "start flush", K(recycle_scn), K(input_recycle_scn));
      for (int i = 1; i < ObLogBaseType::MAX_LOG_BASE_TYPE; i++) {
        int tmp_ret = OB_SUCCESS;
        if (OB_NOT_NULL(handlers_[i]) && OB_TMP_FAIL(handlers_[i]->flush(recycle_scn))) {
          STORAGE_LOG(WARN, "handler flush failed", KR(tmp_ret), K(recycle_scn), K(tmp_ret), K(i));
        }
      }
    }
  } else {
    STORAGE_LOG(WARN, "update_checkpoint is not enabled");
  }

  return ret;
}

/**
 * @brief There are four situations to decide recycle_scn to advance checkpoint:
 *
 * CASE 1 : If : 1) previous recycle_scn and previous clog_checkpoint is valid; 2) current clog_checkpiot == previous
 * clog_checkpoint; Then : use previous recycle_scn to advance checkpoint again
 *
 *
 * CASE 2 : If : min_recycle_scn > max_decided_scn; Then : skip advance checkpoint once
 *
 *       │ ◄── 5% ──► │                        │
 *       │            │                        │
 *       │            │                        │
 * checkpoint_lsn     │                     end_lsn
 *       │            │                        │
 *       │     min_recycle_lsn                 │
 *       │            │                        │
 *       │            │                        │
 *       ▼            ▼                        ▼
 *       ┌───────────────────────────────────────────────────────────────────────────────────┐
 *       │                                                                                   │
 *       │                                 total clog disk                                   │
 *       │                                                                                   │
 *       └───────────────────────────────────────────────────────────────────────────────────┘
 *              ▲
 *              │
 *              │
 *       max_decided_scn
 *
 * CASE 3 : If : max_decided_scn < expected_recycle_scn; Then : use max_decided_scn to advance checkpoint *
 
 *       │            │                        │
 *       ▼            ▼                        ▼
 *       ┌───────────────────────────────────────────────────────────────────────────────────┐
 *       │                                                                                   │
 *       │                                 total clog disk                                   │
 *       │                                                                                   │
 *       └───────────────────────────────────────────────────────────────────────────────────┘
 *                        ▲         ▲
 *                        │         │
 *                 max_decided_scn  │
 *                        │         │
 *                        │expected_recycle_scn
 *                        │         │
 *                        │         │
 *
 * CASE 4 : If : max_decided_scn > expected_recycle_scn; Then : use expected_recycle_scn to advance checkpoint
 *
 *       │            │                        │
 *       ▼            ▼                        ▼
 *       ┌───────────────────────────────────────────────────────────────────────────────────┐
 *       │                                                                                   │
 *       │                                 total clog disk                                   │
 *       │                                                                                   │
 *       └───────────────────────────────────────────────────────────────────────────────────┘
 *                                  ▲      ▲
 *                                  │      │
 *                                  │      │
 *                                  │      │
 *              expected_recycle_scn│      │max_decided_scn
 *                                  │      │
 *                                  │      │
 */
int ObCheckpointExecutor::calculate_recycle_scn_(const SCN max_decided_scn, SCN &recycle_scn)
{
  int ret = OB_SUCCESS;
  const LSN clog_checkpoint_lsn = ls_->get_clog_base_lsn();
  const SCN clog_checkpoint_scn = ls_->get_clog_checkpoint_scn();
  if (prev_clog_checkpoint_lsn_.is_valid() && (prev_clog_checkpoint_lsn_ == clog_checkpoint_lsn) &&
      prev_recycle_scn_.is_valid() && (prev_recycle_scn_ > clog_checkpoint_scn)) {
    recycle_scn = prev_recycle_scn_;
    reuse_recycle_scn_times_++;
    if (reuse_recycle_scn_times_ % 1000 == 0) {
      STORAGE_LOG_RET(WARN, 0, "attention! clog checkpiont has not changed for a long time");
      recycle_scn.set_max();
    }
    STORAGE_LOG(INFO,
                "clog checkpoint has not changed yet. use previous recycle_scn to advance checkpoint",
                K(reuse_recycle_scn_times_),
                K(clog_checkpoint_lsn),
                K(recycle_scn));
  } else {
    SCN min_recycle_scn;
    SCN expected_recycle_scn;
    if (OB_FAIL(calculate_min_recycle_scn_(clog_checkpoint_lsn, min_recycle_scn))) {
    } else if (OB_FAIL(calculate_expected_recycle_scn_(clog_checkpoint_lsn, expected_recycle_scn))) {
    } else {
      recycle_scn = MIN(max_decided_scn, expected_recycle_scn);
      if (recycle_scn < min_recycle_scn) {
        ret = OB_EAGAIN;
        STORAGE_LOG(INFO,
                    "recycle_scn too small, skip trigger flush once",
                    KR(ret),
                    K(min_recycle_scn),
                    K(expected_recycle_scn),
                    K(max_decided_scn));
      } else {
        prev_clog_checkpoint_lsn_ = clog_checkpoint_lsn;
        prev_recycle_scn_ = recycle_scn;
        reuse_recycle_scn_times_ = 0;
        STORAGE_LOG(INFO,
                    "advance checkpoint by flush to avoid clog disk full",
                    K(recycle_scn),
                    K(max_decided_scn),
                    K(clog_checkpoint_lsn),
                    K(clog_checkpoint_scn),
                    K(min_recycle_scn),
                    K(expected_recycle_scn));
      }
    }
  }
  return ret;
}

int ObCheckpointExecutor::calculate_min_recycle_scn_(const LSN clog_checkpoint_lsn, SCN &min_recycle_scn)
{
  const int64_t DEFAULT_MIN_LS_RECYCLE_CLOG_PERCENTAGE = 5;

  int ret = OB_SUCCESS;
  int64_t used_size = 0;
  int64_t total_size = 0;

  ObLogService *log_service = nullptr;
  if (OB_ISNULL(log_service = ::oceanbase::share::server_service<::oceanbase::logservice::ObLogService>())) {
    ret = OB_ERR_UNEXPECTED;
    STORAGE_LOG(WARN, "get_log_service failed", K(ret));
  } else if (OB_FAIL(log_service->get_wal_disk_usage(used_size, total_size))) {
  } else {
    LSN min_recycle_lsn = clog_checkpoint_lsn
        + (total_size * DEFAULT_MIN_LS_RECYCLE_CLOG_PERCENTAGE / 100);
    if (OB_FAIL(loghandler_->locate_by_lsn_coarsely(min_recycle_lsn, min_recycle_scn))) {
    }
  }
  return ret;
}

int ObCheckpointExecutor::calculate_expected_recycle_scn_(const wal::LSN clog_checkpoint_lsn,
                                                          SCN &expected_recycle_scn)
{
  int ret = OB_SUCCESS;
  LSN end_lsn;
  if (OB_FAIL(loghandler_->get_end_lsn(end_lsn))) {
  } else {
    LSN calcu_recycle_lsn = clog_checkpoint_lsn + ((end_lsn - clog_checkpoint_lsn) * CLOG_GC_PERCENT / 100);
    if (OB_FAIL(loghandler_->locate_by_lsn_coarsely(calcu_recycle_lsn, expected_recycle_scn))) {
    }
  }
  return ret;
}

int ObCheckpointExecutor::check_need_flush_(const SCN max_decided_scn, const SCN recycle_scn)
{
  int ret = OB_SUCCESS;
  const SCN clog_checkpoint_scn = ls_->get_clog_checkpoint_scn();
  if (recycle_scn.is_max()) {
    // must do flush
  } else if (recycle_scn < clog_checkpoint_scn) {
    ret = OB_NO_NEED_UPDATE;
    STORAGE_LOG(WARN,
                "recycle_scn should not smaller than checkpoint_log_scn",
                K(recycle_scn),
                K(clog_checkpoint_scn));
  } else if (recycle_scn > max_decided_scn) {
    ret = OB_EAGAIN;
    STORAGE_LOG(WARN,
                "recycle_scn is larger than max_decided_scn",
                K(recycle_scn),
                K(clog_checkpoint_scn),
                K(max_decided_scn));
  }
  return ret;
}

int ObCheckpointExecutor::get_checkpoint_info(ObIArray<ObCheckpointVTInfo> &checkpoint_array)
{
  int ret = OB_SUCCESS;
  checkpoint_array.reset();
  for (int i = 1; i < ObLogBaseType::MAX_LOG_BASE_TYPE; i++) {
    if (OB_NOT_NULL(handlers_[i])) {
      ObCheckpointVTInfo info;
      info.rec_scn = handlers_[i]->get_rec_scn();
      info.service_type = i;
      checkpoint_array.push_back(info);
    }
  }
  return ret;
}


int ObCheckpointExecutor::traversal_flush() const
{
  int ret = OB_SUCCESS;
  if (!update_checkpoint_enabled_) {
    STORAGE_LOG(WARN, "update_checkpoint is not enabled");
  } else {
    ret = ls_->get_checkpoint_units().traversal_flush();
  }
  return ret;
}

}  // namespace checkpoint
}  // namespace storage
}  // namespace oceanbase
