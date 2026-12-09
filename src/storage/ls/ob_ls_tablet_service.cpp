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
#include "ob_ls_tablet_service.h"
#include "storage/ls/ob_ts_mgr.h"
#include "storage/ls/transaction_row_batch.h"
#include "share/rc/ob_server_runtime.h"
#include "share/schema/ob_schema_runtime_service.h"
#include "storage/blocksstable/ob_datum_row_store.h"
#include "storage/blocksstable/ob_datum_row_utils.h"
#include "storage/ob_table_dml_param.h"
#include "storage/ob_partition_range_spliter.h"
#include "storage/ob_value_row_iterator.h"
#include "storage/access/ob_multiple_scan_merge.h"
#include "storage/access/ob_table_scan_iterator.h"
#include "storage/access/ob_table_estimator.h"
#include "storage/access/ob_index_sstable_estimator.h"
#include "storage/blocksstable/ob_sstable.h"
#include "storage/retrieval/ob_block_stat_iter.h"
#include "storage/tablet/ob_mds_schema_helper.h"
#include "storage/tablet/ob_tablet_iterator.h"
#include "storage/tablet/ob_tablet_service_clog_replay_executor.h"
#include "storage/tablet/ob_tablet_mds_table_mini_merger.h"
#include "storage/ddl/ob_tablet_ddl_kv.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "data_plane/report/ob_tablet_report.h"
#include "query/vector/ob_vector_index_util.h"
#include "share/vector/ob_vector_index_mode.h"
#include "storage/api/storage/vector/ob_i_vector_index_runtime.h"
#include "storage/meta_mem/ob_tablet_pointer.h"
#include "storage/truncate_info/ob_truncate_partition_filter.h"
#include "storage/meta_store/storage_meta_service.h"
#include "share/ob_debug_sync.h"

#include <algorithm>
#include <vector>

using namespace oceanbase::share;
using namespace oceanbase::common;
using namespace oceanbase::transaction;
using namespace oceanbase::blocksstable;

namespace oceanbase
{
namespace storage
{
using namespace mds;

ERRSIM_POINT_DEF(EN_CREATE_EMPTY_SHELL_TABLET_ERROR);

namespace
{
class CatalogChangeGuard final
{
public:
  explicit CatalogChangeGuard(std::atomic<uint64_t> &revision) : revision_(revision)
  {
    revision_.fetch_add(1, std::memory_order_acq_rel);
  }
  ~CatalogChangeGuard()
  {
    revision_.fetch_add(GENERATION - 1, std::memory_order_acq_rel);
  }
  CatalogChangeGuard(const CatalogChangeGuard &) = delete;
  CatalogChangeGuard &operator=(const CatalogChangeGuard &) = delete;
private:
  static constexpr uint64_t GENERATION = uint64_t{1} << 32;
  std::atomic<uint64_t> &revision_;
};
} // namespace

ObLSTabletService::ObLSTabletService()
  : ls_(nullptr),
    mds_table_mgr_(),
    tablet_id_set_(),
    bucket_lock_(),
    is_inited_(false),
    is_stopped_(false)
{
}

ObLSTabletService::~ObLSTabletService()
{
}

int ObLSTabletService::init(
    ObLS *ls)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_ISNULL(ls)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(tablet_id_set_.init(ObTabletCommon::BUCKET_LOCK_BUCKET_CNT))) {
  } else if (OB_FAIL(bucket_lock_.init(ObTabletCommon::BUCKET_LOCK_BUCKET_CNT,
      ObLatchIds::TABLET_BUCKET_LOCK, "TabletSvrBucket"))) {
  } else if (OB_FAIL(mds_table_mgr_.init(ls))) {
  } else {
    ls_ = ls;
    is_stopped_ = false;
    is_inited_ = true;
  }

  if (OB_UNLIKELY(!is_inited_)) {
    destroy();
  }

  return ret;
}

void ObLSTabletService::destroy()
{
  delete_all_tablets();
  tablet_id_set_.destroy();
  mds_table_mgr_.destroy();
  bucket_lock_.destroy();
  ls_= nullptr;
  is_stopped_ = false;
  is_inited_ = false;
}

int ObLSTabletService::stop()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else {
    is_stopped_ = true;
  }
  return ret;
}

int ObLSTabletService::offline()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(offline_build_tablet_without_memtable_())) {
  } else if (OB_FAIL(offline_gc_uncommitted_tablets_())) {
  } else if (OB_FAIL(offline_destroy_memtable_and_mds_table_())) {
  } else {
    mds_table_mgr_.offline();
  }
  return ret;
}

int ObLSTabletService::online()
{
  return OB_SUCCESS;
}

int ObLSTabletService::replay(
    const void *buffer,
    const int64_t nbytes,
    const wal::LSN &lsn,
    const SCN &scn)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  logservice::ObLogBaseHeader base_header;
  common::ObTabletID tablet_id;
  const char *log_buf = static_cast<const char *>(buffer);
  ObTabletServiceClogReplayExecutor replayer_executor;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(base_header.deserialize(log_buf, nbytes, pos))) {
  } else if (logservice::ObLogBaseType::STORAGE_SCHEMA_LOG_BASE_TYPE != base_header.get_log_type()) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(tablet_id.deserialize(log_buf, nbytes, pos))) {
  } else if (OB_FAIL(replayer_executor.init(log_buf, nbytes, pos, scn))) {
  } else if (OB_FAIL(replayer_executor.execute(scn, tablet_id))) {
    if (OB_TABLET_NOT_EXIST == ret) {
      ret = OB_SUCCESS; // TODO (gaishun.gs): unify multi data replay logic
      LOG_INFO("tablet does not exist, skip", K(ret), K(replayer_executor));
    } else if (OB_TIMEOUT == ret) {
      LOG_INFO("replace timeout errno", KR(ret), K(replayer_executor));
      ret = OB_EAGAIN;
    } else {
      LOG_ERROR("failed to replay", K(ret), K(replayer_executor));
    }
  }

  return ret;
}

void ObLSTabletService::deactivate()
{
  // TODO
}

int ObLSTabletService::activate()
{
  int ret = OB_SUCCESS;
  //TODO
  return ret;
}

int ObLSTabletService::flush(SCN &recycle_scn)
{
  UNUSED(recycle_scn);
  return OB_SUCCESS;
}

SCN ObLSTabletService::get_rec_scn()
{
  return SCN::max_scn();
}

int ObLSTabletService::prepare_for_safe_destroy()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(delete_all_tablets())) {
  }
  return ret;
}

int ObLSTabletService::delete_all_tablets()
{
  int ret = OB_SUCCESS;
  if (OB_NOT_NULL(ls_)) {
    ObSArray<ObTabletID> tablet_id_array;
    GetAllTabletIDOperator op(tablet_id_array);

    ObTimeGuard time_guard("ObLSTabletService::delete_all_tablets", 1_s);
    common::ObBucketWLockAllGuard lock_guard(bucket_lock_);
    time_guard.click("Lock");
    if (OB_FAIL(tablet_id_set_.foreach(op))) {
    } else if (tablet_id_array.empty()) {
      // tablet id array is empty, do nothing
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < tablet_id_array.count(); ++i) {
        const ObTabletID &tablet_id = tablet_id_array.at(i);
        if (OB_FAIL(inner_remove_tablet(tablet_id))) {
          LOG_ERROR("failed to do remove tablet", K(ret), K(tablet_id));
          ob_usleep(1_s);
          ob_abort();
        }
      }
      time_guard.click("RemoveTablet");

      if (OB_SUCC(ret)) {
        report_tablet_to_rs(tablet_id_array);
        time_guard.click("ReportToRS");
      }
    }
  }
  return ret;
}

int ObLSTabletService::remove_tablet(const ObTabletHandle& tablet_handle)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_handle.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const ObTablet &target_tablet = *(tablet_handle.get_obj());
    const ObTabletID tablet_id = target_tablet.get_tablet_meta().tablet_id_;
    const ObTabletMapKey key(tablet_id);
    ObTabletHandle cur_tablet_handle;
    ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
    CatalogChangeGuard catalog_guard(catalog_revision_);

    if (OB_FAIL(DEBUG_SYNC(BEFORE_TABLET_CATALOG_PUBLISH))) {
    } else if (OB_FAIL(ObTabletCreateDeleteHelper::get_tablet(key, cur_tablet_handle))) {
      if (OB_TABLET_NOT_EXIST == ret) {
        ret = OB_SUCCESS;
        LOG_INFO("tablet does not exist, maybe already deleted", K(ret), K(key));
      } else {
      }
    } else if (&target_tablet != cur_tablet_handle.get_obj()) {
      ret = OB_EAGAIN;
      LOG_INFO("tablet object has been changed, need retry", K(ret), K(key), K(target_tablet), KPC(cur_tablet_handle.get_obj()));
    } else {
      if (OB_FAIL(STORAGE_META_SERVICE.remove_tablet(tablet_id))) {
      } else if (OB_FAIL(tablet_handle.get_obj()->wait_release_memtables())) {
      } else if (OB_FAIL(inner_remove_tablet(tablet_id))) {
        LOG_ERROR("failed to do remove tablet", K(ret), K(tablet_id));
        ob_usleep(1_s);
        ob_abort();
      } else {
        report_tablet_to_rs(tablet_id);
      }
    }
  }
  return ret;
}

int ObLSTabletService::remove_tablet(const ObTabletID &tablet_id)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (!tablet_id.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const ObTabletMapKey key(tablet_id);
    ObTabletHandle tablet_handle;
    ObMetaDiskAddr tablet_addr;
    ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
    CatalogChangeGuard catalog_guard(catalog_revision_);
    if (OB_FAIL(ObTabletCreateDeleteHelper::get_tablet(key, tablet_handle))) {
      if (OB_TABLET_NOT_EXIST == ret) {
        ret = OB_SUCCESS;
        LOG_INFO("tablet does not exist, maybe already deleted", K(ret), K(key));
      }
    } else if (OB_FAIL(tablet_handle.get_obj()->wait_release_memtables())) {
    } else if (OB_FAIL(tablet_handle.get_obj()->get_meta_disk_addr(tablet_addr))) {
    } else if (tablet_addr.is_disked() && OB_FAIL(STORAGE_META_SERVICE.remove_tablet(tablet_id))) {
    } else if (OB_FAIL(inner_remove_tablet(tablet_id))) {
      if (tablet_addr.is_disked()) {
        LOG_ERROR("failed to do remove tablet", K(ret), K(tablet_id));
        ob_usleep(1_s);
        ob_abort();
      }
    } else if (tablet_addr.is_disked()) {
      report_tablet_to_rs(tablet_id);
    }
  }
  return ret;
}

int ObLSTabletService::do_remove_tablet(const common::ObTabletID &tablet_id)
{
  int ret = OB_SUCCESS;
  ObTimeGuard time_guard("RmTabletLock", 1_s);
  ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
  time_guard.click("Lock");
  if (OB_FAIL(inner_remove_tablet(tablet_id))) {
  }
  return ret;
}

// TODO(yunshan.tys) cope with failure of deleting tablet (tablet hasn't been loaded from disk)
int ObLSTabletService::inner_remove_tablet(const ObTabletID &tablet_id)
{
  int ret = OB_SUCCESS;
  CatalogChangeGuard catalog_guard(catalog_revision_);
  const ObTabletMapKey key(tablet_id);
  ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();

  if (OB_FAIL(tablet_id_set_.erase(tablet_id))) {
    if (OB_HASH_NOT_EXIST == ret) {
      // tablet id is already erased
      ret = OB_SUCCESS;
    } else {
    }
  }

  if (OB_SUCC(ret)) {
    // loop retry to delete tablet from t3m
    while (OB_FAIL(t3m->del_tablet(key))) {
      if (REACH_TIME_INTERVAL(10_s)) {
        LOG_ERROR("failed to delete tablet from t3m", K(ret), K(tablet_id));
      }
    }
  }

  if (OB_SUCC(ret)) {
    FLOG_INFO("succeeded to remove tablet", K(ret), K(tablet_id));
  }

  return ret;
}

int ObLSTabletService::get_tablet(
    const ObTabletID &tablet_id,
    ObTabletHandle &handle,
    const int64_t timeout_us,
    const ObMDSGetTabletMode mode)
{
  int ret = OB_SUCCESS;
  const ObTabletMapKey key(tablet_id);

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid()
      || mode < ObMDSGetTabletMode::READ_ALL_COMMITED)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObTabletCreateDeleteHelper::check_and_get_tablet(key, handle, timeout_us, mode,
      ObTransVersion::MAX_TRANS_VERSION))) {
    if (OB_TABLET_NOT_EXIST == ret) {
    } else {
    }
  }

  return ret;
}

int ObLSTabletService::get_tablet_addr(const ObTabletMapKey &key, ObMetaDiskAddr &addr)
{
  int ret = OB_SUCCESS;
  ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(t3m->get_tablet_addr(key, addr))) {
  }

  return ret;
}

void ObLSTabletService::report_tablet_to_rs(const common::ObTabletID &tablet_id)
{
  int ret = OB_SUCCESS;

  if (tablet_id.is_ls_inner_tablet()) {
    // no need to report for ls inner tablet
  } else if (OB_FAIL(data_plane::submit_tablet_update(tablet_id))) {
  }
}

void ObLSTabletService::report_tablet_to_rs(
    const common::ObIArray<common::ObTabletID> &tablet_id_array)
{
  int ret = OB_SUCCESS;

  // ignore ret on purpose
  for (int64_t i = 0; i < tablet_id_array.count(); ++i) {
    const common::ObTabletID &tablet_id = tablet_id_array.at(i);
    if (tablet_id.is_ls_inner_tablet()) {
      // no need to report for ls inner tablet
      continue;
    } else if (OB_FAIL(data_plane::submit_tablet_update(tablet_id))) {
    }
  }
}

int ObLSTabletService::table_scan(ObTabletHandle &tablet_handle, ObTableScanIterator &iter, ObTableScanParam &param)
{
  int ret = OB_SUCCESS;
  NG_TRACE(S_table_scan_begin);

  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(prepare_scan_table_param(param, *(::oceanbase::share::server_service<::oceanbase::share::schema::ObSchemaRuntimeService>()->get_schema_service())))) {
  } else if (OB_FAIL(inner_table_scan(tablet_handle, iter, param))) {
  }
  NG_TRACE(S_table_scan_end);

  return ret;
}

int ObLSTabletService::table_rescan(ObTabletHandle &tablet_handle, ObTableScanParam &param, ObNewRowIterator *result)
{
  int ret = OB_SUCCESS;
  NG_TRACE(S_table_rescan_begin);

  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(result)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(prepare_scan_table_param(param, *(::oceanbase::share::server_service<::oceanbase::share::schema::ObSchemaRuntimeService>()->get_schema_service())))) {
  } else {
    ObTableScanIterator *iter = static_cast<ObTableScanIterator*>(result);
    if (OB_FAIL(inner_table_scan(tablet_handle, *iter, param))) {
    }
  }
  NG_TRACE(S_table_rescan_end);
  return ret;
}

int ObLSTabletService::refresh_tablet_addr(
    const common::ObTabletID &tablet_id,
    const ObUpdateTabletPointerParam &param,
    ObTabletHandle &tablet_handle)
{
  int ret = OB_SUCCESS;
  CatalogChangeGuard catalog_guard(catalog_revision_);
  const ObTabletMapKey key(tablet_id);
  ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();

  while (OB_SUCC(ret)) {
    ret = tablet_id_set_.set(tablet_id);
    if (OB_SUCC(ret)) {
      break;
    } else if (OB_ALLOCATE_MEMORY_FAILED == ret) {
      usleep(100 * 1000);
      if (REACH_COUNT_INTERVAL(100)) {
        LOG_ERROR("no memory for tablet id set, retry", K(ret), K(tablet_id));
      }
      ret = OB_SUCCESS;
    } else {
    }
  }

  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(t3m->compare_and_swap_tablet(key, tablet_handle, tablet_handle, param))) {
  }

  return ret;
}

