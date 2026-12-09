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
#define USING_LOG_PREFIX STORAGE_COMPACTION
#include "storage/compaction/ob_schedule_tablet_func.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/compaction/ob_medium_compaction_func.h"
#include "storage/meta_store/storage_meta_service.h"
namespace oceanbase
{
using namespace storage;
namespace compaction
{
/********************************************ObScheduleTabletFunc impl******************************************/

ObScheduleTabletFunc::ObScheduleTabletFunc(
  const int64_t merge_version,
  const int64_t loop_cnt,
  const ObAdaptiveMergePolicy::AdaptiveMergeReason merge_reason)
  : ObBasicScheduleTabletFunc(merge_version, loop_cnt),
    tablet_status_(),
    time_guard_(),
    clear_stat_tablets_(),
    merge_reason_(merge_reason)
{
  clear_stat_tablets_.set_attr(ObMemAttr("BatchClearTblts"));
}

// when call schedule_tablet, ls status have been checked
int ObScheduleTabletFunc::schedule_tablet(
  ObTabletHandle &tablet_handle,
  bool &tablet_merge_finish)
{
  tablet_merge_finish = false;
  int ret = OB_SUCCESS;
  int tmp_ret = OB_SUCCESS;
  ObTablet *tablet = nullptr;
  ObTabletID tablet_id;
  const tablet_storage_rs::StoreHandle *native_store = nullptr;
  bool need_diagnose = false;
  time_guard_.click(ObCompactionScheduleTimeGuard::GET_TABLET);
  tablet_cnt_.loop_tablet_cnt_++;
  if (OB_UNLIKELY(!ls_status_.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(!tablet_handle.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (FALSE_IT(tablet = tablet_handle.get_obj())) {
  } else if (FALSE_IT(tablet_id = tablet->get_tablet_id())) {
  } else if (tablet->get_tablet_meta().last_persisted_committed_tablet_status_
                 .tablet_status_.is_deleted_for_gc()) {
    // Retired roots may still serve historical reads. Their physical cleanup
    // must not hold up compaction of the live catalog.
    tablet_merge_finish = true;
    ++tablet_cnt_.finish_cnt_;
  } else if (!tablet_id.is_ls_inner_tablet() && STORAGE_META_SERVICE.may_have_native_tablets()
      && OB_FAIL(STORAGE_META_SERVICE.get_native_row_store(tablet_id, native_store))) {
  } else if (native_store != nullptr) {
    if (merge_version_ <= ObBasicMergeScheduler::INIT_COMPACTION_SCN
        || tablet->get_tablet_meta().create_scn_.get_val_for_tx() > merge_version_) {
      tablet_merge_finish = true;
    } else if (ls_could_schedule_merge_ && !should_skip_merge_) {
      ret = ls_status_.get_ls().finish_native_major_merge(*native_store, *tablet, merge_version_);
      tablet_merge_finish = OB_SUCC(ret);
      if (OB_EAGAIN == ret) {
        ret = OB_SUCCESS;
      }
    }
    if (tablet_merge_finish) {
      ++tablet_cnt_.finish_cnt_;
    }
  } else if (OB_FAIL(tablet_status_.init_for_major(
                 ls_status_.get_ls(), merge_version_, *tablet,
                 should_skip_merge_, ls_could_schedule_new_round_))) {
    need_diagnose = true;
  } else {
    time_guard_.click(ObCompactionScheduleTimeGuard::INIT_TABLET_STATUS);
    if (tablet_status_.tablet_merge_finish()) {
      tablet_merge_finish = true;
      tablet_cnt_.finish_cnt_++;
    }
    if (tablet_status_.could_schedule_new_round() && OB_TMP_FAIL(schedule_tablet_new_round(tablet_handle, false/*user_request*/))) {
      need_diagnose = true;
      LOG_WARN("failed to schedule tablet new round", KR(tmp_ret), K_(ls_status), K(tablet_id));
    }
    if (!tablet_status_.can_merge()) {
      need_diagnose = tablet_status_.need_diagnose();
    } else if (ls_could_schedule_merge_
        && OB_TMP_FAIL(schedule_tablet_execute(*tablet))) {
      need_diagnose = true;
      if (OB_SIZE_OVERFLOW != tmp_ret && OB_EAGAIN != tmp_ret) {
        LOG_ERROR("failed to schedule tablet execute", KR(tmp_ret), K_(ls_status), K(tablet_id));
      }
    } else {
    }
  }
  if (need_diagnose
      && OB_TMP_FAIL(::oceanbase::share::server_service<::oceanbase::compaction::ObDiagnoseTabletMgr>()->add_diagnose_tablet(tablet_id,
                          share::ObDiagnoseTabletType::TYPE_MEDIUM_MERGE))) {
    LOG_WARN("failed to add diagnose tablet", K(tmp_ret), K_(ls_status), K(tablet_id));
  }
  schedule_freeze_dag(false/*force*/);
  tablet_status_.destroy();
  return ret;
}

int ObScheduleTabletFunc::schedule_tablet_new_round(
  ObTabletHandle &tablet_handle,
  const bool user_request)
{
  int ret = OB_SUCCESS;
  int tmp_ret = OB_SUCCESS;
  const ObTabletID &tablet_id = tablet_handle.get_obj()->get_tablet_id();
  bool medium_clog_submitted = false;

  if (OB_ISNULL(tablet_status_.medium_list())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!tablet_status_.tablet_merge_finish()
      || user_request
      || ObBasicMergeScheduler::get_merge_scheduler()->enable_adaptive_compaction()) {
    ObMediumCompactionScheduleFunc func(
        ls_status_.get_ls(), tablet_handle, ls_status_.weak_read_ts_,
        *tablet_status_.medium_list(), &tablet_cnt_,
        merge_reason_);
    if (OB_FAIL(func.schedule_next_medium_for_leader(
        tablet_status_.tablet_merge_finish() ? 0 : merge_version_,
        medium_clog_submitted))) {
    } else if (medium_clog_submitted) {
      if (OB_TMP_FAIL(clear_stat_tablets_.push_back(tablet_id))) {
      }
    }
    time_guard_.click(ObCompactionScheduleTimeGuard::SCHEDULE_NEXT_MEDIUM);
  }
  return ret;
}

int ObScheduleTabletFunc::request_schedule_new_round(
  ObTabletHandle &tablet_handle,
  const bool user_request)
{
  int ret = OB_SUCCESS;
  int tmp_ret = OB_SUCCESS;
  ObTablet *tablet = nullptr;
  ObTabletID tablet_id;
  bool schedule_flag = false;
  if (OB_UNLIKELY(!ls_status_.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(!tablet_handle.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (FALSE_IT(tablet = tablet_handle.get_obj())) {
  } else if (FALSE_IT(tablet_id = tablet->get_tablet_id())) {
  } else if (OB_FAIL(tablet_status_.init_for_major(
                 ls_status_.get_ls(), merge_version_, *tablet,
                 should_skip_merge_, ls_could_schedule_new_round_))) {
  } else if (user_request) { // should print error log for user request
    if (!tablet_status_.tablet_merge_finish()) {
      ret = OB_MAJOR_FREEZE_NOT_FINISHED;
    } else if (!tablet_status_.can_merge()) {
      ret = OB_STATE_NOT_MATCH;
    } else if (!tablet_status_.could_schedule_new_round()) {
      ret = OB_MAJOR_FREEZE_NOT_FINISHED;
    } else {
      schedule_flag = true;
    }
  } else {
    schedule_flag = tablet_status_.tablet_merge_finish() && tablet_status_.could_schedule_new_round();
  }
  if (OB_SUCC(ret) && schedule_flag && OB_TMP_FAIL(schedule_tablet_new_round(tablet_handle, user_request))) {
    LOG_ERROR("failed to schedule tablet new round", KR(tmp_ret), K_(ls_status), K(tablet_id));
  }
  tablet_status_.destroy();
  return ret;
}

int ObScheduleTabletFunc::schedule_tablet_execute(
  ObTablet &tablet)
{
  int ret = OB_SUCCESS;
  const ObTabletID &tablet_id = tablet.get_tablet_id();
  bool can_merge = false;
  int64_t schedule_scn = 0;
  if (OB_FAIL(ObTabletScheduler::check_ready_for_major_merge(tablet, MEDIUM_MERGE))) {
  } else if (OB_FAIL(get_schedule_execute_info(tablet, schedule_scn))) {
    if (OB_NO_NEED_MERGE == ret) {
      ret = OB_SUCCESS;
    } else {
    }
  } else if (OB_FAIL(check_with_schedule_scn(tablet, schedule_scn, tablet_status_, can_merge))) {
  } else if (can_merge) {
    if (OB_FAIL(ObTabletScheduler::schedule_merge_dag(tablet, MEDIUM_MERGE, schedule_scn))) {
      if (OB_SIZE_OVERFLOW != ret && OB_EAGAIN != ret) {
        LOG_ERROR("failed to schedule medium merge dag", K(ret), K_(ls_status), K(tablet_id));
      }
    } else {
      ++tablet_cnt_.schedule_dag_cnt_;
    }
  }
  time_guard_.click(ObCompactionScheduleTimeGuard::SCHEDULE_TABLET_EXECUTE);
  return ret;
}

int ObScheduleTabletFunc::get_schedule_execute_info(
    ObTablet &tablet,
    int64_t &schedule_scn)
{
  int ret = OB_SUCCESS;
  bool schedule_flag = false;
  const int64_t last_major_snapshot = tablet.get_last_major_snapshot_version();
  ObMediumCompactionInfo::ObCompactionType compaction_type = ObMediumCompactionInfo::COMPACTION_TYPE_MAX;
  schedule_scn = 0; // medium_snapshot in medium info
  if (OB_ISNULL(tablet_status_.medium_list())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(tablet_status_.medium_list()->get_next_schedule_info(
    last_major_snapshot, merge_version_, compaction_type, schedule_scn))) {
    if (OB_NO_NEED_MERGE != ret) {
    }
  } else {
    schedule_flag = true;
  }
  if (OB_SUCC(ret) && !schedule_flag) {
    ret = OB_NO_NEED_MERGE;
  }
  return ret;
}

void ObScheduleTabletFunc::schedule_freeze_dag(const bool force)
{
  int tmp_ret = OB_SUCCESS;
  IGNORE_RETURN ObBasicScheduleTabletFunc::schedule_freeze_dag(force);
  if (force || clear_stat_tablets_.count() > SCHEDULE_DAG_THREHOLD) {
    if (OB_TMP_FAIL(::oceanbase::share::server_service<::oceanbase::storage::ObTabletStatMgr>()->batch_clear_tablet_stat(clear_stat_tablets_))) {
      LOG_WARN_RET(tmp_ret, "failed to batch clear tablet stats");
    }
    clear_stat_tablets_.reset();
  }
}

int ObScheduleTabletFunc::diagnose_switch_tablet(
  ObLS &ls,
  const ObTablet &tablet)
{
  int ret = OB_SUCCESS;
  const ObTabletID &tablet_id = tablet.get_tablet_id();
  tablet_status_.destroy();
  if (OB_FAIL(tablet_status_.init_for_diagnose(ls, merge_version_, tablet))) {
  }
  return ret;
}

} // namespace compaction
} // namespace oceanbase
