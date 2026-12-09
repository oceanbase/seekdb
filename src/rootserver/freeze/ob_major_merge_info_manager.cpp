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

#define USING_LOG_PREFIX RS

#include "lib/stat/ob_diagnostic_info_guard.h"
#include "rootserver/freeze/ob_major_merge_info_manager.h"
#include "rust/table_access.h"

#include "data_plane/transaction/ob_tx_control.h"
#include "share/ob_global_stat_proxy.h"
#include "rootserver/ob_ddl_service.h"
#include "share/ob_share_util.h"
#include "storage/ls/ob_ls.h"
#include "storage/tablelock/ob_lock_inner_connection_util.h"
#include "storage/ls/ob_ts_mgr.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "share/ob_structured_event_logger.h"

namespace oceanbase
{
using namespace common;
using namespace obcall;
using namespace share;
using namespace share::schema;
using namespace wal;

namespace rootserver
{

/****************************** ObMajorMergeInfoManager ******************************/
int ObMajorMergeInfoManager::init()
{
  int ret = OB_SUCCESS;
  if (IS_INIT) {
    ret = OB_INIT_TWICE;
  } else if (OB_FAIL(global_merge_mgr_.init())) {
  } else if (OB_FAIL(freeze_info_mgr_.init())) {
  } else {
    
    is_inited_ = true;
  }

  return ret;
}

int ObMajorMergeInfoManager::try_reload()
{
  int ret = OB_SUCCESS;
  ObRecursiveMutexGuard guard(lock_);
  if (freeze_info_mgr_.is_valid()) {
    // do nothing
  } else if (OB_FAIL(reload())) {
  }
  return ret;
}

int ObMajorMergeInfoManager::reload(const bool force_reload_global_info)
{
  int ret = OB_SUCCESS;
  ObRecursiveMutexGuard guard(lock_);

  SCN global_broadcast_scn;
  if (force_reload_global_info && OB_FAIL(global_merge_mgr_.reload())) {
  } else if (!force_reload_global_info && OB_FAIL(global_merge_mgr_.try_reload())) {
  } else if (OB_FAIL(global_merge_mgr_.get_global_broadcast_scn(global_broadcast_scn))) {
  } else if (OB_FAIL(freeze_info_mgr_.reload(global_broadcast_scn))) {
  } else {
    LOG_INFO("succ to reload merge info manager");
  }
  return ret;
}

// add freeze info to inner_table
int ObMajorMergeInfoManager::set_freeze_info(const ObMajorFreezeReason freeze_reason)
{
  int ret = OB_SUCCESS;
  SCN new_frozen_scn;
  ObRecursiveMutexGuard guard(lock_);

  SCN remote_snapshot_gc_scn;
  ObFreezeInfo freeze_info;

  if (OB_FAIL(try_reload())) {
  } else {
    ObFreezeInfoProxy freeze_info_proxy{};
    ObMySQLTransaction trans;
    ObTimeoutCtx ctx;
    // Keep schema changes serialized while choosing and publishing the freeze SCN.
    if (OB_FAIL(trans.start(GCTX.sql_proxy_))) {
    } else if (OB_FAIL(ObShareUtil::set_default_timeout_ctx(ctx, config::rpc_timeout()))) {
    } else if (OB_FAIL(transaction::tablelock::ObInnerConnectionLockUtil::lock_schema(
        trans.get_connection(), transaction::tablelock::EXCLUSIVE, ctx.get_timeout()))) {
    } else if (OB_FAIL(ObGlobalStatProxy::select_snapshot_gc_scn_for_update(
              trans, remote_snapshot_gc_scn))) {
    } else {
      int64_t schema_version_in_frozen_ts = 0;
      // 2. generate new frozen_scn
      if (OB_FAIL(generate_frozen_scn(remote_snapshot_gc_scn, new_frozen_scn))) {
      } else if (OB_FAIL(data_plane::seal_local_freeze_boundary(
                     new_frozen_scn.get_val_for_tx(), ctx.get_abs_timeout()))) {
      } else if (OB_FAIL(read_ddl_log_version(schema_version_in_frozen_ts, &new_frozen_scn))) {
      } else {
        freeze_info.frozen_scn_ = new_frozen_scn;
        freeze_info.schema_version_ = schema_version_in_frozen_ts;
        freeze_info.data_version_ = DATA_CURRENT_VERSION;
        // 4. insert freeze info
        if (OB_FAIL(freeze_info_proxy.set_freeze_info(trans, freeze_info))) {
        }
      }
    }

    ret = trans.handle_trans_in_the_end(ret);
  }

  if (FAILEDx(freeze_info_mgr_.add_freeze_info(freeze_info))) {
  }

  if (OB_FAIL(ret)) {
    freeze_info_mgr_.reset_freeze_info(); // reload freeze info on the next fetch
  }

  LOG_INFO("finish set freeze info", KR(ret), K(freeze_info));
  MANAGEMENT_EVENT_ADD("major_merge", "root_major_freeze",
                        K(ret), "new_frozen_scn", new_frozen_scn.get_val_for_inner_table_field(),
                        "freeze_reason", major_freeze_reason_to_str(freeze_reason));
  return ret;
}

int ObMajorMergeInfoManager::publish_storage_freeze(const ObMajorFreezeReason freeze_reason)
{
  ObRecursiveMutexGuard guard(lock_);
  int ret = try_reload();
  ObFreezeInfo latest;
  uint64_t committed_scn = 0;
  int64_t schema_version = 0;
  table_access::TimestampSource clock([&](uint64_t &raw) {
    SCN next;
    const int status = get_gts(next);
    if (status == OB_SUCCESS) {
      raw = next.get_val_for_inner_table_field();
    }
    return status;
  });
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(freeze_info_mgr_.get_latest_freeze_info(latest))) {
  } else if (OB_FAIL(table_access::record_major_freeze(
      latest.frozen_scn_.get_val_for_inner_table_field(), DATA_CURRENT_VERSION, config::rpc_timeout(),
      clock, committed_scn, schema_version))) {
  } else {
    SCN frozen;
    if (OB_FAIL(frozen.convert_for_inner_table_field(committed_scn))) {
    } else {
      ret = freeze_info_mgr_.add_freeze_info(ObFreezeInfo(frozen, schema_version, DATA_CURRENT_VERSION));
    }
  }
  if (ret != OB_SUCCESS) {
    freeze_info_mgr_.reset_freeze_info();
  }
  MANAGEMENT_EVENT_ADD("major_merge", "root_major_freeze", K(ret),
                        "new_frozen_scn", committed_scn,
                        "freeze_reason", major_freeze_reason_to_str(freeze_reason));
  return ret;
}

// lock guarded by caller
int ObMajorMergeInfoManager::generate_frozen_scn(
    const SCN &snapshot_gc_scn,
    SCN &new_frozen_scn)
{
  int ret = OB_SUCCESS;
  ObSnapshotInfo snapshot_info;

  // build index or backup will acquire snapshot,
  // so should make sure frozen_scn will be greater max snapshot_ts.
  if (OB_FAIL(read_latest_acquired_snapshot(snapshot_info))) {
   if (OB_ENTRY_NOT_EXIST == ret) {
     // no acquired snapshot
     ret = OB_SUCCESS;
   } else {
   }
  }

  SCN tmp_frozen_scn;
  share::ObFreezeInfo latest_frozen_status;
  SCN local_max_frozen_scn;
  ObFreezeInfo max_frozen_status;
  if (FAILEDx(read_latest_freeze_info(max_frozen_status))) {
  } else if (OB_FAIL(freeze_info_mgr_.get_latest_freeze_info(latest_frozen_status))) {
  } else if (FALSE_IT(local_max_frozen_scn = latest_frozen_status.frozen_scn_)) {
  } else if (max_frozen_status.frozen_scn_ != local_max_frozen_scn) {
    // after new leader updates epoch and reloads freeze_info, old leader generates one new
    // frozen_scn and can add it into __all_freeze_info (cuz not checking epoch)
    // 
    if (local_max_frozen_scn < max_frozen_status.frozen_scn_) {
      ret = OB_EAGAIN;
    } else { // local_max_frozen_scn > max_frozen_status.frozen_scn_
      ret = OB_ERR_UNEXPECTED;
    }
  } else if (OB_FAIL(get_gts(tmp_frozen_scn))) {
  } else if ((tmp_frozen_scn <= snapshot_gc_scn)
             || (tmp_frozen_scn <= local_max_frozen_scn)
             || (tmp_frozen_scn <= snapshot_info.snapshot_scn_)) {
    // current time from gts must be greater than old ts
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("get invalid frozen_timestmap", KR(ret), K(snapshot_gc_scn),
              K(tmp_frozen_scn), K(local_max_frozen_scn), K(snapshot_info));
  } else {
    new_frozen_scn = tmp_frozen_scn;
  }

  return ret;
}

int ObMajorMergeInfoManager::get_local_latest_frozen_scn(SCN &frozen_scn)
{
  int ret = OB_SUCCESS;
  ObRecursiveMutexGuard guard(lock_);
  share::ObFreezeInfo latest_freeze_info;

  if (OB_FAIL(try_reload())) {
  } else if (OB_FAIL(freeze_info_mgr_.get_latest_freeze_info(latest_freeze_info))) {
  } else {
    frozen_scn = latest_freeze_info.frozen_scn_;
  }
  return ret;
}

int ObMajorMergeInfoManager::renew_snapshot_gc_scn(SCN &new_snapshot_gc_scn)
{
  int ret = OB_SUCCESS;

  ObRecursiveMutexGuard guard(lock_);
  new_snapshot_gc_scn = SCN::min_scn();

  ret = try_reload();
  if (OB_SUCC(ret)) {
    table_access::TimestampSource clock([&](uint64_t &raw) {
      SCN next;
      const int status = get_gts(next);
      if (status == OB_SUCCESS) {
        raw = next.get_val_for_inner_table_field();
      }
      return status;
    });
    uint64_t committed = 0;
    if (OB_FAIL(table_access::advance_watermark(
            freeze_info_mgr_.get_snapshot_gc_scn().get_val_for_inner_table_field(), clock, committed))) {
    } else if (OB_FAIL(new_snapshot_gc_scn.convert_for_inner_table_field(committed))) {
    } else {
      ret = freeze_info_mgr_.update_snapshot_gc_scn(new_snapshot_gc_scn);
    }
  }
  if (ret != OB_SUCCESS) {
    freeze_info_mgr_.reset_freeze_info();
  }
  LOG_INFO("renew snapshot_gc_scn", K(ret), K(new_snapshot_gc_scn));

  return ret;
}

int ObMajorMergeInfoManager::try_gc_freeze_info()
{
  ObRecursiveMutexGuard guard(lock_);
  int ret = OB_SUCCESS;

  const int64_t MAX_KEEP_INTERVAL_NS =  30LL * 24 * 60 * 60 * 1000 * 1000 * 1000; // 30 day
  const int64_t MIN_REMAINED_VERSION_COUNT = 32;
  SCN cur_gts_scn;
  SCN min_frozen_scn;
  if (OB_FAIL(get_gts(cur_gts_scn))) {
  } else {
    min_frozen_scn = SCN::minus(cur_gts_scn, MAX_KEEP_INTERVAL_NS);
  }

  ObFreezeInfoProxy freeze_info_proxy{};
  ObMySQLTransaction trans;
  ObArray<ObFreezeInfo> all_freeze_info;
  SCN cur_snapshot_gc_scn;

  if (FAILEDx(try_reload())) {
  } else if (OB_FAIL(trans.start(GCTX.sql_proxy_))) {
  } else if (OB_FAIL(ObGlobalStatProxy::select_snapshot_gc_scn_for_update(trans, cur_snapshot_gc_scn))) {
  } else if (OB_FAIL(freeze_info_proxy.get_all_freeze_info(trans, all_freeze_info))) {
  } else {
    const int64_t freeze_info_cnt = all_freeze_info.count();
    if (freeze_info_cnt > MIN_REMAINED_VERSION_COUNT) {
      int64_t reserved_idx = freeze_info_cnt - MIN_REMAINED_VERSION_COUNT - 1;
      const SCN &tmp_frozen_scn = all_freeze_info.at(reserved_idx).frozen_scn_;

      min_frozen_scn = MIN(min_frozen_scn, tmp_frozen_scn);
      if (OB_FAIL(freeze_info_proxy.batch_delete(trans, min_frozen_scn))) {
      } else {
        // reload will later
        freeze_info_mgr_.reset_freeze_info();
        LOG_INFO("succ to batch delete freeze info", K(min_frozen_scn));
      }
    }
  }

  ret = trans.handle_trans_in_the_end(ret);
  return ret;
}

int ObMajorMergeInfoManager::try_reload_merge_info()
{
  int ret = OB_SUCCESS;
  ObRecursiveMutexGuard guard(lock_);

  if (OB_FAIL(try_reload())) {
  }
  return ret;
}

int ObMajorMergeInfoManager::inner_get_min_freeze_info(ObFreezeInfo &freeze_info)
{
  int ret = OB_SUCCESS;
  SCN global_last_merged_scn;

  if (OB_FAIL(try_reload())) {
  } else if (OB_FAIL(global_merge_mgr_.try_reload())) {
  } else if (OB_FAIL(global_merge_mgr_.get_global_last_merged_scn(global_last_merged_scn))) {
  } else if (OB_FAIL(freeze_info_mgr_.get_min_freeze_info_greater_than(
             global_last_merged_scn, freeze_info))) {
  }
  return ret;
}

int ObMajorMergeInfoManager::check_need_broadcast(bool &need_broadcast)
{
  int ret = OB_SUCCESS;
  ObRecursiveMutexGuard guard(lock_);

  ObFreezeInfo freeze_info;
  if (OB_FAIL(inner_get_min_freeze_info(freeze_info))) {
  } else if (freeze_info.is_valid()) {
    if (OB_FAIL(global_merge_mgr_.check_need_broadcast(freeze_info.frozen_scn_, need_broadcast))) {
    }
  }
  return ret;
}

int ObMajorMergeInfoManager::broadcast_freeze_info()
{
  int ret = OB_SUCCESS;
  ObRecursiveMutexGuard guard(lock_);

  ObFreezeInfo freeze_info;
  if (OB_FAIL(inner_get_min_freeze_info(freeze_info))) {
  } else if (freeze_info.is_valid()) {
    ObTimeoutCtx timeout;
    storage::ObLS *ls = nullptr;
    auto *service = share::server_service<storage::ObLSService>();
    if (OB_ISNULL(service)) {
      ret = OB_NOT_INIT;
    } else if (OB_FAIL(ObShareUtil::set_default_timeout_ctx(timeout, config::rpc_timeout()))) {
    } else if (OB_FAIL(service->get_ls(ls))) {
    } else if (OB_ISNULL(ls)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ls->prepare_data_for_major_freeze(freeze_info.frozen_scn_, timeout.get_abs_timeout()))) {
    }
    if (OB_SUCC(ret) && OB_FAIL(global_merge_mgr_.set_global_freeze_info(freeze_info.frozen_scn_))) {
    }
  }
  return ret;
}

int ObMajorMergeInfoManager::adjust_global_merge_info()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(global_merge_mgr_.adjust_global_merge_info())) {
  }
  return ret;
}

int ObMajorMergeInfoManager::get_gts(SCN &gts_scn) const
{
  int ret = OB_SUCCESS;
  const int64_t timeout_us = 10 * 1000 * 1000;

  if (OB_FAIL(OB_TS_MGR.get_gts_sync(timeout_us, gts_scn))) {
  }
  return ret;
}


} // rootserver
} // oceanbase