int ObLSTabletService::update_tablet_table_store(
    const ObTabletHandle &old_tablet_handle,
    const ObIArray<storage::ObITable *> &tables)
{
  int ret = OB_SUCCESS;
  common::ObArenaAllocator allocator(common::ObMemAttr("UpTabStore"));
  ObTabletHandle new_tablet_hdl;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!old_tablet_handle.is_valid() || 0 == tables.count())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObTablet *old_tablet = old_tablet_handle.get_obj();
    const common::ObTabletID &tablet_id = old_tablet->get_tablet_meta().tablet_id_;

    ObTimeGuard time_guard("ObLSTabletService::ReplaceSSTable", 1_s);
    ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
    time_guard.click("Lock");

    ObTabletHandle tablet_handle;
    if (OB_FAIL(direct_get_tablet(tablet_id, tablet_handle))) {
      if (OB_TABLET_NOT_EXIST == ret) {
        ret = OB_EAGAIN;
      } else {
      }
    } else if (tablet_handle.get_obj() != old_tablet) {
      ret = OB_EAGAIN;
    } else if (old_tablet->is_empty_shell()) {
      LOG_INFO("old tablet is empty shell tablet, should skip this operation", K(ret), "old_tablet", old_tablet);
    } else {
      time_guard.click("GetTablet");
      ObTabletHandle tmp_tablet_hdl;
      ObTablet *tmp_tablet = nullptr;
      const ObTabletMapKey key(tablet_id);
      ObMetaDiskAddr disk_addr;
      const ObTabletPersisterParam param(tablet_id);

      if (OB_FAIL(ObTabletCreateDeleteHelper::acquire_tmp_tablet(key, allocator, tmp_tablet_hdl))) {
      } else if (FALSE_IT(tmp_tablet = tmp_tablet_hdl.get_obj())) {
      } else if (OB_FAIL(tmp_tablet->init_for_defragment(allocator, tables, *old_tablet))) {
      } else if (FALSE_IT(time_guard.click("InitTablet"))) {
      } else if (OB_FAIL(ObTabletPersister::persist_and_transform_tablet(param, *tmp_tablet, new_tablet_hdl,
                   old_tablet_handle.get_obj()->get_tablet_addr().is_local()))) {
      } else if (FALSE_IT(disk_addr = new_tablet_hdl.get_obj()->tablet_addr_)) {
      } else if (OB_FAIL(safe_update_cas_tablet(key, disk_addr, old_tablet_handle, new_tablet_hdl, time_guard))) {
      } else {
        LOG_INFO("succeeded to build new tablet", K(ret), K(disk_addr),
            K(new_tablet_hdl), KPC(new_tablet_hdl.get_obj()));
      }
    }
  }
  return ret;
}

int ObLSTabletService::update_tablet_table_store(
    const common::ObTabletID &tablet_id,
    const ObUpdateTableStoreParam &param,
    ObTabletHandle &handle)
{
  int ret = OB_SUCCESS;
  common::ObArenaAllocator allocator("UpdateTmpTablet", OB_MALLOC_NORMAL_BLOCK_SIZE, ObCtxIds::DEFAULT_CTX_ID);
  if (share::is_reserve_mode()) {
    // TODO(@DanLing) use LocalArena later
    allocator.set_ctx_id(ObCtxIds::MERGE_RESERVE_CTX_ID);
  }
  const ObTabletMapKey key(tablet_id);
  ObTabletHandle old_tablet_hdl;
  ObTabletHandle tmp_tablet_hdl;
  ObTabletHandle new_tablet_hdl;
  ObTimeGuard time_guard("ObLSTabletService::UpdateTableStore", 1_s);

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid() || !param.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObTabletCreateDeleteHelper::acquire_tmp_tablet(key, allocator, tmp_tablet_hdl))) {
    if (OB_ENTRY_NOT_EXIST == ret) {
      ret = OB_TABLET_NOT_EXIST;
    } else {
    }
  } else {
    ObTablet *tmp_tablet = tmp_tablet_hdl.get_obj();
    time_guard.click("Acquire");
    ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
    time_guard.click("Lock");
    if (OB_FAIL(direct_get_tablet(tablet_id, old_tablet_hdl))) {
    } else if (nullptr != param.expected_tablet_
        && (param.expected_tablet_ != old_tablet_hdl.get_obj() || old_tablet_hdl.get_obj()->is_empty_shell())) {
      ret = OB_EAGAIN;
    } else if (old_tablet_hdl.get_obj()->is_empty_shell()) {
      handle = old_tablet_hdl;
      LOG_INFO("old tablet is empty shell tablet, should skip this operation", K(ret), "old_tablet", old_tablet_hdl.get_obj());
    } else {
      time_guard.click("GetTablet");
      ObTablet *old_tablet = old_tablet_hdl.get_obj();
      ObMetaDiskAddr disk_addr;
      const ObTabletPersisterParam persist_param(tablet_id);
      if (!is_mds_merge(param.compaction_info_.merge_type_) && OB_FAIL(tmp_tablet->init_for_merge(allocator, param, *old_tablet))) {
      } else if (is_mds_merge(param.compaction_info_.merge_type_)
          && OB_FAIL(tmp_tablet->init_with_mds_sstable(
              allocator, *old_tablet, param.get_clog_checkpoint_scn(), param))) {
      } else if (FALSE_IT(time_guard.click("InitNew"))) {
      } else if (OB_FAIL(ObTabletPersister::persist_and_transform_tablet(persist_param, *tmp_tablet, new_tablet_hdl,
                   old_tablet_hdl.get_obj()->get_tablet_addr().is_local()))) {
      } else if (FALSE_IT(disk_addr = new_tablet_hdl.get_obj()->tablet_addr_)) {
      } else if (OB_FAIL(safe_update_cas_tablet(key, disk_addr, old_tablet_hdl, new_tablet_hdl, time_guard))) {
      } else {
        handle = new_tablet_hdl;
        LOG_INFO("succeeded to build new tablet", K(ret), K(key), K(disk_addr), K(param), K(handle));
      }
    }
  }
  return ret;
}

int ObLSTabletService::update_tablet_to_empty_shell(const common::ObTabletID &tablet_id)
{
  int ret = OB_SUCCESS;
  const ObTabletMapKey key(tablet_id);
  common::ObArenaAllocator allocator(common::ObMemAttr("UpdEmptySh"));
  ObTabletHandle new_tablet_handle;
  ObTabletHandle tmp_tablet_handle;
  ObTabletHandle old_tablet_handle;
  const tablet_storage_rs::StoreHandle *native_store = nullptr;
  ObTimeGuard time_guard("UpdateTabletToEmptyShell", 3_s);
  ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());

  time_guard.click("Lock");
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(direct_get_tablet(tablet_id, old_tablet_handle))) {
  } else if (old_tablet_handle.get_obj()->is_empty_shell()) {
    LOG_INFO("old tablet is empty shell tablet, should skip this operation", K(ret), "old_tablet", old_tablet_handle.get_obj());
  } else if (STORAGE_META_SERVICE.may_have_native_tablets() && !tablet_id.is_ls_inner_tablet()
      && old_tablet_handle.get_obj()->get_tablet_addr().is_disked()
      && OB_FAIL(STORAGE_META_SERVICE.get_native_row_store(tablet_id, native_store))) {
  } else if ((native_store != nullptr
              || old_tablet_handle.get_obj()->get_tablet_meta().transaction_row_coverage_.is_valid())
             && !ls_->checkpoint_allows_tablet_release_(tablet_id)) {
    ret = OB_EAGAIN;
  } else if (FALSE_IT(time_guard.click("GetOld"))) {
  } else if (OB_FAIL(ObTabletCreateDeleteHelper::acquire_tmp_tablet(key, allocator, tmp_tablet_handle))) {
  } else {
    time_guard.click("Acquire");
    ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();
    ObTablet *old_tablet = old_tablet_handle.get_obj();
    ObTablet *tmp_tablet = tmp_tablet_handle.get_obj();
    ObTablet *new_tablet = nullptr;
    ObMetaDiskAddr disk_addr;
    const ObTabletPersisterParam param(tablet_id);
    if (OB_FAIL(tmp_tablet->init_empty_shell(*tmp_tablet_handle.get_allocator(), *old_tablet))) {
    } else if (FALSE_IT(time_guard.click("InitNew"))) {
    } else if (OB_FAIL(ObTabletPersister::transform_empty_shell(param, *tmp_tablet, new_tablet_handle))) {
    } else if (FALSE_IT(time_guard.click("Transform"))) {
    } else {
      CatalogChangeGuard catalog_guard(catalog_revision_);
      if (OB_FAIL(safe_update_cas_empty_shell(key, old_tablet_handle, new_tablet_handle, time_guard))) {
      }
    }
    if (OB_SUCC(ret)) {
      ls_->get_tablet_gc_handler()->set_tablet_gc_trigger();
      LOG_INFO("succeeded to build empty shell tablet", K(ret), K(key), K(disk_addr));
    }
  }
  return ret;
}

int ObLSTabletService::update_medium_compaction_info(
    const common::ObTabletID &tablet_id,
    ObTabletHandle &handle)
{
  int ret = OB_SUCCESS;
  common::ObArenaAllocator allocator(common::ObMemAttr("UpMeidumCom"));
  ObTabletHandle old_tablet_handle;
  ObTimeGuard time_guard("ObLSTabletService::update_medium_compaction_info", 1_s);
  ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
  time_guard.click("Lock");

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(direct_get_tablet(tablet_id, old_tablet_handle))) {
  } else if (old_tablet_handle.get_obj()->is_empty_shell()) {
    handle = old_tablet_handle;
    LOG_INFO("old tablet is empty shell tablet, should skip this operation", K(ret), "old_tablet", old_tablet_handle.get_obj());
  } else {
    time_guard.click("GetTablet");
    ObTabletHandle tmp_tablet_hdl;
    ObTabletHandle new_tablet_hdl;
    ObTablet *tmp_tablet = nullptr;
    ObTablet *old_tablet = old_tablet_handle.get_obj();
    const ObTabletMapKey key(tablet_id);
    ObMetaDiskAddr disk_addr;
    const ObTabletPersisterParam param(tablet_id);

    if (OB_FAIL(ObTabletCreateDeleteHelper::acquire_tmp_tablet(key, allocator, tmp_tablet_hdl))) {
      if (OB_ENTRY_NOT_EXIST == ret) {
        ret = OB_TABLET_NOT_EXIST;
      } else {
      }
    } else if (FALSE_IT(tmp_tablet = tmp_tablet_hdl.get_obj())) {
    } else if (OB_FAIL(tmp_tablet->init_with_update_medium_info(allocator, *old_tablet, true/*clear_wait_check_flag*/))) {
    } else if (FALSE_IT(time_guard.click("InitNew"))) {
    } else if (OB_FAIL(ObTabletPersister::persist_and_transform_tablet(param, *tmp_tablet, new_tablet_hdl,
                   old_tablet_handle.get_obj()->get_tablet_addr().is_local()))) {
    } else if (FALSE_IT(disk_addr = new_tablet_hdl.get_obj()->tablet_addr_)) {
    } else if (OB_FAIL(safe_update_cas_tablet(key, disk_addr, old_tablet_handle, new_tablet_hdl, time_guard))) {
    } else {
      handle = new_tablet_hdl;
    }
  }
  return ret;
}

int ObLSTabletService::build_new_tablet_from_mds_table(
    compaction::ObTabletMergeCtx &ctx,
    const common::ObTabletID &tablet_id,
    const ObTableHandleV2 &mds_mini_sstable_handle,
    const share::SCN &flush_scn,
    ObTabletHandle &handle)
{
  int ret = OB_SUCCESS;
  common::ObArenaAllocator allocator(common::ObMemAttr("BuildMSD"));
  const ObTabletMapKey key(tablet_id);
  ObTabletHandle old_tablet_hdl;
  ObTabletHandle tablet_for_mds_dump_handle;
  ObTabletHandle tmp_tablet_hdl;
  ObTabletHandle new_tablet_handle;
  const blocksstable::ObSSTable *mds_sstable = nullptr;
  ObTimeGuard time_guard("ObLSTabletService::build_new_tablet_from_mds_table_with_mini", 30_ms);

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObTabletCreateDeleteHelper::acquire_tmp_tablet(key, allocator, tmp_tablet_hdl))) {
    if (OB_ENTRY_NOT_EXIST == ret) {
      ret = OB_TABLET_NOT_EXIST;
    } else {
    }
  } else {
    time_guard.click("Acquire");
    if (OB_FAIL(direct_get_tablet(tablet_id, tablet_for_mds_dump_handle))) {
    } else if (OB_ISNULL(tablet_for_mds_dump_handle.get_obj())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (tablet_for_mds_dump_handle.get_obj()->is_empty_shell()) {
      handle = tablet_for_mds_dump_handle;
      LOG_INFO("mds tablet is empty shell tablet, should skip mds table dump operation", K(ret),
          "mds tablet", *tablet_for_mds_dump_handle.get_obj());
    } else if (OB_FAIL(mds_mini_sstable_handle.get_sstable(mds_sstable))) {
    } else {
      ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
      time_guard.click("Lock");
      if (OB_FAIL(direct_get_tablet(tablet_id, old_tablet_hdl))) {
      } else if (OB_ISNULL(old_tablet_hdl.get_obj())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (old_tablet_hdl.get_obj()->is_empty_shell()) {
        handle = old_tablet_hdl;
        LOG_INFO("old tablet is empty shell tablet, should skip mds table dump operation", K(ret),
            "old tablet", *old_tablet_hdl.get_obj());
      } else {
        time_guard.click("GetOldTablet");
        ObTablet *old_tablet = old_tablet_hdl.get_obj();
        ObTablet *tmp_tablet = tmp_tablet_hdl.get_obj();
        ObMetaDiskAddr disk_addr;
        const ObTabletPersisterParam param(tablet_id);
        ObUpdateTableStoreParam mds_param(ctx.static_param_.version_range_.snapshot_version_,
                                          1/*multi_version_start*/,
                                          ObMdsSchemaHelper::get_instance().get_storage_schema(),
                                          mds_sstable,
                                          false/*allow_duplicate_sstable*/);
        if (OB_FAIL(mds_param.init_with_compaction_info(
          ObCompactionTableStoreParam(ctx.get_merge_type(), mds_sstable->get_end_scn()/*clog_checkpoint_scn*/, false/*need_report*/, false/*has_truncate_info*/)))) {
        } else if (OB_FAIL(tmp_tablet->init_with_mds_sstable(allocator, *old_tablet, flush_scn, mds_param))) {
        } else if (FALSE_IT(time_guard.click("InitTablet"))) {
        } else if (OB_FAIL(ObTabletPersister::persist_and_transform_tablet(param, *tmp_tablet, new_tablet_handle,
                   old_tablet_hdl.get_obj()->get_tablet_addr().is_local()))) {
        } else if (FALSE_IT(time_guard.click("Persist"))) {
        } else if (FALSE_IT(disk_addr = new_tablet_handle.get_obj()->tablet_addr_)) {
        } else if (OB_FAIL(safe_update_cas_tablet(key, disk_addr, old_tablet_hdl, new_tablet_handle, time_guard))) {
        } else {
          time_guard.click("SafeCAS");
          handle = new_tablet_handle;
          LOG_INFO("succeeded to build new tablet with mds mini sstable",
              K(ret), K(key), K(disk_addr), K(new_tablet_handle), K(flush_scn), KP(mds_sstable));
        }
      }
    }
  }

  return ret;
}

int ObLSTabletService::update_tablet_release_memtable_for_offline(
    const common::ObTabletID &tablet_id,
    const SCN scn)
{
  int ret = OB_SUCCESS;
  const ObTabletMapKey key(tablet_id);
  ObTabletHandle tablet_handle;
  ObTablet *tablet = nullptr;
  ObTimeGuard time_guard("ObLSTabletService::update_tablet_release_memtable", 1_s);
  ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
  time_guard.click("Lock");
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid() || !scn.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObTabletCreateDeleteHelper::get_tablet(key, tablet_handle))) {
  } else if (OB_ISNULL(tablet = tablet_handle.get_obj())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (tablet->is_empty_shell()) {
    //do nothing
  } else {
    time_guard.click("get_tablet");
    ObITable *table = nullptr;
    ObTableStoreIterator iter;
    const bool is_from_buf_pool = nullptr == tablet_handle.get_obj()->get_allocator();
    if (is_from_buf_pool) {
      ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();
      ObTabletHandle new_tablet_handle;
      ObUpdateTabletPointerParam param;
      const ObTabletPersisterParam persist_param(tablet_id);
      if (OB_FAIL(ObTabletPersister::copy_from_old_tablet(persist_param, *tablet, new_tablet_handle))) {
      } else if (FALSE_IT(time_guard.click("CpTablet"))) {
      } else if (OB_FAIL(new_tablet_handle.get_obj()->rebuild_memtables(scn))) {
      } else if (OB_FAIL(new_tablet_handle.get_obj()->get_updating_tablet_pointer_param(param,
              false/*update tablet attr*/))) {
      } else if (OB_FAIL(t3m->compare_and_swap_tablet(key, tablet_handle, new_tablet_handle, param))) {
      } else {
        time_guard.click("CASwap");
        LOG_INFO("succeeded to copy tablet to release memtable", K(ret), K(key), K(tablet_handle), K(new_tablet_handle));
      }
    } else if (OB_UNLIKELY(!tablet->get_tablet_addr().is_memory())) {
      ret = OB_NOT_SUPPORTED;
      LOG_ERROR("This tablet is full tablet, but its addr isn't memory", K(ret), KPC(tablet));
    } else if (OB_FAIL(tablet->get_all_sstables(iter))) {
    } else if (1 == iter.count() && OB_FAIL(iter.get_next(table))) {
    } else if (OB_UNLIKELY(iter.count() > 1)
               || (OB_NOT_NULL(table) && (!table->is_sstable()
                                          || static_cast<ObSSTable *>(table)->get_data_macro_block_count() != 0))) {
      ret = OB_NOT_SUPPORTED;
      LOG_ERROR("This tablet is full tablet, but all of its sstables isn't only one empty major",
          K(ret), K(iter), KPC(table));
    } else if (OB_FAIL(tablet_handle.get_obj()->wait_release_memtables())) {
    } else if (OB_FAIL(inner_remove_tablet(tablet_id))) {
    } else {
      time_guard.click("RmTablet");
    }
  }
  return ret;
}

