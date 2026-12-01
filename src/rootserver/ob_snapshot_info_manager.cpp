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
#include "ob_snapshot_info_manager.h"
#include "share/ob_ddl_common.h"
#include "share/ob_global_stat_proxy.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "data_plane/transaction/ob_tx_read_snapshot.h"
#include "common/ob_timeout_ctx.h"
#include "common/mysqlclient/ob_mysql_transaction.h"
#include "share/ob_structured_event_logger.h"

using namespace oceanbase::common;
using namespace oceanbase::share;
using namespace oceanbase::share::schema;
using namespace oceanbase::wal;
namespace oceanbase
{
namespace rootserver
{
int ObSnapshotInfoManager::init(const ObAddr &self_addr)
{
  int ret = OB_SUCCESS;
  if (!self_addr.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    self_addr_ = self_addr;
  }
  return ret;
}



int ObSnapshotInfoManager::batch_acquire_snapshot(
    common::ObMySQLTransaction &trans,
    share::ObSnapShotType snapshot_type,
    const int64_t schema_version,
    const SCN &snapshot_scn,
    const char *comment,
    const common::ObIArray<ObTabletID> &tablet_ids)
{
  int ret = OB_SUCCESS;
  ObSnapshotTableProxy snapshot_proxy;
  ObSnapshotInfo snapshot;
  ObTimeoutCtx timeout_ctx;
  snapshot.snapshot_type_ = snapshot_type;
  
  snapshot.snapshot_scn_ = snapshot_scn;
  snapshot.schema_version_ = schema_version;
  snapshot.comment_ = comment;
  if (OB_UNLIKELY(!trans.is_started() || !snapshot.is_valid() || tablet_ids.count() <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    int64_t rpc_timeout = 0;
    int64_t trx_timeout = 0;
    if (OB_FAIL(ObDDLUtil::get_ddl_rpc_timeout(tablet_ids.count(), rpc_timeout))) {
    } else if (OB_FAIL(ObDDLUtil::get_ddl_tx_timeout(tablet_ids.count(), trx_timeout))) {
    } else if (OB_FAIL(timeout_ctx.set_trx_timeout_us(trx_timeout))) {
    } else if (OB_FAIL(timeout_ctx.set_timeout(rpc_timeout))) {
    } else if (OB_FAIL(snapshot_proxy.batch_add_snapshot(trans, snapshot_type, schema_version, snapshot.snapshot_scn_, comment, tablet_ids))) {
    }
    MANAGEMENT_EVENT_ADD("snapshot", "batch_acquire_snapshot", K(ret), K(snapshot), "rs_addr", self_addr_);
  }
  
  return ret;
}


int ObSnapshotInfoManager::acquire_local_ddl_snapshot(
    ObMySQLTransaction &trans,
    const int64_t schema_version,
    const ObIArray<ObTabletID> &tablet_ids,
    const int64_t deadline_us,
    transaction::ObTxReadSnapshot &snapshot)
{
  int ret = OB_SUCCESS;
  SCN gc_scn;
  SCN now;
  transaction::ObTxReadSnapshot view;
  if (!trans.is_started() || tablet_ids.empty()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObGlobalStatProxy::select_snapshot_gc_scn_for_update_nowait(trans, gc_scn))) {
  } else if (OB_FAIL(now.convert_from_ts(ObTimeUtility::current_time()))) {
  } else if (OB_FAIL(data_plane::open_local_applied_snapshot(
                 SCN::max(now, SCN::scn_inc(gc_scn)), deadline_us, view))) {
  } else if (OB_FAIL(batch_acquire_snapshot(
                 trans, SNAPSHOT_FOR_DDL, schema_version, view.version(), nullptr, tablet_ids))) {
  } else {
    ret = snapshot.assign(view);
  }
  return ret;
}

int ObSnapshotInfoManager::batch_release_snapshot_in_trans(
    common::ObMySQLTransaction &trans,
    share::ObSnapShotType snapshot_type,
    const int64_t schema_version,
    const SCN &snapshot_scn,
    const common::ObIArray<ObTabletID> &tablet_ids)
{
  int ret = OB_SUCCESS;
  ObSnapshotTableProxy snapshot_proxy;
  ObSnapshotInfo snapshot;
  snapshot.snapshot_type_ = snapshot_type;
  
  snapshot.snapshot_scn_ = snapshot_scn;
  snapshot.schema_version_ = schema_version;
  if (OB_UNLIKELY(tablet_ids.count() <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(snapshot_proxy.batch_remove_snapshots(trans,
                                                           snapshot_type,
                                                           schema_version,
                                                           snapshot.snapshot_scn_,
                                                           tablet_ids))) {
  }
  MANAGEMENT_EVENT_ADD("snapshot", "batch_release_snapshot", K(ret), K(snapshot), "rs_addr", self_addr_);
  return ret;
}



} //end rootserver
} //end oceanbase