int ObLSTabletService::ObUpdateDDLCommitSCN::modify_tablet_meta(ObTabletMeta &meta)
{
  int ret = OB_SUCCESS;
  if (!ddl_commit_scn_.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (meta.ddl_commit_scn_.is_valid_and_not_min() && ddl_commit_scn_ != meta.ddl_commit_scn_) {
    ret = OB_ERR_SYS;
    LOG_WARN("ddl commit scn already set", K(ret), K(meta), K(ddl_commit_scn_));
  } else {
    meta.ddl_commit_scn_ = ddl_commit_scn_;
  }
  return ret;
}

int ObLSTabletService::update_tablet_ddl_commit_scn(
    const common::ObTabletID &tablet_id,
    const SCN ddl_commit_scn)
{
  int ret = OB_SUCCESS;
  const ObTabletMapKey key(tablet_id);
  ObTabletHandle old_handle;
  ObTimeGuard time_guard("ObLSTabletService::update_tablet_ddl_commit_scn", 1_s);
  ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
  time_guard.click("Lock");
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid() || !ddl_commit_scn.is_valid_and_not_min())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObTabletCreateDeleteHelper::get_tablet(key, old_handle))) {
  } else {
    time_guard.click("get_tablet");
    ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();
    ObMetaDiskAddr disk_addr;
    ObUpdateDDLCommitSCN modifier(ddl_commit_scn);
    ObUpdateTabletPointerParam param;
    ObTabletHandle new_handle;
    const ObTablet &old_tablet = *old_handle.get_obj();
    const ObTabletPersisterParam persist_param(tablet_id);

    if (OB_FAIL(ObTabletPersister::persist_and_transform_only_tablet_meta(persist_param, old_tablet, modifier, new_handle))) {
    } else if (FALSE_IT(time_guard.click("Persist"))) {
    } else if (FALSE_IT(disk_addr = new_handle.get_obj()->tablet_addr_)) {
    } else if (OB_FAIL(safe_update_cas_tablet(key, disk_addr, old_handle, new_handle, time_guard))) {
    } else {
      LOG_INFO("succeeded to update tablet ddl commit scn", K(ret), K(key), K(disk_addr), K(old_handle),
          K(new_handle), K(ddl_commit_scn), K(time_guard));
    }
  }
  return ret;
}

int ObLSTabletService::update_tablet_report_status(const common::ObTabletID &tablet_id)
{
  int ret = OB_SUCCESS;
  ObTabletHandle tablet_handle;
  ObTimeGuard time_guard("ObLSTabletService::update_tablet_report_status", 1_s);
  ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
  time_guard.click("Lock");

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(direct_get_tablet(tablet_id, tablet_handle))) {
  } else if (tablet_handle.get_obj()->is_empty_shell()) {
    LOG_INFO("old tablet is empty shell tablet, should skip this operation", K(ret), "old_tablet", tablet_handle.get_obj());
  } else {
    time_guard.click("GetTablet");
    ObMetaDiskAddr disk_addr;
    const ObTabletMapKey key(tablet_id);
    ObTablet *tablet = tablet_handle.get_obj();
    ObTabletHandle new_tablet_handle;
    bool need_report = true;

    if (tablet->tablet_meta_.report_status_.need_report()) {
      tablet->tablet_meta_.report_status_.cur_report_version_ = tablet->tablet_meta_.report_status_.merge_snapshot_version_;
    } else {
      need_report = false;
      FLOG_INFO("tablet doesn't need to report", K(ret), K(tablet_id));
    }

    if (need_report) {
      const ObTabletPersisterParam param(tablet_id);
      if (OB_FAIL(ObTabletPersister::persist_and_transform_tablet(param, *tablet, new_tablet_handle))) {
      } else if (FALSE_IT(time_guard.click("Persist"))) {
      } else if (FALSE_IT(disk_addr = new_tablet_handle.get_obj()->tablet_addr_)) {
      } else if (OB_FAIL(safe_update_cas_tablet(key, disk_addr, tablet_handle, new_tablet_handle, time_guard))) {
      } else {
        LOG_INFO("succeeded to build new tablet", K(ret), K(key), K(disk_addr), K(tablet_handle));
      }
    }
  }
  return ret;
}

int ObLSTabletService::update_tablet_snapshot_version(
    const common::ObTabletID &tablet_id,
    const int64_t snapshot_version)
{
  int ret = OB_SUCCESS;
  common::ObArenaAllocator allocator(common::ObMemAttr("UTabletSnapVer"));
  ObTabletHandle old_tablet_handle;
  ObTimeGuard time_guard("ObLSTabletService::update_tablet_snapshot_version", 1_s);
  ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
  time_guard.click("Lock");

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid() || 0 >= snapshot_version)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(direct_get_tablet(tablet_id, old_tablet_handle))) {
  } else {
    time_guard.click("GetTablet");

    ObTabletHandle tmp_tablet_hdl;
    ObTabletHandle new_tablet_hdl;
    ObTablet *tmp_tablet = nullptr;
    ObTablet *old_tablet = old_tablet_handle.get_obj();
    const ObTabletMapKey key(tablet_id);
    ObMetaDiskAddr disk_addr;
    const ObTabletPersisterParam param(tablet_id);
    if (OB_FAIL(ObTabletCreateDeleteHelper::acquire_tmp_tablet(key, allocator, tmp_tablet_hdl))) {
      if (OB_ENTRY_NOT_EXIST == ret) {
        ret = OB_TABLET_NOT_EXIST;
      } else {
      }
    } else if (FALSE_IT(tmp_tablet = tmp_tablet_hdl.get_obj())) {
    } else if (OB_FAIL(tmp_tablet->init_with_updated_members(allocator, *old_tablet, snapshot_version))) {
    } else if (FALSE_IT(time_guard.click("InitNew"))) {
    } else if (OB_FAIL(ObTabletPersister::persist_and_transform_tablet(param, *tmp_tablet, new_tablet_hdl,
                   old_tablet_handle.get_obj()->get_tablet_addr().is_local()))) {
    } else if (FALSE_IT(disk_addr = new_tablet_hdl.get_obj()->tablet_addr_)) {
    } else if (OB_FAIL(safe_update_cas_tablet(key, disk_addr, old_tablet_handle, new_tablet_hdl, time_guard))) {
    }
  }
  return ret;
}

int ObLSTabletService::update_tablet_restore_status(
    const common::ObTabletID &tablet_id,
    const ObTabletRestoreStatus::STATUS &restore_status)
{
  int ret = OB_SUCCESS;
  ObTabletHandle tablet_handle;
  ObTabletRestoreStatus::STATUS current_status = ObTabletRestoreStatus::RESTORE_STATUS_MAX;
  bool can_change = false;

  ObTimeGuard time_guard("ObLSTabletService::update_tablet_restore_status", 1_s);
  ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
  time_guard.click("Lock");
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid())
      || OB_UNLIKELY(!ObTabletRestoreStatus::is_valid(restore_status))) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(direct_get_tablet(tablet_id, tablet_handle))) {
  } else if (tablet_handle.get_obj()->is_empty_shell()) {
    LOG_INFO("old tablet is empty shell tablet, should skip this operation", K(ret), "old_tablet", tablet_handle.get_obj());
  } else {
    time_guard.click("GetTablet");
    ObMetaDiskAddr disk_addr;
    const ObTabletMapKey key(tablet_id);
    ObTablet *tablet = tablet_handle.get_obj();
    ObTabletHandle new_tablet_handle;
    if (OB_FAIL(tablet->tablet_meta_.local_status_.get_restore_status(current_status))) {
    } else if (OB_FAIL(ObTabletRestoreStatus::check_can_change_status(current_status, restore_status, can_change))) {
    } else if (!can_change) {
      ret = OB_ERR_UNEXPECTED;
      LOG_ERROR("can not change restore status", K(ret), K(current_status), K(restore_status), KPC(tablet));
    } else if (OB_FAIL(tablet->tablet_meta_.local_status_.set_restore_status(restore_status))) {
    } else {
      // TODO(jiahua.cjh) move check valid to tablet init after generate new version tablet.
      const ObTabletPersisterParam param(tablet_id);
      if (OB_FAIL(tablet->check_valid())) {
      } else if (OB_FAIL(ObTabletPersister::persist_and_transform_tablet(param, *tablet, new_tablet_handle))) {
      } else if (FALSE_IT(time_guard.click("Persist"))) {
      } else if (FALSE_IT(disk_addr = new_tablet_handle.get_obj()->tablet_addr_)) {
      } else if (OB_FAIL(safe_update_cas_tablet(key, disk_addr, tablet_handle, new_tablet_handle, time_guard))) {
      } else {
        LOG_INFO("succeeded to build new tablet", K(ret), K(key), K(disk_addr), K(restore_status), K(tablet_handle));
      }

      if (OB_FAIL(ret)) {
        int tmp_ret = OB_SUCCESS;
        if (OB_SUCCESS != (tmp_ret = tablet->tablet_meta_.local_status_.set_restore_status(current_status))) {
          LOG_ERROR("failed to set restore status", K(tmp_ret), K(current_status), KPC(tablet));
          ob_abort();
        }
      }
    }
  }
  return ret;
}

int ObLSTabletService::replay_create_tablet(
    const ObMetaDiskAddr &disk_addr,
    const char *buf,
    const int64_t buf_len,
    const ObTabletID &tablet_id)
{
  int ret = OB_SUCCESS;
  bool b_exist = false;
  ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();
  ObFreezer *freezer = ls_->get_freezer();
  common::ObArenaAllocator allocator(common::ObMemAttr("ReplayCreate"));
  ObTabletHandle tablet_hdl;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(has_tablet(tablet_id, b_exist))) {
  } else if (b_exist) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("restart replay tablet should not exist", K(ret), K(tablet_id));
  } else {
    ObTimeGuard time_guard("ObLSTabletService::replay_create_tablet", 1_s);
    const ObTabletMapKey key(tablet_id);
    ObTablet *tablet = nullptr;
    int64_t pos = 0;
    ObMetaDiskAddr old_addr;
    ObTabletPoolType pool_type(ObTabletPoolType::TP_MAX);
    int64_t try_cache_size = 0;
    ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
    time_guard.click("Lock");
    if (OB_FAIL(ObTabletCreateDeleteHelper::create_tmp_tablet(key, allocator, *ls_, tablet_hdl))) {
    } else if (FALSE_IT(tablet = tablet_hdl.get_obj())) {
    } else if (FALSE_IT(tablet->tablet_addr_ = disk_addr)) {
    } else if (OB_FAIL(t3m->get_tablet_addr(key, old_addr))) {
    } else if (OB_FAIL(tablet->deserialize_for_replay(allocator, buf, buf_len, pos))) {
    } else if (FALSE_IT(time_guard.click("Deserialize"))) {
    } else if (OB_FAIL(tablet->init_shared_params(tablet_id))) {
    } else if (OB_FAIL(tablet_id_set_.set(tablet_id))) {
    } else {
      if (tablet->is_empty_shell()) {
        pool_type = ObTabletPoolType::TP_NORMAL;
      } else {
        try_cache_size = tablet->get_try_cache_size();
        if (try_cache_size > ObStorageMetaMemMgr::NORMAL_TABLET_POOL_SIZE) {
          pool_type = ObTabletPoolType::TP_LARGE;
        } else {
          pool_type = ObTabletPoolType::TP_NORMAL;
        }
      }
    }

    if (OB_FAIL(ret)) {
      // do nothing
    } else if (OB_FAIL(t3m->compare_and_swap_tablet(
        key, old_addr,
        disk_addr,
        pool_type,
        true /* set tablet pool */,
        tablet->block_group_))) {
    } else if (FALSE_IT(time_guard.click("CASwap"))) {
    } else if (OB_FAIL(tablet->check_and_set_initial_state())) {
    } else if (OB_FAIL(tablet->start_direct_load_task_if_need())) {
    } else if (tablet->block_group_) {
      ret = STORAGE_META_SERVICE.register_recovered_tablet(*tablet);
    }

    if (OB_SUCC(ret)) {
    } else {
      int tmp_ret = OB_SUCCESS;
      if (OB_TMP_FAIL(rollback_remove_tablet_without_lock(tablet_id))) {
      }
    }
  }
  return ret;
}

int ObLSTabletService::get_tablet_with_timeout(
    const common::ObTabletID &tablet_id,
    ObTabletHandle &handle,
    const int64_t retry_timeout_us,
    const ObMDSGetTabletMode mode,
    const share::SCN &snapshot)
{
  int ret = OB_SUCCESS;
  const ObTabletMapKey key(tablet_id);
  const int64_t timeout_step_us = 10_s;
  const int64_t snapshot_version = snapshot.get_val_for_tx();

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid()
      || mode < ObMDSGetTabletMode::READ_ALL_COMMITED)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObTabletCreateDeleteHelper::check_and_get_tablet(key, handle, timeout_step_us, mode, snapshot_version))) {
    while (OB_ALLOCATE_MEMORY_FAILED == ret && ObClockGenerator::getClock() < retry_timeout_us) {
      ret = ObTabletCreateDeleteHelper::check_and_get_tablet(key, handle, timeout_step_us, mode, snapshot_version);
    }
    if (OB_ALLOCATE_MEMORY_FAILED == ret) {
      ret = OB_TIMEOUT;
      LOG_WARN("get tablet timeout", K(ret), K(retry_timeout_us), K(ObTimeUtil::current_time()), K(mode));
    }
  }
  return ret;
}

int ObLSTabletService::direct_get_tablet(const common::ObTabletID &tablet_id, ObTabletHandle &handle)
{
  int ret = OB_SUCCESS;
  const ObTabletMapKey key(tablet_id);

  if (OB_FAIL(ObTabletCreateDeleteHelper::get_tablet(key, handle))) {
    if (OB_TABLET_NOT_EXIST != ret) {
    }
  }

  return ret;
}

int ObLSTabletService::inner_table_scan(
    ObTabletHandle &tablet_handle,
    ObTableScanIterator &iter,
    ObTableScanParam &param)
{
  // NOTICE: ObTableScanParam for_update_ param is ignored here,
  // upper layer will handle it, so here for_update_ is always false
  int ret = OB_SUCCESS;
  ObStoreCtx &store_ctx = iter.get_ctx_guard().get_store_ctx();
  if (OB_UNLIKELY(!tablet_handle.is_valid()) || OB_UNLIKELY(!param.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (param.fb_snapshot_.is_min()) {
    ret = OB_SNAPSHOT_DISCARDED;
  } else {
    const int64_t snapshot_version = store_ctx.get_snapshot_version().get_val_for_tx();
    const int64_t current_time = ObClockGenerator::getClock();
    const int64_t timeout = param.timeout_ - current_time;
    if (OB_UNLIKELY(timeout <= 0)) {
      ret = OB_TIMEOUT;
    } else if (OB_FAIL(tablet_handle.get_obj()->check_snapshot_readable_with_cache(snapshot_version, param.schema_version_, timeout))) {
    } else if (param.need_switch_param_) {
      if (OB_FAIL(iter.switch_param(param, tablet_handle))) {
      }
    } else if (OB_FAIL(iter.init(param, tablet_handle))) {
    }
  }

  if (OB_FAIL(ret)) {
  }

  return ret;
}

int ObLSTabletService::has_tablet(
    const common::ObTabletID &tablet_id,
    bool &b_exist)
{
  int ret = OB_SUCCESS;
  b_exist = false;
  const ObTabletMapKey key(tablet_id);
  ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();

  if (OB_FAIL(t3m->has_tablet(key, b_exist))) {
  }

  return ret;
}

int ObLSTabletService::create_tablet(
    const common::ObTabletID &tablet_id,
    const common::ObTabletID &data_tablet_id,
    const share::SCN &create_scn,
    const int64_t snapshot_version,
    const ObCreateTabletSchema &create_tablet_schema,
    const bool need_create_empty_major_sstable,
    const share::SCN &clog_checkpoint_scn,
    const share::SCN &mds_checkpoint_scn,
    const storage::ObTabletMdsUserDataType &create_type,
    const bool micro_index_clustered,
    const uint64_t data_format_version,
    ObTabletHandle &tablet_handle,
    const share::ObForkTabletInfo &fork_info)
{
  int ret = OB_SUCCESS;
  UNUSED(data_format_version);
  common::ObArenaAllocator tmp_allocator(common::ObMemAttr("CreateTab"));
  common::ObArenaAllocator *allocator = nullptr;
  ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();
  const ObTabletMapKey key(tablet_id);
  ObTablet *tablet = nullptr;
  ObFreezer *freezer = ls_->get_freezer();
  tablet_handle.reset();

  ObUpdateTabletPointerParam param;
  ObBucketHashWLockGuard lock_guard(bucket_lock_, key.tablet_id_.hash());
  CatalogChangeGuard catalog_guard(catalog_revision_);
  if (OB_FAIL(ObTabletCreateDeleteHelper::create_msd_tablet(key, tablet_handle))) {
  } else if (OB_ISNULL(tablet = tablet_handle.get_obj())
      || OB_ISNULL(allocator = tablet_handle.get_allocator())) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("new tablet is null", K(ret), KP(tablet), KP(allocator), K(tablet_handle));
  } else if (OB_FAIL(tablet->init_for_first_time_creation(*allocator, tablet_id, data_tablet_id,
      create_scn, snapshot_version, create_tablet_schema, need_create_empty_major_sstable, clog_checkpoint_scn, create_scn,
      micro_index_clustered, freezer, fork_info))) {
  } else if (OB_FAIL(tablet->get_updating_tablet_pointer_param(param))) {
  } else if (OB_FAIL(t3m->compare_and_swap_tablet(key, tablet_handle, tablet_handle, param))) {
  } else if (OB_FAIL(tablet_id_set_.set(tablet_id))) {
  } else {
    report_tablet_to_rs(tablet_id);
  }

  if (OB_SUCC(ret)) {
    LOG_INFO("succeed to create tablet", K(ret), K(tablet_id));
  } else {
    int tmp_ret = OB_SUCCESS;
    if (OB_TMP_FAIL(rollback_remove_tablet_without_lock(tablet_id))) {
    }
  }

  return ret;
}

int ObLSTabletService::replace_tablet_for_physical_restore(
    const ObTabletMeta &tablet_meta,
    const ObStorageSchema &storage_schema,
    bool native_storage)
{
  int ret = OB_SUCCESS;
  const ObTabletID tablet_id = tablet_meta.tablet_id_;
  const ObTabletMapKey key(tablet_id);
  ObTimeGuard time_guard("PhysicalRestoreTablet", 1_s);
  ObArenaAllocator allocator(common::ObMemAttr("PhyRstTablet"));
  ObTabletHandle old_tablet_handle;
  ObTabletHandle tmp_tablet_handle;
  ObTabletHandle new_tablet_handle;
  ObMetaDiskAddr disk_addr;
  bool tablet_exists = false;

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_meta.is_valid() || !storage_schema.is_valid()
      || tablet_meta.is_empty_shell_)) {
    ret = OB_INVALID_ARGUMENT;
    LOG_WARN("invalid physical restore tablet", K(ret), K(tablet_meta), K(storage_schema));
  } else {
    ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
    const ObTabletPersisterParam persist_param(tablet_id);
    if (OB_FAIL(has_tablet(tablet_id, tablet_exists))) {
      LOG_WARN("failed to check restore tablet existence", K(ret), K(tablet_id));
    } else if (tablet_exists && native_storage) {
      ret = OB_STATE_NOT_MATCH;
    } else if (tablet_exists && OB_FAIL(direct_get_tablet(tablet_id, old_tablet_handle))) {
      LOG_WARN("failed to get existing restore tablet", K(ret), K(tablet_id));
    } else if (OB_FAIL(ObTabletCreateDeleteHelper::create_tmp_tablet(
                   key, allocator, *ls_, tmp_tablet_handle))) {
      LOG_WARN("failed to create temporary restore tablet", K(ret), K(tablet_id));
    } else if (OB_FAIL(tmp_tablet_handle.get_obj()->init_for_physical_restore(
                   allocator, tablet_meta, storage_schema))) {
      LOG_WARN("failed to init temporary restore tablet", K(ret), K(tablet_id));
    } else if (OB_FAIL(ObTabletPersister::persist_and_transform_tablet(
                   persist_param, *tmp_tablet_handle.get_obj(), new_tablet_handle, native_storage))) {
      LOG_WARN("failed to persist restore tablet", K(ret), K(tablet_id));
    } else if (FALSE_IT(disk_addr = new_tablet_handle.get_obj()->get_tablet_addr())) {
    } else if (tablet_exists && OB_FAIL(safe_update_cas_tablet(
                   key, disk_addr, old_tablet_handle, new_tablet_handle, time_guard))) {
      LOG_WARN("failed to replace restore tablet", K(ret), K(tablet_id), K(disk_addr));
    } else if (!tablet_exists && OB_FAIL(safe_create_cas_tablet(
                   tablet_id, disk_addr, new_tablet_handle, time_guard, native_storage))) {
      LOG_WARN("failed to install restore tablet", K(ret), K(tablet_id), K(disk_addr));
    } else {
      LOG_INFO("installed tablet for physical restore", K(tablet_id), K(tablet_exists));
    }
  }
  return ret;
}

int ObLSTabletService::install_tablet_removal(const ObTabletID &tablet_id, const SCN &scn)
{
  if (!is_inited_) {
    return OB_NOT_INIT;
  }
  if (!tablet_id.is_valid() || tablet_id.is_ls_inner_tablet() || !scn.is_valid_and_not_min()) {
    return OB_INVALID_ARGUMENT;
  }

  const ObTabletMapKey key(tablet_id);
  ObTimeGuard time_guard("InstallTabletRemoval", 1_s);
  ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
  ObTabletHandle old_handle;
  int ret = direct_get_tablet(tablet_id, old_handle);
  if (ret == OB_TABLET_NOT_EXIST && scn <= ls_->get_tablet_change_checkpoint_scn()) {
    return OB_SUCCESS;
  }
  if (ret != OB_SUCCESS) {
    return ret;
  }
  const auto &tablet = *old_handle.get_obj();
  const auto &meta = tablet.get_tablet_meta();
  const auto &status = meta.last_persisted_committed_tablet_status_;
  if (status.delete_commit_scn_ == scn && status.tablet_status_.is_deleted_for_gc()) {
    return OB_SUCCESS;
  }
  if (!tablet.get_tablet_addr().is_disked() || status.tablet_status_ != ObTabletStatus::NORMAL
      || !status.create_commit_scn_.is_valid_and_not_min() || status.create_commit_scn_ >= scn
      || meta.mds_checkpoint_scn_ >= scn) {
    return OB_STATE_NOT_MATCH;
  }

  class SetDeleted final : public ObITabletMetaModifier
  {
  public:
    explicit SetDeleted(const SCN &version) : version_(version) {}
    int modify_tablet_meta(ObTabletMeta &meta) override
    {
      auto &status = meta.last_persisted_committed_tablet_status_;
      status.tablet_status_ = ObTabletStatus::DELETED;
      status.data_type_ = ObTabletMdsUserDataType::REMOVE_TABLET;
      status.delete_commit_scn_ = version_;
      status.delete_commit_version_ = version_.get_val_for_tx();
      return OB_SUCCESS;
    }
  private:
    const SCN version_;
  } modifier(scn);
  ObTabletHandle installed;
  if (OB_FAIL(ObTabletPersister::persist_and_transform_only_tablet_meta(
      ObTabletPersisterParam(tablet_id), tablet, modifier, installed))) {
  } else if (OB_FAIL(safe_update_cas_tablet(
      key, installed.get_obj()->get_tablet_addr(), old_handle, installed, time_guard))) {
  } else {
    ls_->get_tablet_empty_shell_handler()->set_empty_shell_trigger(true);
  }
  return ret;
}

int ObLSTabletService::install_committed_tablet(
    const ObTabletID &tablet_id,
    const ObTabletID &data_tablet_id,
    const LobTabletBinding &binding,
    const share::SCN &create_scn,
    const int64_t snapshot_version,
    const ObCreateTabletSchema &create_tablet_schema,
    const bool need_create_empty_major_sstable,
    const share::SCN &clog_checkpoint_scn,
    const bool micro_index_clustered,
    const share::ObForkTabletInfo &fork_info, const bool native_storage, const bool rebuild_rows)
{
  if (!is_inited_) {
    return OB_NOT_INIT;
  }
  if (!tablet_id.is_valid() || tablet_id.is_ls_inner_tablet()
      || !data_tablet_id.is_valid() || data_tablet_id.is_ls_inner_tablet()
      || !create_scn.is_valid_and_not_min()) {
    return OB_INVALID_ARGUMENT;
  }
  return persist_new_tablet(tablet_id, data_tablet_id, binding, create_scn, snapshot_version, create_tablet_schema,
                            need_create_empty_major_sstable, clog_checkpoint_scn, micro_index_clustered,
                            fork_info, native_storage, rebuild_rows);
}

int ObLSTabletService::persist_new_tablet(
    const ObTabletID &tablet_id,
    const ObTabletID &data_tablet_id,
    const LobTabletBinding &binding,
    const share::SCN &create_scn,
    const int64_t snapshot_version,
    const ObCreateTabletSchema &create_tablet_schema,
    const bool need_create_empty_major_sstable,
    const share::SCN &clog_checkpoint_scn,
    const bool micro_index_clustered,
    const share::ObForkTabletInfo &fork_info, const bool native_storage, const bool rebuild_rows)
{
  int ret = OB_SUCCESS;
  if (native_storage && fork_info.is_valid() && !fork_info.is_complete()) {
    return OB_NOT_SUPPORTED;
  }
  ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
  bool exists = false;
  if (OB_FAIL(has_tablet(tablet_id, exists))) {
    return ret;
  }
  if (exists) {
    ObTabletHandle existing;
    if (OB_FAIL(direct_get_tablet(tablet_id, existing))) {
    } else {
      const auto &tablet = *existing.get_obj();
      const auto &meta = tablet.get_tablet_meta();
      const auto &status = meta.last_persisted_committed_tablet_status_;
      // The Tablet root can already record deletion while the WAL still retains creation.
      const bool retired = tablet.is_empty_shell() && status.tablet_status_.is_deleted_for_gc()
          && status.delete_commit_scn_.is_valid_and_not_min() && status.delete_commit_scn_ > create_scn
          && meta.mds_checkpoint_scn_ >= status.delete_commit_scn_;
      const auto &existing_fork = meta.fork_info_;
      const bool same_fork = !fork_info.is_valid() ? !existing_fork.is_valid()
          : existing_fork.is_valid()
              && existing_fork.get_fork_src_tablet_id() == fork_info.get_fork_src_tablet_id()
              && existing_fork.get_fork_snapshot_version() == fork_info.get_fork_snapshot_version();
      // Creation is persisted in the Tablet root. A fork starts its MDS
      // stream at the minimum SCN even when that root already exists.
      if ((!tablet.get_tablet_addr().is_disked() && !retired) || (!retired && !same_fork)
          || meta.create_scn_ != create_scn || status.create_commit_scn_ != create_scn
          || meta.data_tablet_id_ != data_tablet_id || !(meta.initial_lob_binding_ == binding)) {
        ret = OB_STATE_NOT_MATCH;
        LOG_WARN("durable tablet does not match its create record", K(ret), K(tablet_id),
                 K(data_tablet_id), K(create_scn), K(meta), K(retired));
      } else if (native_storage || STORAGE_META_SERVICE.may_have_native_tablets()) {
        const tablet_storage_rs::StoreHandle *store = nullptr;
        if (OB_FAIL(STORAGE_META_SERVICE.get_native_row_store(tablet_id, store))) {
        } else if (native_storage != (store != nullptr)) {
          ret = OB_STATE_NOT_MATCH;
        }
      }
    }
    return ret;
  }

  ObArenaAllocator allocator(ObMemAttr("PersistTablet"));
  const ObTabletMapKey key(tablet_id);
  ObTabletHandle tmp_tablet_hdl;
  ObTabletHandle tablet_handle;
  const ObTabletPersisterParam param(tablet_id);
  ObTimeGuard time_guard("ObLSTabletService::persist_new_tablet", 10_ms);
  if (OB_FAIL(ObTabletCreateDeleteHelper::create_tmp_tablet(key, allocator, *ls_, tmp_tablet_hdl))) {
  } else if (OB_FAIL(tmp_tablet_hdl.get_obj()->init_for_first_time_creation(
      allocator, tablet_id, data_tablet_id, create_scn, snapshot_version, create_tablet_schema,
      need_create_empty_major_sstable, clog_checkpoint_scn, create_scn,
      micro_index_clustered, ls_->get_freezer(), fork_info))) {
  } else {
    auto *tablet = tmp_tablet_hdl.get_obj();
    tablet->tablet_meta_.initial_lob_binding_ = binding;
    auto &status = tablet->tablet_meta_.last_persisted_committed_tablet_status_;
    status.tablet_status_ = ObTabletStatus::NORMAL;
    status.data_type_ = ObTabletMdsUserDataType::CREATE_TABLET;
    status.create_commit_scn_ = create_scn;
    status.create_commit_version_ = create_scn.get_val_for_tx();
    if (OB_FAIL(ObTabletPersister::persist_and_transform_tablet(param, *tablet, tablet_handle, native_storage))) {
    } else if (OB_FAIL(safe_create_cas_tablet(
        tablet_id, tablet_handle.get_obj()->get_tablet_addr(), tablet_handle, time_guard, native_storage,
        native_storage && !fork_info.is_valid()
            && ((create_tablet_schema.is_user_data_table() && create_tablet_schema.is_user_hidden_table())
                || (rebuild_rows && create_tablet_schema.is_aux_lob_meta_table())
                || (create_tablet_schema.is_index_table() && !create_tablet_schema.can_read_index()))))) {
    } else {
      report_tablet_to_rs(tablet_id);
    }
  }

  if (OB_FAIL(ret)) {
    int tmp_ret = OB_SUCCESS;
    if (OB_TMP_FAIL(rollback_remove_tablet_without_lock(tablet_id))) {
      LOG_ERROR("failed to remove partial Tablet installation", K(tmp_ret), K(tablet_id));
    }
  }
  return ret;
}

int ObLSTabletService::rollback_remove_tablet(const common::ObTabletID &tablet_id)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
    if (OB_FAIL(rollback_remove_tablet_without_lock(tablet_id))) {
    }
  }
  return ret;
}

int ObLSTabletService::rollback_remove_tablet_without_lock(const common::ObTabletID &tablet_id)
{
  int ret = OB_SUCCESS;
  CatalogChangeGuard catalog_guard(catalog_revision_);
  ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();
  const ObTabletMapKey key(tablet_id);

  if (OB_FAIL(tablet_id_set_.erase(tablet_id))) {
    if (OB_HASH_NOT_EXIST == ret) {
      // tablet id is already erased
      ret = OB_SUCCESS;
    } else {
    }
  }

  if (OB_SUCC(ret)) {
    // loop retry to delete tablet from t3m
    while (OB_FAIL(t3m->del_tablet(key))) {
      if (REACH_TIME_INTERVAL(10_s)) {
        LOG_ERROR("failed to delete tablet from t3m", K(ret), K(tablet_id));
      }
    }
  }

  return ret;
}

// ATTENTION!
// here we pass VALUE rather than REF for tablet id,
// because tablet id may be from iter, which will be reset in function,
// thus tablet id will be invalid
int ObLSTabletService::get_read_tables(
    const common::ObTabletID tablet_id,
    const int64_t timeout_us,
    // snapshot used for get tablet for mds
    const int64_t snapshot_version_for_tablet,
    // snapshot used for filter tables in table_store
    const int64_t snapshot_version_for_tables,
    ObTabletTableIterator &iter,
    const bool allow_no_ready_read)
{
  return inner_get_read_tables(tablet_id, timeout_us, snapshot_version_for_tablet,
      snapshot_version_for_tables, iter, allow_no_ready_read,
      ObMDSGetTabletMode::READ_READABLE_COMMITED);
}

int ObLSTabletService::inner_get_read_tables(
    const common::ObTabletID tablet_id,
    const int64_t timeout_us,
    const int64_t snapshot_version_for_tablet,
    const int64_t snapshot_version_for_tables,
    ObTabletTableIterator &iter,
    const bool allow_no_ready_read,
    const ObMDSGetTabletMode mode)
{
  int ret = OB_SUCCESS;
  ObTabletHandle &handle = iter.tablet_handle_;
  iter.reset();
  ObTabletMapKey key;
  key.tablet_id_ = tablet_id;

  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid() ||
                         snapshot_version_for_tables < 0 ||
                         snapshot_version_for_tablet < 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObTabletCreateDeleteHelper::check_and_get_tablet(key, handle,
      timeout_us,
      mode,
      snapshot_version_for_tablet))) {
    if (OB_TABLET_NOT_EXIST != ret) {
    }
  } else if (OB_UNLIKELY(!handle.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(handle.get_obj()->get_read_tables(snapshot_version_for_tables, iter, allow_no_ready_read))) {
  }
  return ret;
}

int ObLSTabletService::set_tablet_status(
    const common::ObTabletID &tablet_id,
    const ObTabletCreateDeleteMdsUserData &tablet_status,
    mds::MdsCtx &ctx)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid() || !tablet_status.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
    ObTabletHandle tablet_handle;
    if (OB_FAIL(direct_get_tablet(tablet_id, tablet_handle))) {
      if (OB_TABLET_NOT_EXIST == ret) {
        ret = OB_EAGAIN;
      } else {
      }
    } else if (OB_FAIL(tablet_handle.get_obj()->set_tablet_status(tablet_status, ctx))) {
    } else {
      LOG_INFO("succeeded to set tablet status", K(ret), K(tablet_id), K(tablet_status));
    }
  }
  return ret;
}

int ObLSTabletService::replay_set_tablet_status(
    const common::ObTabletID &tablet_id,
    const share::SCN &scn,
    const ObTabletCreateDeleteMdsUserData &tablet_status,
    mds::MdsCtx &ctx)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid() || !tablet_status.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
    ObTabletHandle tablet_handle;
    if (OB_FAIL(direct_get_tablet(tablet_id, tablet_handle))) {
      if (OB_TABLET_NOT_EXIST == ret) {
        ret = OB_EAGAIN;
      } else {
      }
    } else if (OB_FAIL(tablet_handle.get_obj()->replay_set_tablet_status(scn, tablet_status, ctx))) {
    } else {
      LOG_INFO("succeeded to replay set tablet status", K(ret), K(tablet_id), K(scn), K(tablet_status));
    }
  }
  return ret;
}

int ObLSTabletService::set_ddl_complete(
  const common::ObTabletID &tablet_id,
  const mds::DummyKey &key,
  const ObTabletDDLCompleteMdsUserData &ddl_complete,
  mds::MdsCtx &ctx,
  const int64_t timeout_us)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (tablet_id.is_inner_tablet()) {
    /* skip */
  } else {
    ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
    ObTabletHandle tablet_handle;
    if (OB_FAIL(direct_get_tablet(tablet_id, tablet_handle))) {
    } else if (OB_FAIL(tablet_handle.get_obj()->set_ddl_complete(key, ddl_complete, ctx, timeout_us))) {
    } else {
      LOG_INFO("succeeded to set ddl info", K(ret), K(tablet_id), K(key), K(ddl_complete), K(timeout_us));
    }
  }
  return ret;
}

int ObLSTabletService::set_ddl_info(
    const common::ObTabletID &tablet_id,
    const ObTabletBindingMdsUserData &ddl_data,
    mds::MdsCtx &ctx,
    const int64_t timeout_us)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
    ObTabletHandle tablet_handle;
    if (OB_FAIL(direct_get_tablet(tablet_id, tablet_handle))) {
      if (OB_TABLET_NOT_EXIST == ret) {
        ret = OB_EAGAIN;
      } else {
      }
    } else if (OB_FAIL(tablet_handle.get_obj()->set_ddl_info(ddl_data, ctx, timeout_us))) {
    } else {
      LOG_INFO("succeeded to set ddl info", K(ret), K(tablet_id), K(ddl_data), K(timeout_us));
    }
  }
  return ret;
}

int ObLSTabletService::replay_set_ddl_info(
    const common::ObTabletID &tablet_id,
    const share::SCN &scn,
    const ObTabletBindingMdsUserData &ddl_data,
    mds::MdsCtx &ctx)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
    ObTabletHandle tablet_handle;
    if (OB_FAIL(direct_get_tablet(tablet_id, tablet_handle))) {
      if (OB_TABLET_NOT_EXIST == ret) {
        ret = OB_EAGAIN;
      } else {
      }
    } else if (OB_FAIL(tablet_handle.get_obj()->replay_set_ddl_info(scn, ddl_data, ctx))) {
    } else {
      LOG_INFO("succeeded to set ddl info", K(ret), K(tablet_id), K(ddl_data), K(scn));
    }
  }
  return ret;
}

int ObLSTabletService::replay_set_ddl_complete(
    const common::ObTabletID &tablet_id,
    const share::SCN &scn,
    const mds::DummyKey &key,
    const ObTabletDDLCompleteMdsUserData &ddl_data,
    mds::MdsCtx &ctx)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());
    ObTabletHandle tablet_handle;
    if (OB_FAIL(direct_get_tablet(tablet_id, tablet_handle))) {
      if (OB_TABLET_NOT_EXIST == ret) {
        ret = OB_EAGAIN;
      } else {
      }
    } else if (OB_FAIL(tablet_handle.get_obj()->replay_set_ddl_complete(scn, key, ddl_data, ctx))) {
    } else {
      LOG_INFO("succeeded to replay set ddl info", K(ret), K(tablet_id), K(key), K(ddl_data), K(scn));
    }
  }
  return ret;
}

int ObLSTabletService::build_tablet_with_batch_tables(
    const ObTabletID &tablet_id,
  const ObBatchUpdateTableStoreParam &param)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator allocator(common::ObMemAttr("BuildBatchTab"));
  ObMetaDiskAddr disk_addr;
  ObTimeGuard time_guard("ObLSTabletService::build_tablet_with_batch_tables", 1_s);

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(is_stopped_)) {
    ret = OB_NOT_RUNNING;
  } else if (OB_UNLIKELY(!tablet_id.is_valid() || !param.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObTabletHandle old_tablet_handle;
    ObTabletHandle tmp_tablet_handle;
    ObTabletHandle new_tablet_handle;

    ObBucketHashWLockGuard lock_guard(bucket_lock_, tablet_id.hash());

    time_guard.click("Lock");

    if (OB_FAIL(direct_get_tablet(tablet_id, old_tablet_handle))) {
    } else if (old_tablet_handle.get_obj()->is_empty_shell()) {
      LOG_INFO("old tablet is empty shell tablet, should skip this operation", K(ret), "old_tablet", old_tablet_handle.get_obj());
    } else {
      ObTablet *old_tablet = old_tablet_handle.get_obj();
      ObTablet *tmp_tablet = nullptr;
      const ObTabletMapKey key(tablet_id);
      const ObTabletPersisterParam persist_param(tablet_id);

      if (OB_FAIL(ObTabletCreateDeleteHelper::acquire_tmp_tablet(key, allocator, tmp_tablet_handle))) {
      } else if (FALSE_IT(tmp_tablet = tmp_tablet_handle.get_obj())) {
      } else if (OB_FAIL(tmp_tablet->init_for_sstable_replace(allocator, param, *old_tablet))) {
      } else if (FALSE_IT(time_guard.click("InitTablet"))) {
      } else if (OB_FAIL(ObTabletPersister::persist_and_transform_tablet(persist_param, *tmp_tablet, new_tablet_handle,
                   old_tablet_handle.get_obj()->get_tablet_addr().is_local()))) {
      } else if (FALSE_IT(time_guard.click("Persist"))) {
      } else if (FALSE_IT(disk_addr = new_tablet_handle.get_obj()->tablet_addr_)) {
      } else if (OB_FAIL(safe_update_cas_tablet(key, disk_addr, old_tablet_handle, new_tablet_handle, time_guard))) {
      } else {
        LOG_INFO("succeed to build tablet with batch tables", K(ret), K(key), K(disk_addr), K(param));
      }
    }
  }
  return ret;
}

int ObLSTabletService::safe_update_cas_tablet(
    const ObTabletMapKey &key,
    const ObMetaDiskAddr &addr,
    const ObTabletHandle &old_handle,
    ObTabletHandle &new_handle,
    ObTimeGuard &time_guard)
{
  int ret = OB_SUCCESS;
  ObUpdateTabletPointerParam param;
  if (OB_FAIL(new_handle.get_obj()->get_updating_tablet_pointer_param(param))) {
  } else if (addr.is_local()
      ? OB_FAIL(STORAGE_META_SERVICE.update_native_tablet(*new_handle.get_obj(), param.tablet_addr_))
      : OB_FAIL(STORAGE_META_SERVICE.update_tablet(*new_handle.get_obj(), addr))) {
  } else if (FALSE_IT(new_handle.get_obj()->set_tablet_addr(param.tablet_addr_))) {
  } else if (FALSE_IT(time_guard.click("PersistMeta"))) {
  } else if (OB_FAIL(::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>()->compare_and_swap_tablet(key, old_handle, new_handle, param))) {
    LOG_ERROR("failed to compare and swap tablet", K(ret), K(key), K(addr), K(param));
    ob_usleep(1_s);
    ob_abort();
  } else {
    time_guard.click("CASwap");
  }
  return ret;
}

int ObLSTabletService::safe_update_cas_empty_shell(
    const ObTabletMapKey &key,
    const ObTabletHandle &old_handle,
    ObTabletHandle &new_handle,
    ObTimeGuard &time_guard)
{
  int ret = OB_SUCCESS;
  ObMetaDiskAddr addr;
  ObUpdateTabletPointerParam param;
  ObTablet *tablet = new_handle.get_obj();
  if (OB_FAIL(new_handle.get_obj()->get_updating_tablet_pointer_param(param))) {
  } else if (OB_FAIL(STORAGE_META_SERVICE.write_empty_shell_tablet(tablet, addr))) {
  } else if (FALSE_IT(tablet->tablet_addr_ = addr)) {
  } else if (FALSE_IT(param.tablet_addr_ = addr)) {
  } else if (FALSE_IT(time_guard.click("PersistMeta"))) {
  } else if (OB_FAIL(DEBUG_SYNC(BEFORE_TABLET_CATALOG_PUBLISH))) {
  } else if (OB_FAIL(::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>()->compare_and_swap_tablet(key, old_handle, new_handle, param))) {
    LOG_ERROR("failed to compare and swap tablet", K(ret), K(key), K(old_handle), K(new_handle), K(param));
    ob_usleep(1_s);
    ob_abort();
  } else {
    time_guard.click("CASwap");
  }
  return ret;
}

int ObLSTabletService::safe_create_cas_tablet(
    const ObTabletID &tablet_id,
    const ObMetaDiskAddr &addr,
    ObTabletHandle &tablet_handle,
    ObTimeGuard &time_guard, const bool native_storage, const bool pending_backfill)
{
  int ret = OB_SUCCESS;
  CatalogChangeGuard catalog_guard(catalog_revision_);
  ObUpdateTabletPointerParam param;
  if (OB_FAIL(tablet_handle.get_obj()->get_updating_tablet_pointer_param(param))) {
  } else if (OB_FAIL(native_storage ? STORAGE_META_SERVICE.create_native_tablet(
                                        *tablet_handle.get_obj(), param.tablet_addr_, pending_backfill)
                                    : STORAGE_META_SERVICE.update_tablet(*tablet_handle.get_obj(), addr))) {
  } else if (FALSE_IT(tablet_handle.get_obj()->set_tablet_addr(param.tablet_addr_))) {
  } else if (FALSE_IT(time_guard.click("PersistMeta"))) {
  } else if (OB_FAIL(DEBUG_SYNC(BEFORE_TABLET_CATALOG_PUBLISH))) {
  } else if (OB_FAIL(refresh_tablet_addr(tablet_id, param, tablet_handle))) {
    LOG_ERROR("failed to refresh tablet addr", K(ret), K(tablet_id), K(param), K(lbt()));
    ob_usleep(1_s);
    ob_abort();
  } else {
    time_guard.click("RefreshAddr");
  }
  return ret;
}

int ObLSTabletService::prepare_scan_table_param(
    ObTableScanParam &param,
    share::schema::ObMultiVersionSchemaService &schema_service)
{
  int ret =  OB_SUCCESS;
  if (NULL == param.table_param_ || OB_INVALID_ID == param.table_param_->get_table_id()) {
    void *buf = NULL;
    ObTableParam *table_param = NULL;
    ObSchemaGetterGuard schema_guard;
    const ObTableSchema *table_schema = NULL;

    const bool check_formal = param.index_id_ > OB_MAX_CORE_TABLE_ID;
    if (OB_FAIL(schema_service.get_runtime_schema_guard(schema_guard))) {
    } else if (check_formal && OB_FAIL(schema_guard.check_formal_guard())) {
    } else  if (OB_FAIL(schema_guard.get_table_schema(
                param.index_id_, table_schema))) {
    } else if (NULL == table_schema) {
      ret = OB_TABLE_NOT_EXIST;
    } else {
       if (NULL == (buf = param.allocator_->alloc(sizeof(ObTableParam)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
       } else {
         //TODO table param should not generate twice!!!!
         table_param = new (buf) ObTableParam(*param.allocator_);
         table_param->get_enable_lob_locator_v2() = true;
         if (OB_FAIL(table_param->convert(*table_schema, param.column_ids_, param.pd_storage_flag_))) {
         } else {
           param.table_param_ = table_param;
         }
       }
    }
  }
  return ret;
}

int ObLSTabletService::get_ls_min_end_scn(
    SCN &min_end_scn_from_latest_tablets, SCN &min_end_scn_from_old_tablets)
{
  int ret = OB_SUCCESS;
  ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();
  ObSArray<ObTabletID> tablet_ids;
  GetAllTabletIDOperator op(tablet_ids, true/*except_ls_inner_tablet*/);
  min_end_scn_from_latest_tablets.set_max();
  min_end_scn_from_old_tablets.set_max();
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(tablet_id_set_.foreach(op))) {
  } else {
    SCN ls_checkpoint = ls_->get_clog_checkpoint_scn();
    for (int64_t i = 0; OB_SUCC(ret) && i < tablet_ids.count(); ++i) {
      ObTabletMapKey key(tablet_ids.at(i));
      SCN min_end_scn_from_latest = SCN::max_scn();
      SCN min_end_scn_from_old = SCN::max_scn();
      if (OB_FAIL(t3m->get_min_end_scn_for_ls(key,
                                              ls_checkpoint,
                                              min_end_scn_from_latest,
                                              min_end_scn_from_old))) {
        if (OB_ENTRY_NOT_EXIST != ret) {
        } else {
          ret = OB_SUCCESS;
        }
      } else {
        if (min_end_scn_from_latest < min_end_scn_from_latest_tablets) {
          min_end_scn_from_latest_tablets = min_end_scn_from_latest;
        }

        if (min_end_scn_from_old < min_end_scn_from_old_tablets) {
          min_end_scn_from_old_tablets = min_end_scn_from_old;
        }
      }
    }
    // Tx data contains MDS tx_ops, so wait for the LS checkpoint before recycling it.
    if (ls_checkpoint < min_end_scn_from_latest_tablets) {
      min_end_scn_from_latest_tablets = ls_checkpoint;
    }
    LOG_INFO("get ls min end scn finish", K(ls_checkpoint));
  }
  return ret;
}

int ObLSTabletService::oldest_pending_sstable_boundary(uint64_t &boundary)
{
  boundary = UINT64_MAX;
  auto *manager = share::server_service<ObStorageMetaMemMgr>();
  if (!is_inited_ || manager == nullptr) {
    return OB_NOT_INIT;
  }
  ObSArray<ObTabletID> tablet_ids;
  GetAllTabletIDOperator collect(tablet_ids, true /* except_ls_inner_tablet */);
  int ret = tablet_id_set_.foreach(collect);
  auto inspect = [&boundary](ObTablet &tablet) {
    if (tablet.is_empty_shell()) {
      return OB_SUCCESS;
    }
    ObTabletMemberWrapper<ObTabletTableStore> store;
    const int result = tablet.fetch_table_store(store);
    if (result == OB_SUCCESS) {
      const auto &tables = store.get_member()->get_minor_sstables();
      for (int64_t i = 0; i < tables.count(); ++i) {
        const auto *table = tables.at(i);
        if (table->contain_uncommitted_row()) {
          // Merging adjacent ranges can only move this conservative bound left.
          boundary = MIN(boundary, table->get_start_scn().get_val_for_logservice());
        }
      }
    }
    return result;
  };
  for (int64_t i = 0; OB_SUCC(ret) && i < tablet_ids.count(); ++i) {
    ret = manager->scan_all_version_tablets(ObTabletMapKey(tablet_ids.at(i)), inspect);
    if (ret == OB_ENTRY_NOT_EXIST) {
      ret = OB_SUCCESS;
    }
  }
  return ret;
}

static int estimate_native_scan(
    const tablet_storage_rs::StoreHandle &store,
    const ObTablet &tablet,
    const ObIArray<ObStoreRange> &ranges,
    int64_t parts,
    tablet_storage_rs::ScanEstimate &estimate)
{
  using tablet_storage_rs::BoundKind;
  using tablet_storage_rs::StorageCode;
  if (ranges.count() > 256) {
    return OB_NOT_SUPPORTED;
  }
  const auto &read_info = tablet.get_rowkey_read_info();
  ObArenaAllocator allocator("ScanBounds");
  std::vector<tablet_storage_rs::ScanBounds> bounds;
  std::vector<uint8_t> bounds_bytes;
  std::vector<uint32_t> key_columns;
  int ret = OB_SUCCESS;
  const auto pack = [&](const ObSqlString &encoded) {
    const tablet_storage_rs::ByteRange span{bounds_bytes.size(), static_cast<size_t>(encoded.length())};
    if (span.len != 0) {
      const auto *begin = reinterpret_cast<const uint8_t *>(encoded.ptr());
      bounds_bytes.insert(bounds_bytes.end(), begin, begin + span.len);
    }
    return span;
  };
  for (int64_t i = 0; OB_SUCC(ret) && i < ranges.count(); ++i) {
    allocator.reuse();
    const auto &range = ranges.at(i);
    ObDatumRange datum_range;
    ObSqlString lower;
    ObSqlString upper;
    if (OB_FAIL(datum_range.from_range(range, allocator))) {
    } else if (!datum_range.get_start_key().is_min_rowkey()
               && OB_FAIL(TransactionRowBatch::encode_key(datum_range.get_start_key(), read_info, lower))) {
    } else if (!datum_range.get_end_key().is_max_rowkey()
               && OB_FAIL(TransactionRowBatch::encode_key(datum_range.get_end_key(), read_info, upper))) {
    } else {
      const auto lower_kind = datum_range.get_start_key().is_min_rowkey() ? BoundKind::Unbounded
          : range.is_left_closed() ? BoundKind::Included : BoundKind::Excluded;
      const auto upper_kind = datum_range.get_end_key().is_max_rowkey() ? BoundKind::Unbounded
          : range.is_right_closed() ? BoundKind::Included : BoundKind::Excluded;
      bounds.push_back({lower_kind, pack(lower), upper_kind, pack(upper)});
    }
  }
  if (OB_SUCC(ret)) {
    for (int64_t i = 0; ranges.count() == 1 && parts > 1 && i < read_info.get_schema_rowkey_count(); ++i) {
      key_columns.push_back(static_cast<uint32_t>(read_info.get_columns_desc().at(i).col_id_));
    }
    estimate = store.estimate_scan(tablet.get_tablet_id().id(), {bounds.data(), bounds.size()},
                                  {bounds_bytes.data(), bounds_bytes.size()}, parts,
                                  {key_columns.data(), key_columns.size()});
    switch (estimate.status.storage) {
      case StorageCode::Ok: break;
      case StorageCode::NotRegistered:
      case StorageCode::Unsupported: ret = OB_NOT_SUPPORTED; break;
      case StorageCode::Corrupt: ret = OB_CHECKSUM_ERROR; break;
      default: ret = OB_IO_ERROR; break;
    }
  }
  return ret;
}

static int append_native_scan_ranges(
    const ObStoreRange &range,
    const ObITableReadInfo &read_info,
    const tablet_storage_rs::ScanEstimate &estimate,
    ObIAllocator &allocator,
    ObArrayArray<ObStoreRange> &tasks)
{
  ObSEArray<share::schema::ObColDesc, 8> columns;
  const int64_t count = read_info.get_schema_rowkey_count();
  int ret = OB_SUCCESS;
  for (int64_t i = 0; OB_SUCC(ret) && i < count; ++i) {
    ret = columns.push_back(read_info.get_columns_desc().at(i));
  }
  const auto append = [&](const ObStoreRange &piece) {
    ObSEArray<ObStoreRange, 1> task;
    const int status = task.push_back(piece);
    return status == OB_SUCCESS ? tasks.push_back(task) : status;
  };
  ObStoreRange remainder;
  ObDatumRow row;
  tasks.reset();
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(range.deep_copy(allocator, remainder))) {
  } else {
    remainder.set_group_idx(range.get_group_idx());
    for (const auto &split : estimate.split_rows) {
      const ::rust::Slice<const uint8_t> bytes(estimate.row_bytes.data() + split.offset, split.len);
      ObDatumRowkey key;
      ObStoreRowkey boundary;
      if (OB_FAIL(TransactionRowBatch::decode_row_borrowed(bytes, columns, allocator, row))) {
      } else if (std::any_of(row.storage_datums_, row.storage_datums_ + count,
                            [](const ObStorageDatum &datum) { return datum.is_nop(); })) {
        ret = OB_NOT_SUPPORTED;
      } else if (OB_FAIL(key.assign(row.storage_datums_, count))) {
      } else if (OB_FAIL(key.deep_copy(boundary, allocator, columns, count, 0))) {
      } else {
        ObStoreRange piece = remainder;
        piece.set_end_key(boundary);
        piece.set_right_open();
        ret = append(piece);
        remainder.set_start_key(boundary);
        remainder.set_left_closed();
      }
      if (OB_FAIL(ret)) {
        break;
      }
    }
    if (OB_SUCC(ret)) {
      ret = append(remainder);
    }
  }
  return ret;
}

static int append_native_range_groups(
    const ObIArray<ObStoreRange> &ranges,
    const tablet_storage_rs::ScanEstimate &estimate,
    ObIAllocator &allocator,
    ObArrayArray<ObStoreRange> &tasks)
{
  int ret = OB_SUCCESS;
  int64_t start = 0;
  tasks.reset();
  for (const auto end : estimate.task_ends) {
    ObSEArray<ObStoreRange, 4> task;
    for (; OB_SUCC(ret) && start < static_cast<int64_t>(end); ++start) {
      ObStoreRange range;
      if (OB_FAIL(ranges.at(start).deep_copy(allocator, range))) {
      } else {
        range.set_group_idx(ranges.at(start).get_group_idx());
        ret = task.push_back(range);
      }
    }
    if (OB_FAIL(ret) || OB_FAIL(tasks.push_back(task))) {
      break;
    }
  }
  return OB_FAIL(ret) ? ret : start == ranges.count() ? OB_SUCCESS : OB_NOT_SUPPORTED;
}

int ObLSTabletService::get_multi_ranges_cost(
    const common::ObTabletID &tablet_id,
    const int64_t timeout_us,
    const common::ObIArray<common::ObStoreRange> &ranges,
    int64_t &total_size)
{
  int ret = OB_SUCCESS;
  ObTabletTableIterator iter;
  const int64_t max_snapshot_version = INT64_MAX;
  const tablet_storage_rs::StoreHandle *native_store = nullptr;

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (!tablet_id.is_ls_inner_tablet() && STORAGE_META_SERVICE.may_have_native_tablets()
      && OB_FAIL(STORAGE_META_SERVICE.get_native_row_store(tablet_id, native_store))) {
  } else if (native_store != nullptr) {
    total_size = 0;
    if (!ranges.empty()) {
      ObTabletHandle tablet;
      tablet_storage_rs::ScanEstimate estimate;
      if (OB_FAIL(get_tablet_with_timeout(tablet_id, tablet, timeout_us))) {
      } else if (OB_FAIL(estimate_native_scan(*native_store, *tablet.get_obj(), ranges, 1, estimate))) {
        if (ret == OB_NOT_SUPPORTED) {
          ret = OB_SUCCESS;
        }
      } else {
        total_size = static_cast<int64_t>(std::min<uint64_t>(estimate.bytes, INT64_MAX));
      }
    }
  } else if (OB_FAIL(get_read_tables(tablet_id, timeout_us, max_snapshot_version, max_snapshot_version, iter, false/*allow_no_ready_read*/))) {
  } else {
    ObPartitionMultiRangeSpliter spliter;
    if (OB_FAIL(spliter.get_multi_range_size(ranges,
                                             iter.get_tablet()->get_rowkey_read_info(),
                                             *iter.table_iter(),
                                             total_size))) {
    }
  }
  return ret;
}

int ObLSTabletService::split_multi_ranges(
    const common::ObTabletID &tablet_id,
    const int64_t timeout_us,
    const ObIArray<ObStoreRange> &ranges,
    const int64_t expected_task_count,
    common::ObIAllocator &allocator,
    ObArrayArray<ObStoreRange> &multi_range_split_array)
{
  int ret = OB_SUCCESS;

  ObTabletTableIterator iter;
  const int64_t max_snapshot_version = INT64_MAX;
  const tablet_storage_rs::StoreHandle *native_store = nullptr;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (!tablet_id.is_ls_inner_tablet() && STORAGE_META_SERVICE.may_have_native_tablets()
      && OB_FAIL(STORAGE_META_SERVICE.get_native_row_store(tablet_id, native_store))) {
  } else if (native_store != nullptr) {
    ObTabletHandle tablet;
    if (expected_task_count <= 0) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(get_tablet_with_timeout(tablet_id, tablet, timeout_us))) {
    } else {
      const auto &read_info = tablet.get_obj()->get_rowkey_read_info();
      tablet_storage_rs::ScanEstimate estimate;
      ret = OB_NOT_SUPPORTED;
      if (!ranges.empty() && expected_task_count > 1
          && OB_SUCC(ret = estimate_native_scan(*native_store, *tablet.get_obj(), ranges,
                                               expected_task_count, estimate))) {
        ret = ranges.count() == 1
            ? append_native_scan_ranges(ranges.at(0), read_info, estimate, allocator, multi_range_split_array)
            : append_native_range_groups(ranges, estimate, allocator, multi_range_split_array);
      }
      if (ret == OB_NOT_SUPPORTED) {
        estimate.task_ends.clear();
        if (!ranges.empty()) {
          estimate.task_ends.push_back(ranges.count());
        }
        ret = append_native_range_groups(ranges, estimate, allocator, multi_range_split_array);
      }
    }
  } else if (OB_FAIL(get_read_tables(tablet_id,
                                     timeout_us,
                                     max_snapshot_version,
                                     max_snapshot_version,
                                     iter,
                                     false /*allow_no_ready_read*/))) {
  } else {
    ObPartitionMultiRangeSpliter spliter;
    if (OB_FAIL(spliter.get_split_multi_ranges(ranges,
                                               expected_task_count,
                                               iter.get_tablet()->get_rowkey_read_info(),
                                               *iter.table_iter(),
                                               allocator,
                                               multi_range_split_array,
                                               /* for compaction */ false))) {
    }
  }

  return ret;
}

static int count_merged_rows_in_estimate(
    ObLS &ls, const ObTableScanParam &scan_param, const ObDatumRange &range,
    const share::SCN &snapshot, const int64_t deadline_us, ObGetTableParam &tables,
    const data_plane::ILocalReadView *view, const int64_t row_budget, int64_t &row_count)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator allocator("MinorEstimate");
  ObStoreCtx store_ctx;
  ObTableAccessContext access_ctx;
  ObTableAccessParam access_param;
  ObSEArray<int32_t, 8> projector;
  ObMultipleScanMerge scan;
  const auto &read_info = tables.tablet_iter_.get_tablet()->get_rowkey_read_info();
  ObQueryFlag flags;
  flags.set_not_use_row_cache();
  store_ctx.ls_ = &ls;
  store_ctx.tablet_id_ = scan_param.tablet_id_;
  tables.pin_tables_ = true;
  const ObVersionRange versions(0, snapshot.get_val_for_tx());
  for (int64_t i = 0; OB_SUCC(ret) && i < read_info.get_request_count(); ++i) {
    ret = projector.push_back(static_cast<int32_t>(i));
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(store_ctx.init_committed_sstable_read(snapshot, deadline_us))) {
  } else if (OB_FAIL(access_ctx.init(flags, store_ctx, allocator, allocator, versions, true /* for_exist */))) {
  } else if (OB_FAIL(access_param.init_merge_param(scan_param.index_id_, scan_param.tablet_id_, read_info))) {
  } else {
    access_param.iter_param_.out_cols_project_ = &projector;
    if (OB_FAIL(scan.init(access_param, access_ctx, tables))) {
    } else if (OB_FAIL(scan.open(range, view))) {
    } else if (OB_FAIL(scan.count_visible_rows(row_budget, row_count))) {
    }
  }
  return ret;
}

template <typename CountRows>
static int count_rows_in_estimate(const ObITableReadInfo &read_info, const ObDatumRange &range,
                                  size_t budget, data_plane::BoundedRowCount &count, const CountRows &count_rows)
{
  ObSqlString lower_key;
  ObSqlString upper_key;
  data_plane::LocalScanBound lower;
  data_plane::LocalScanBound upper;
  int ret = OB_SUCCESS;
  if (!range.get_start_key().is_min_rowkey()) {
    if (OB_FAIL(TransactionRowBatch::encode_key(range.get_start_key(), read_info, lower_key))) {
    } else {
      lower = {std::string_view(lower_key.ptr(), lower_key.length()), range.is_left_closed()};
    }
  }
  if (OB_SUCC(ret) && !range.get_end_key().is_max_rowkey()) {
    if (OB_FAIL(TransactionRowBatch::encode_key(range.get_end_key(), read_info, upper_key))) {
    } else {
      upper = {std::string_view(upper_key.ptr(), upper_key.length()), range.is_right_closed()};
    }
  }
  if (OB_SUCC(ret)) {
    ret = count_rows(lower, upper, budget, count);
  }
  return ret;
}

template <typename CountRows>
static int count_ranges_in_estimate(const ObITableReadInfo &read_info,
    const ObIArray<ObDatumRange> &ranges, size_t scan_budget,
    int64_t &row_count, bool *lower_bound, const CountRows &count_rows)
{
  constexpr int64_t range_budget = 16;
  int ret = OB_SUCCESS;
  if (ranges.empty() || ranges.count() > range_budget) {
    ret = OB_NOT_SUPPORTED;
  } else {
    int64_t total = 0;
    const size_t budget_per_range = scan_budget / ranges.count();
    for (int64_t i = 0; OB_SUCC(ret) && i < ranges.count(); ++i) {
      data_plane::BoundedRowCount count;
      if (OB_FAIL(count_rows_in_estimate(read_info, ranges.at(i), budget_per_range, count, count_rows))) {
      } else if (!count.complete &&
                 (lower_bound == nullptr || count.rows == 0 || ranges.at(i).is_whole_range())) {
        ret = OB_NOT_SUPPORTED;
      } else {
        if (!count.complete) {
          *lower_bound = true;
        }
        total += count.rows;
      }
    }
    if (OB_SUCC(ret)) {
      row_count = total;
    }
  }
  return ret;
}

// Sum the complete intervals of one pinned Tablet. A historical snapshot
// that cuts through a minor or an overlapping major needs the ordinary path.
static std::optional<int64_t> count_complete_tablet_intervals(
    const ObIArray<ObITable *> &tables, const ObTabletID &tablet_id, const int64_t snapshot_version)
{
  int64_t count = 0;
  uint64_t through = 0;
  for (int64_t i = 0; i < tables.count(); ++i) {
    const auto *table = tables.at(i);
    if (table == nullptr || table->get_key().get_tablet_id() != tablet_id
        || (!table->is_major_sstable() && !table->is_minor_sstable())
        || table->get_max_merged_trans_version() > snapshot_version) {
      return std::nullopt;
    }
    const auto &sstable = static_cast<const ObSSTable &>(*table);
    ObSSTableMetaHandle meta;
    if (sstable.contain_uncommitted_row() || sstable.get_meta(meta) != OB_SUCCESS) {
      return std::nullopt;
    }
    const auto &basic = meta.get_sstable_meta().get_basic_meta();
    if (table->is_major_sstable()) {
      if (i != 0 || table->get_snapshot_version() <= 0 || table->get_snapshot_version() > snapshot_version) {
        return std::nullopt;
      }
      count = basic.row_count_;
      through = MAX(static_cast<uint64_t>(table->get_snapshot_version()), sstable.get_transaction_coverage_through());
    } else {
      const auto start = table->get_start_scn();
      const auto end = table->get_end_scn();
      const int64_t delta = basic.logical_row_delta_;
      if (!start.is_valid() || !end.is_valid() || start > end || start.get_val_for_logservice() < through
          || delta == ObSSTableBasicMeta::UNKNOWN_LOGICAL_ROW_DELTA
          || __builtin_add_overflow(count, delta, &count) || count < 0) {
        return std::nullopt;
      }
      through = end.get_val_for_logservice();
    }
  }
  return count;
}

int ObLSTabletService::count_tablet_rows(
    const ObTabletHandle &tablet, const ObTxReadSnapshot &snapshot, int64_t &rows)
{
  constexpr size_t version_budget = 128 * 1024;
  int ret = OB_SUCCESS;
  const auto &tablet_id = tablet.get_obj()->get_tablet_id();
  const int64_t version = snapshot.version().get_val_for_tx();
  ObTabletTableIterator table_iter;
  TabletPhysicalRead read;
  ObSEArray<ObITable *, 4> tables;
  const auto &view = *snapshot.local_read_view();
  if (tablet.get_obj()->has_truncate_info()) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(read.open_native(view, tablet_id))) {
  } else if (read.rows() != nullptr) {
    size_t count = 0;
    if (OB_SUCC(ret = read.rows()->count_rows(version_budget, count))) {
      rows = static_cast<int64_t>(count);
    }
  } else if (OB_FAIL(table_iter.set_tablet_handle(tablet))) {
  } else if (OB_FAIL(table_iter.get_read_tables_from_tablet(
      version, false /* allow_no_ready_read */, false /* major_sstable_only */, tables))) {
  } else if (table_iter.get_fork_infos() != nullptr) {
    ret = OB_NOT_SUPPORTED;
  } else {
    const auto coverage = table_iter.certify_transaction_rows(tables);
    const bool has_physical_rows = std::any_of(tables.begin(), tables.end(), [](const ObITable *table) {
      return !table->no_data_to_read();
    });
    if (OB_FAIL(read.open(view, tablet_id, table_iter, coverage))) {
    } else if (!has_physical_rows) {
      data_plane::BoundedRowCount count;
      if (OB_FAIL(read.get()->count_uncovered_rows({}, {}, version_budget, count))) {
      } else if (!count.complete) {
        ret = OB_NOT_SUPPORTED;
      } else {
        rows = count.rows;
      }
    } else if (!coverage.is_valid()) {
      ret = OB_NOT_SUPPORTED;
    } else if (const auto count = count_complete_tablet_intervals(tables, tablet_id, version)) {
      ret = read.get()->check_no_resident_rows();
      if (ret == OB_SUCCESS) {
        rows = *count;
      } else if (ret == OB_NOT_SUPPORTED) {
        int64_t delta = 0;
        if (OB_FAIL(read.get()->count_uncovered_row_delta(version_budget, delta))) {
        } else if (__builtin_add_overflow(*count, delta, &rows) || rows < 0) {
          ret = OB_NOT_SUPPORTED;
        }
      }
    } else {
      ret = OB_NOT_SUPPORTED;
    }
  }
  return ret;
}

int ObLSTabletService::estimate_row_count(
    const ObTableScanParam &param,
    const ObTableScanRange &scan_range,
    const int64_t timeout_us,
    common::ObIArray<ObEstRowCountRecord> &est_records,
    int64_t &logical_row_count,
    int64_t &physical_row_count,
    bool *lower_bound)
{
  int ret = OB_SUCCESS;
  ObPartitionEst batch_est;
  if (lower_bound != nullptr) {
    *lower_bound = false;
  }
  ObTxReadSnapshot snapshot;
  ObGetTableParam pinned_tables;
  auto &tablet_iter = pinned_tables.tablet_iter_;
  TabletPhysicalRead physical_read;
  common::ObSEArray<ObITable*, 4> tables;
  common::ObSEArray<ObITable*, 4> selected_tables;

  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!param.is_estimate_valid() ||
                         !scan_range.is_valid() ||
                         param.frozen_version_ == -1)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (scan_range.is_empty()) {
  } else {
    constexpr int64_t version_budget = 1024;
    int64_t snapshot_version = param.frozen_version_;
    int64_t deadline = 0;
    const data_plane::ILocalReadView *view = nullptr;
    if (!scan_range.is_get()) {
      const int64_t now = ObTimeUtility::current_time();
      deadline = now + std::clamp(timeout_us, int64_t{0}, INT64_MAX - now);
      if (OB_FAIL(data_plane::open_local_read(nullptr, deadline, snapshot))) {
      } else if ((view = snapshot.local_read_view()) != nullptr) {
        snapshot_version = snapshot.version().get_val_for_tx();
      }
    }
    if (OB_SUCC(ret) && view != nullptr && OB_FAIL(physical_read.open_native(*view, param.tablet_id_))) {
      return ret;
    }
    if (OB_SUCC(ret) && physical_read.rows() != nullptr) {
      ObTabletHandle handle;
      const auto remaining = deadline - ObTimeUtility::current_time();
      const auto count_native = [&](auto lower, auto upper, size_t budget, auto &count) {
        return physical_read.rows()->count_range_rows(lower, upper, budget, count);
      };
      if (remaining <= 0) {
        ret = OB_TIMEOUT;
      } else if (OB_FAIL(get_tablet_with_timeout(param.tablet_id_, handle, remaining,
                       ObMDSGetTabletMode::READ_READABLE_COMMITED, snapshot.version()))) {
      } else if (handle.get_obj()->has_truncate_info()) {
        ret = OB_NOT_SUPPORTED;
      } else if (OB_FAIL(count_ranges_in_estimate(handle.get_obj()->get_rowkey_read_info(),
                       scan_range.get_ranges(), version_budget, logical_row_count, lower_bound, count_native))) {
      } else {
        physical_row_count = logical_row_count;
        est_records.reuse();
      }
      return ret;
    }
    const auto count_uncovered = [&](auto lower, auto upper, size_t budget, auto &count) {
      return physical_read.get()->count_uncovered_rows(lower, upper, budget, count);
    };
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(get_read_tables(param.tablet_id_, timeout_us, snapshot_version, snapshot_version,
                                       tablet_iter, false /* allow_no_ready_read */))) {
      if (OB_TABLET_NOT_EXIST != ret) {
      }
    } else {
      int64_t major_version = -1;
      while(OB_SUCC(ret)) {
        ObITable *table = nullptr;
        if (OB_FAIL(tablet_iter.table_iter()->get_next(table))) {
          if (OB_ITER_END != ret) {
            LOG_WARN("failed to get next table", K(ret), K(tablet_iter.table_iter()));
          } else {
            ret = OB_SUCCESS;
            break;
          }
        } else if (OB_ISNULL(table)) {
          ret = OB_ERR_UNEXPECTED;
          LOG_WARN("table shoud not be null", K(ret), K(tablet_iter.table_iter()));
        } else if (view != nullptr && OB_FAIL(selected_tables.push_back(table))) {
        } else if (table->is_sstable()) {
          const ObSSTable *sstable = static_cast<const ObSSTable*>(table);
          if (sstable->is_major_sstable()) {
            major_version = sstable->get_data_version();
          } else if (table->get_upper_trans_version() <= major_version) {
            continue;
          }
        }
        if (OB_FAIL(ret)) {
        } else if (table->no_data_to_read()) {
          continue;
        } else if (OB_FAIL(tables.push_back(table))) {
        }
      }
    }
    const bool single_range = !scan_range.is_get() && scan_range.get_ranges().count() == 1;
    bool needs_overlay = false;
    if (OB_SUCC(ret) && view != nullptr) {
      const auto proof = tablet_iter.certify_transaction_rows(selected_tables);
      if (OB_FAIL(physical_read.open(*view, param.tablet_id_, tablet_iter, proof))) {
      } else if (tables.empty()) {
        if (single_range && scan_range.get_ranges().at(0).is_whole_range()) {
          std::optional<size_t> rows;
          if (OB_FAIL(physical_read.get()->estimate_resident_rows(version_budget, rows))) {
          } else if (!rows) {
            ret = OB_NOT_SUPPORTED;
          } else {
            batch_est.logical_row_count_ = *rows;
          }
        } else if (OB_FAIL(count_ranges_in_estimate(tablet_iter.get_tablet()->get_rowkey_read_info(),
            scan_range.get_ranges(), version_budget, batch_est.logical_row_count_, lower_bound, count_uncovered))) {
        }
        batch_est.physical_row_count_ = batch_est.logical_row_count_;
      } else if (OB_FAIL(physical_read.get()->check_physical_scan()) && ret == OB_NOT_SUPPORTED
                 && single_range && tablet_iter.get_fork_infos() == nullptr) {
        // A pinned read can merge resident changes with a built index SSTable
        // even when that SSTable has no Rust publication record.
        needs_overlay = true;
        ret = OB_SUCCESS;
      }
    }
    if (OB_SUCC(ret) && tables.count() > 0) {
      ObTableEstimateBaseInput base_input(param.scan_flag_, param.index_id_, tables, tablet_iter.get_tablet_handle());
      if (scan_range.is_get()) {
        if (OB_FAIL(ObTableEstimator::estimate_row_count_for_get(base_input, scan_range.get_rowkeys(), batch_est))) {
        }
      } else if (OB_FAIL(ObTableEstimator::estimate_row_count_for_scan(base_input, scan_range.get_ranges(), batch_est, est_records))) {
      } else if (view != nullptr && (needs_overlay || batch_est.physical_row_count_ > 0)) {
        std::optional<int64_t> complete_count;
        const bool certified = physical_read.coverage().is_valid();
        if (certified && !needs_overlay && single_range && scan_range.get_ranges().at(0).is_whole_range()
            && !tablet_iter.get_tablet()->has_truncate_info()) {
          complete_count = count_complete_tablet_intervals(selected_tables, param.tablet_id_, snapshot_version);
        }
        if (complete_count.has_value()) {
          batch_est.logical_row_count_ = *complete_count;
          batch_est.physical_row_count_ = MAX(batch_est.physical_row_count_, batch_est.logical_row_count_);
          est_records.reuse();
        } else {
          constexpr int64_t macro_block_budget = 8;
          bool can_count = (certified || needs_overlay) && single_range
              && batch_est.physical_row_count_ <= version_budget
              && !tablet_iter.get_tablet()->has_truncate_info();
          int64_t remaining_blocks = macro_block_budget;
          for (int64_t i = 0; can_count && i < selected_tables.count(); ++i) {
            const auto *table = selected_tables.at(i);
            if (!table->no_data_to_read()) {
              if (!table->is_sstable() || (!needs_overlay && !table->is_minor_sstable())) {
                can_count = false;
              } else {
                remaining_blocks -= static_cast<const ObSSTable *>(table)->get_data_macro_block_count();
                can_count = remaining_blocks >= 0;
              }
            }
          }
          if (can_count && needs_overlay) {
            data_plane::BoundedRowCount count;
            if (OB_FAIL(count_rows_in_estimate(tablet_iter.get_tablet()->get_rowkey_read_info(),
                scan_range.get_ranges().at(0), version_budget, count, count_uncovered))) {
            } else {
              can_count = count.complete;
            }
          }
          if (OB_FAIL(ret)) {
          } else if (can_count) {
            // Use the same pinned table set and row merge as execution.
            if (OB_FAIL(count_merged_rows_in_estimate(*ls_, param, scan_range.get_ranges().at(0),
                    snapshot.version(), deadline, pinned_tables, needs_overlay ? view : nullptr,
                    version_budget, batch_est.logical_row_count_))) {
            } else {
              batch_est.physical_row_count_ = MAX(batch_est.physical_row_count_, batch_est.logical_row_count_);
              est_records.reuse();
            }
          } else if (needs_overlay || batch_est.logical_row_count_ == 0) {
            ret = OB_NOT_SUPPORTED;
          }
        }
      }
    }
  }
  if (OB_SUCC(ret)) {
    logical_row_count = batch_est.logical_row_count_;
    physical_row_count = batch_est.physical_row_count_;
  }
  return ret;
}

int ObLSTabletService::inner_estimate_block_count_and_row_count(
    ObTabletTableIterator &tablet_iter,
    int64_t &macro_block_count,
    int64_t &micro_block_count,
    int64_t &sstable_row_count,
    int64_t &memtable_row_count)
{
  int ret = OB_SUCCESS;
  ObITable *table = nullptr;
  ObSSTable *sstable = nullptr;
  macro_block_count = 0;
  micro_block_count = 0;
  sstable_row_count = 0;
  memtable_row_count = 0;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  }

  while (OB_SUCC(ret)) {
    ObSSTableMetaHandle sst_meta_hdl;
    if (OB_FAIL(tablet_iter.table_iter()->get_next(table))) {
      if (OB_ITER_END != ret) {
      } else {
        ret = OB_SUCCESS;
        break;
      }
    } else if (OB_ISNULL(table)) {
      ret = OB_ERR_UNEXPECTED;
      LOG_WARN("get unexpected null table", K(ret), K(tablet_iter.table_iter()));
    } else if (table->is_sstable()) {
      sstable = static_cast<ObSSTable *>(table);
      if (OB_FAIL(sstable->get_meta(sst_meta_hdl))) {
      } else {
        sstable = static_cast<ObSSTable *>(table);
        macro_block_count += sstable->get_data_macro_block_count();
        micro_block_count += sst_meta_hdl.get_sstable_meta().get_data_micro_block_count();
        sstable_row_count += sst_meta_hdl.get_sstable_meta().get_row_count();
      }
    }
  }
  return ret;
}

int ObLSTabletService::estimate_block_count_and_row_count(
    const common::ObTabletID &tablet_id,
    const int64_t timeout_us,
    int64_t &macro_block_count,
    int64_t &micro_block_count,
    int64_t &sstable_row_count,
    int64_t &memtable_row_count)
{
  int ret = OB_SUCCESS;
  const int64_t start_us = ObTimeUtility::current_time();
  int64_t read_timeout_us = 0;
  ObTabletHandle tablet_handle;
  ObTabletTableIterator tablet_iter;
  share::SCN max_readable_scn;
  int64_t snapshot_version_for_tablet = 0;
  int64_t snapshot_version_for_tables = 0;
  const tablet_storage_rs::StoreHandle *native_store = nullptr;

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (!tablet_id.is_ls_inner_tablet() && STORAGE_META_SERVICE.may_have_native_tablets()
      && OB_FAIL(STORAGE_META_SERVICE.get_native_row_store(tablet_id, native_store))) {
  } else if (native_store != nullptr) {
    constexpr size_t row_budget = 1024;
    const int64_t deadline = start_us + std::clamp(timeout_us, int64_t{0}, INT64_MAX - start_us);
    ObTxReadSnapshot snapshot;
    TabletPhysicalRead read;
    size_t rows = 0;
    if (OB_FAIL(data_plane::open_local_read(nullptr, deadline, snapshot))) {
    } else if (snapshot.local_read_view() == nullptr) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(read.open_native(*snapshot.local_read_view(), tablet_id))) {
    } else if (read.rows() == nullptr) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(read.rows()->count_rows(row_budget, rows))) {
    } else {
      macro_block_count = 0;
      micro_block_count = 0;
      sstable_row_count = 0;
      memtable_row_count = static_cast<int64_t>(rows);
    }
  } else if (OB_FAIL(OB_TS_MGR.get_gts_sync(timeout_us, max_readable_scn))) {
  } else if ((read_timeout_us = timeout_us - (ObTimeUtility::current_time() - start_us)) <= 0) {
    ret = OB_TIMEOUT;
  } else if (FALSE_IT(snapshot_version_for_tablet = static_cast<int64_t>(max_readable_scn.get_val_for_sql()))) {
  } else if (FALSE_IT(snapshot_version_for_tables = static_cast<int64_t>(max_readable_scn.get_val_for_sql()))) {
  } else if (OB_FAIL(inner_get_read_tables(
          tablet_id,
          read_timeout_us,
          snapshot_version_for_tablet,
          snapshot_version_for_tables,
          tablet_iter,
          false/*allow_no_ready_read*/,
          ObMDSGetTabletMode::READ_READABLE_COMMITED))) {
  } else if (OB_FAIL(inner_estimate_block_count_and_row_count(
          tablet_iter,
          macro_block_count,
          micro_block_count,
          sstable_row_count,
          memtable_row_count))) {
  }
  return ret;
}

int ObLSTabletService::get_mds_table_mgr(mds::MdsTableMgrHandle &mgr_handle)
{
  mgr_handle.reset();
  return mgr_handle.set_mds_table_mgr(&mds_table_mgr_);
}

int ObLSTabletService::build_tablet_iter(ObLSTabletAddrIterator &iter)
{
  int ret = common::OB_SUCCESS;
  GetAllTabletIDOperator op(iter.tablet_ids_, false /*except_ls_inner_tablet*/);
  iter.ls_tablet_service_ = this;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "not inited", K(ret), K_(is_inited));
  } else if (OB_FAIL(tablet_id_set_.foreach(op))) {
  } else if (OB_UNLIKELY(!iter.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  }
  if (OB_FAIL(ret)) {
    iter.reset();
  }
  return ret;
}

int ObLSTabletService::build_tablet_iter(ObLSTabletIterator &iter, const bool except_ls_inner_tablet)
{
  int ret = common::OB_SUCCESS;
  GetAllTabletIDOperator op(iter.tablet_ids_, except_ls_inner_tablet);
  iter.ls_tablet_service_ = this;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "not inited", K(ret), K_(is_inited));
  } else if (OB_FAIL(tablet_id_set_.foreach(op))) {
  } else if (OB_UNLIKELY(!iter.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  }
  if (OB_FAIL(ret)) {
    iter.reset();
  }
  return ret;
}

int ObLSTabletService::GetAllTabletIDOperator::operator()(const common::ObTabletID &tablet_id)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!tablet_id.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (except_ls_inner_tablet_ && tablet_id.is_ls_inner_tablet()) {
    // do nothing
  } else if (OB_FAIL(tablet_ids_.push_back(tablet_id))) {
  }
  return ret;
}

int ObLSTabletService::DestroyMemtableAndMemberAndMdsTableOperator::operator()(const common::ObTabletID &tablet_id)
{
  int ret = OB_SUCCESS;
  ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();
  cur_tablet_id_ = tablet_id;
  if (OB_UNLIKELY(!tablet_id.is_valid()) || OB_ISNULL(tablet_svr_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(tablet_svr_->ls_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const ObTabletMapKey key(tablet_id);
    if (OB_FAIL(t3m->release_memtable_and_mds_table_for_ls_offline(key))) {
    }
  }
  return ret;
}

int ObLSTabletService::SetMemtableFrozenOperator::operator()(const common::ObTabletID &tablet_id)
{
  int ret = OB_SUCCESS;
  ObTabletHandle handle;
  cur_tablet_id_ = tablet_id;
  if (OB_UNLIKELY(!tablet_id.is_valid()) || OB_ISNULL(tablet_svr_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(tablet_svr_->get_tablet(tablet_id,
                                             handle,
                                             ObTabletCommon::DEFAULT_GET_TABLET_NO_WAIT,
                                             ObMDSGetTabletMode::READ_WITHOUT_CHECK))) {
    if (OB_TABLET_NOT_EXIST == ret) {
      ret = OB_SUCCESS;
    } else {
      LOG_ERROR("failed to get tablet", K(ret), K(tablet_id));
    }
  } else if (OB_FAIL(handle.get_obj()->set_frozen_for_all_memtables())) {
  }
  return ret;
}

int ObLSTabletService::get_all_tablet_ids(
    const bool except_ls_inner_tablet,
    common::ObIArray<ObTabletID> &tablet_id_array)
{
  int ret = OB_SUCCESS;
  GetAllTabletIDOperator op(tablet_id_array, except_ls_inner_tablet);
  if (OB_FAIL(tablet_id_set_.foreach(op))) {
  }
  return ret;
}

int ObLSTabletService::flush_mds_table(int64_t recycle_scn)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(mds_table_mgr_.flush(SCN::max_scn(), true))) {
  }
  LOG_INFO("finish flush mds table", KR(ret), K(recycle_scn));
  return ret;
}

int ObLSTabletService::set_frozen_for_all_memtables()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else {
    SetMemtableFrozenOperator set_mem_frozen_op(this);
    if (OB_FAIL(tablet_id_set_.foreach(set_mem_frozen_op))) {
    }
  }
  return ret;
}

int ObLSTabletService::get_tablet_without_memtables(
    const WashTabletPriority &priority,
    const ObTabletMapKey &key,
    common::ObArenaAllocator &allocator,
    ObTabletHandle &handle)
{
  TIMEGUARD_INIT(GetStaticTablet, 1_s);
  int ret = OB_SUCCESS;
  ObTablet *tablet = nullptr;
  ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();
  const bool force_alloc_new = true;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(t3m)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (CLICK_FAIL(t3m->get_tablet_with_allocator(
      priority, key, allocator, handle, force_alloc_new))) {
    if (OB_ENTRY_NOT_EXIST == ret) {
      ret = OB_TABLET_NOT_EXIST;
    } else {
    }
  } else if (CLICK_FAIL(handle.get_obj()->clear_memtables_on_table_store())) {
  }
  return ret;
}


int ObLSTabletService::offline_build_tablet_without_memtable_()
{
  int ret = OB_SUCCESS;
  ObArray<ObTabletID> tablet_id_array;
  const bool except_ls_inner_tablet = false;
  const SCN scn(SCN::max_scn());

  if (OB_FAIL(get_all_tablet_ids(except_ls_inner_tablet, tablet_id_array))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < tablet_id_array.count(); ++i) {
      const ObTabletID &tablet_id = tablet_id_array.at(i);
      if (OB_FAIL(update_tablet_release_memtable_for_offline(tablet_id, scn))) {
      }
    }
  }
  return ret;
}

int ObLSTabletService::offline_destroy_memtable_and_mds_table_()
{
  int ret = OB_SUCCESS;
  DestroyMemtableAndMemberAndMdsTableOperator clean_mem_op(this);
  if (OB_FAIL(tablet_id_set_.foreach(clean_mem_op))) {
  }
  return ret;
}

int ObLSTabletService::check_tablet_no_active_memtable(const ObIArray<ObTabletID> &tablet_list, bool &has)
{
  int ret = OB_SUCCESS;
  has = false;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else {
    for (int64_t idx = 0; !has && OB_SUCC(ret) && idx < tablet_list.count(); idx++) {
      ObTabletID tablet_id = tablet_list.at(idx);
      ObTabletHandle handle;
      ObTablet *tablet = NULL;
      ObTableHandleV2 table_handle;
      if (OB_FAIL(direct_get_tablet(tablet_id, handle))) {
      } else if (FALSE_IT(tablet = handle.get_obj())) {
      } else if (OB_FAIL(tablet->get_active_memtable(table_handle))) {
        if (OB_ENTRY_NOT_EXIST == ret) {
          ret = OB_SUCCESS;
        } else {
        }
      } else if (OB_ISNULL(table_handle.get_table())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (table_handle.get_table()->is_active_memtable()) {
        LOG_WARN("tablet has active memtable", K(tablet_id), K(table_handle));
        has = true;
      }
    }
  }
  return ret;
}

int ObLSTabletService::offline_gc_uncommitted_tablets_()
{
  int ret = OB_SUCCESS;
  LOG_INFO("start offline gc uncommitted tablets", K(ret));
  ObTabletIDArray deleted_tablets;
  ObLSTabletIterator tablet_iter(ObMDSGetTabletMode::READ_WITHOUT_CHECK);
  bool tablet_status_is_written = false;
  ObTabletCreateDeleteMdsUserData data;
  // get deleted_tablets
  if (OB_FAIL(build_tablet_iter(tablet_iter))) {
  } else {
    ObTabletHandle tablet_handle;
    ObTablet *tablet = NULL;
    mds::MdsWriter writer;// will be removed later
    mds::TwoPhaseCommitState trans_stat;// will be removed later
    share::SCN trans_version;// will be removed later
    while (OB_SUCC(ret)) {
      if (OB_FAIL(tablet_iter.get_next_tablet(tablet_handle))) {
        if (OB_ITER_END == ret) {
          ret = OB_SUCCESS;
          break;
        } else {
        }
      } else if (OB_UNLIKELY(!tablet_handle.is_valid())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_ISNULL(tablet = tablet_handle.get_obj())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (tablet->is_ls_inner_tablet()) {
        // skip ls inner tablet
      } else if (tablet->is_empty_shell()) {
        // skip empty shell
      } else if (OB_FAIL(tablet->check_tablet_status_written(tablet_status_is_written))) {
      } else if (OB_FAIL(tablet->ObITabletMdsInterface::get_latest(data, writer, trans_stat, trans_version))) {
        if (OB_EMPTY_RESULT == ret) {
          ret = OB_SUCCESS;
          if (tablet_status_is_written) {
            if (OB_FAIL(deleted_tablets.push_back(tablet->get_tablet_id()))) {
            } else {
              LOG_INFO("tablet need be gc", KPC(tablet));
            }
          }
        }
      }
    }
  }

  // gc deleted_tablets
  if (OB_SUCC(ret)) {
    for (int64_t i = 0; OB_SUCC(ret) && i < deleted_tablets.count(); ++i) {
      const common::ObTabletID &tablet_id = deleted_tablets.at(i);
      if (OB_FAIL(do_remove_tablet(tablet_id))) {
      } else {
        LOG_INFO("gc tablet finish", K(ret), K(tablet_id));
      }
    }
  }
  return ret;
}

int ObLSTabletService::scan_block_stat(
    const ObTabletHandle &tablet_handle,
    ObBlockStatScanParam &scan_param,
    ObBlockStatIterator &iter)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_handle.is_valid() || !scan_param.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(prepare_scan_table_param(*scan_param.get_scan_param(), *(::oceanbase::share::server_service<::oceanbase::share::schema::ObSchemaRuntimeService>()->get_schema_service())))) {
  } else if (OB_UNLIKELY(scan_param.get_scan_param()->fb_snapshot_.is_min())) {
    ret = OB_SNAPSHOT_DISCARDED;
  } else if (OB_FAIL(iter.init(tablet_handle, scan_param))) {
  }
  return ret;
}

} // namespace storage
} // namespace oceanbase
