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

#ifndef OCEANBASE_STORAGE_OB_LS_TABLET_SERVICE
#define OCEANBASE_STORAGE_OB_LS_TABLET_SERVICE

#include "common/ob_tablet_id.h"
#include "lib/container/ob_array_serialization.h"
#include "lib/container/ob_iarray.h"
#include "lib/lock/ob_bucket_lock.h"
#include "share/log/ob_log_base_type.h"
#include "logservice/wal_adapter/callback.h"
#include "share/schema/ob_table_schema.h"
#include "storage/ob_dml_common.h"
#include "storage/ob_relative_table.h"
#include "storage/ob_tablet_local_status.h"
#include "storage/tablet/ob_tablet_common.h"
#include "storage/tablet/ob_tablet_memtable_mgr.h"
#include "storage/tablet/ob_tablet_id_set.h"
#include "storage/tablet/ob_tablet_persister.h"
#include "storage/lob/ob_lob_manager.h"
#include "storage/multi_data_source/mds_table_mgr.h"
#include "storage/blocksstable/ob_datum_row_iterator.h"

#include <atomic>

namespace oceanbase
{
namespace common
{
class ObRowStore;
}

namespace share
{
namespace schema
{
struct ColumnMap;
}
}

namespace blocksstable
{
struct ObDatumRowkey;
enum ObDmlFlag;
class ObDatumRowStore;
}

namespace compaction
{
class ObTabletMergeCtx;
}
namespace sql
{
class ObDASDMLIterator;
class ObDASUpdIterator;
}

namespace storage
{
class ObLS;
struct ObMetaDiskAddr;
class ObDMLRunningCtx;
class ObTableHandleV2;
class ObTableScanIterator;
class ObLSTabletIterator;
class ObLSTabletAddrIterator;
class ObLSTabletFastIter;
class ObTabletMapKey;
struct ObTabletCreateSSTableParam;
struct ObUpdateTableStoreParam;
class ObTableScanRange;
class ObTabletCreateDeleteMdsUserData;
class ObBlockStatScanParam;
class ObBlockStatIterator;

class ObLSTabletService : public logservice::ObIReplaySubHandler,
                          public logservice::ObILocalLogHandler,
                          public logservice::ObICheckpointSubHandler
{
public:
  ObLSTabletService();
  ObLSTabletService(const ObLSTabletService&) = delete;
  ObLSTabletService &operator=(const ObLSTabletService&) = delete;
  virtual ~ObLSTabletService();
public:
  int init(ObLS *ls);
  int stop();
  void destroy();
  int offline();
  int online();
  // TODO: delete it if apply sequence
  // Freeze allocators to reduce active runtime memory in ObLS::offline_().
  int set_frozen_for_all_memtables();
private:
  // for replay
  virtual int replay(
      const void *buffer,
      const int64_t nbytes,
      const wal::LSN &lsn,
      const share::SCN &scn) override;

  // local lifecycle
  void deactivate() override;
  int activate() override;

  // for checkpoint
  virtual int flush(share::SCN &recycle_scn) override;
  virtual share::SCN get_rec_scn() override;

public:
  int prepare_for_safe_destroy();

  int create_tablet(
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
      const share::ObForkTabletInfo &fork_info = share::ObForkTabletInfo());
  int install_tablet_removal(const common::ObTabletID &tablet_id, const share::SCN &scn);
  int install_committed_tablet(
      const common::ObTabletID &tablet_id,
      const common::ObTabletID &data_tablet_id,
      const LobTabletBinding &binding,
      const share::SCN &create_scn,
      int64_t snapshot_version,
      const ObCreateTabletSchema &create_tablet_schema,
      bool need_create_empty_major_sstable,
      const share::SCN &clog_checkpoint_scn,
      bool micro_index_clustered,
      const share::ObForkTabletInfo &fork_info, bool native_storage, bool rebuild_rows);
  int replace_tablet_for_physical_restore(
      const ObTabletMeta &tablet_meta,
      const ObStorageSchema &storage_schema, bool native_storage);
  int rollback_remove_tablet(
      const common::ObTabletID &tablet_id);

  int get_tablet(
      const common::ObTabletID &tablet_id,
      ObTabletHandle &handle,
      const int64_t timeout_us = ObTabletCommon::DEFAULT_GET_TABLET_DURATION_US * 10,
      const ObMDSGetTabletMode mode = ObMDSGetTabletMode::READ_READABLE_COMMITED);
  int get_tablet_with_timeout(
      const common::ObTabletID &tablet_id,
      ObTabletHandle &handle,
      const int64_t retry_timeout_us,
      const ObMDSGetTabletMode mode = ObMDSGetTabletMode::READ_READABLE_COMMITED,
      const share::SCN &snapshot = share::SCN::max_scn());
  // Remove the current tablet by ID; a missing tablet is already removed.
  int remove_tablet(const common::ObTabletID &tablet_id);
  // Remove only this object; return OB_EAGAIN if it has been replaced.
  int remove_tablet(const ObTabletHandle& tablet_handle);
  int get_ls_min_end_scn(
      share::SCN &min_end_scn_from_latest_tablets,
      share::SCN &min_end_scn_from_old_tablets);
  int oldest_pending_sstable_boundary(uint64_t &boundary);
  int get_mds_table_mgr(mds::MdsTableMgrHandle &mgr_handle);
  int64_t get_tablet_count() const;

  // update tablet
  int update_tablet_table_store(
      const common::ObTabletID &tablet_id,
      const ObUpdateTableStoreParam &param,
      ObTabletHandle &handle);
  int update_medium_compaction_info(
      const common::ObTabletID &tablet_id,
      ObTabletHandle &handle);
  int update_tablet_table_store( // only for small sstables defragmentation
      const ObTabletHandle &old_tablet_handle,
      const ObIArray<storage::ObITable *> &tables);
  int update_tablet_report_status(const common::ObTabletID &tablet_id);
  int update_tablet_snapshot_version(
      const common::ObTabletID &tablet_id,
      const int64_t snapshot_version);
  int build_new_tablet_from_mds_table(
      compaction::ObTabletMergeCtx &ctx,
      const common::ObTabletID &tablet_id,
      const ObTableHandleV2 &mds_mini_sstable_handle,
      const share::SCN &flush_scn,
      ObTabletHandle &handle);
  int update_tablet_release_memtable_for_offline(
      const common::ObTabletID &tablet_id,
      const SCN scn);
  int update_tablet_ddl_commit_scn(
      const common::ObTabletID &tablet_id,
      const SCN ddl_commit_scn);
  int update_tablet_restore_status(
      const common::ObTabletID &tablet_id,
      const ObTabletRestoreStatus::STATUS &restore_status);
  int get_tablet_without_memtables(
      const WashTabletPriority &priority,
      const ObTabletMapKey &key,
      common::ObArenaAllocator &allocator,
      ObTabletHandle &handle);
private:
  friend class ObLS;
  int update_tablet_to_empty_shell(const common::ObTabletID &tablet_id);
public:
  int replay_create_tablet(
      const ObMetaDiskAddr &disk_addr,
      const char *buf,
      const int64_t buf_len,
      const ObTabletID &tablet_id);

  int count_tablet_rows(const ObTabletHandle &tablet, const transaction::ObTxReadSnapshot &snapshot,
                        int64_t &rows);

  int get_read_tables(
      const common::ObTabletID tablet_id,
      const int64_t timeout_us,
      // snapshot_version_for_tablet refers to the version provided to the
      // multi-data source for obtaining multi-version tablet status. Generally,
      // it is the txn's read version provided to obtain the corresponding
      // tablet status. Sometimes(for example, during write), we also provide
      // INT64_MAX to get the latest tablet status.
      const int64_t snapshot_version_for_tablet,
      // snapshot_version_for_tables refers to the version provided to the
      // table_store to obtain the required tables (including memtables and
      // sstables) for the caller. The function use the snapshot version to
      // filter the unnecessary tables and confirm the OB_SNAPSHOT_DISCARDED
      const int64_t snapshot_version_for_tables,
      ObTabletTableIterator &iter,
      const bool allow_no_ready_read);
  int set_tablet_status(
      const common::ObTabletID &tablet_id,
      const ObTabletCreateDeleteMdsUserData &tablet_status,
      mds::MdsCtx &ctx);
  int replay_set_tablet_status(
      const common::ObTabletID &tablet_id,
      const share::SCN &scn,
      const ObTabletCreateDeleteMdsUserData &tablet_status,
      mds::MdsCtx &ctx);
  int set_ddl_info(
      const common::ObTabletID &tablet_id,
      const ObTabletBindingMdsUserData &ddl_info,
      mds::MdsCtx &ctx,
      const int64_t timeout_us);
  int replay_set_ddl_info(
      const common::ObTabletID &tablet_id,
      const share::SCN &scn,
      const ObTabletBindingMdsUserData &ddl_info,
      mds::MdsCtx &ctx);
  int set_ddl_complete(
      const common::ObTabletID &tablet_id,
      const mds::DummyKey &key,
      const ObTabletDDLCompleteMdsUserData &ddl_complete,
      mds::MdsCtx &ctx,
      const int64_t timeout);
  int replay_set_ddl_complete(
      const common::ObTabletID &tablet_id,
      const share::SCN &scn,
      const mds::DummyKey &key,
      const ObTabletDDLCompleteMdsUserData &ddl_data,
      mds::MdsCtx &ctx);

  // DAS interface
  int table_scan(
      ObTabletHandle &tablet_handle,
      ObTableScanIterator &iter,
      ObTableScanParam &param);
  int table_rescan(
      ObTabletHandle &tablet_handle,
      ObTableScanParam &param,
      common::ObNewRowIterator *result);
  int get_multi_ranges_cost(
      const common::ObTabletID &tablet_id,
      const int64_t timeout_us,
      const common::ObIArray<common::ObStoreRange> &ranges,
      int64_t &total_size);
  int split_multi_ranges(
      const common::ObTabletID &tablet_id,
      const int64_t timeout_us,
      const ObIArray<ObStoreRange> &ranges,
      const int64_t expected_task_count,
      common::ObIAllocator &allocator,
      ObArrayArray<ObStoreRange> &multi_range_split_array);
  int estimate_row_count(
      const ObTableScanParam &param,
      const ObTableScanRange &scan_range,
      const int64_t timeout_us,
      common::ObIArray<ObEstRowCountRecord> &est_records,
      int64_t &logical_row_count,
      int64_t &physical_row_count,
      bool *lower_bound);
  int inner_estimate_block_count_and_row_count(
      ObTabletTableIterator &tablet_iter,
      int64_t &macro_block_count,
      int64_t &micro_block_count,
      int64_t &sstable_row_count,
      int64_t &memtable_row_count);
  int estimate_block_count_and_row_count(
      const common::ObTabletID &tablet_id,
      const int64_t timeout_us,
      int64_t &macro_block_count,
      int64_t &micro_block_count,
      int64_t &sstable_row_count,
      int64_t &memtable_row_count);
  int scan_block_stat(
      const ObTabletHandle &tablet_handle,
      ObBlockStatScanParam &scan_param,
      ObBlockStatIterator &iter);

  // iterator
  int build_tablet_iter(ObLSTabletIterator &iter, const bool except_ls_inner_tablet = false);
  int build_tablet_iter(ObLSTabletAddrIterator &iter);


  int build_tablet_with_batch_tables(
      const ObTabletID &tablet_id,
      const ObBatchUpdateTableStoreParam &param);
  int get_all_tablet_ids(const bool except_ls_inner_tablet, common::ObIArray<ObTabletID> &tablet_id_array);
  uint64_t get_catalog_revision() const
  {
    return catalog_revision_.load(std::memory_order_acquire);
  }
  static bool is_catalog_revision_stable(const uint64_t revision)
  {
    return (revision & UINT32_MAX) == 0;
  }

  int flush_mds_table(int64_t recycle_scn);

  int check_tablet_no_active_memtable(const ObIArray<ObTabletID> &tablet_list, bool &has);

private:
  class GetAllTabletIDOperator final
  {
  public:
    explicit GetAllTabletIDOperator(common::ObIArray<common::ObTabletID> &tablet_ids,
        const bool except_ls_inner_tablet = false)
    : except_ls_inner_tablet_(except_ls_inner_tablet), tablet_ids_(tablet_ids) {}
    ~GetAllTabletIDOperator() = default;
    int operator()(const common::ObTabletID &tablet_id);
  private:
    bool except_ls_inner_tablet_;
    common::ObIArray<common::ObTabletID> &tablet_ids_;
  };
  class DestroyMemtableAndMemberAndMdsTableOperator final
  {
  public:
    DestroyMemtableAndMemberAndMdsTableOperator(ObLSTabletService *tablet_svr)
      : tablet_svr_(tablet_svr) {}
    ~DestroyMemtableAndMemberAndMdsTableOperator() = default;
    int operator()(const common::ObTabletID &tablet_id);
    common::ObTabletID cur_tablet_id_;
    ObLSTabletService *tablet_svr_;
  };
  class SetMemtableFrozenOperator final
  {
  public:
    SetMemtableFrozenOperator(ObLSTabletService *tablet_svr)
      : tablet_svr_(tablet_svr) {}
    ~SetMemtableFrozenOperator() = default;
    int operator()(const common::ObTabletID &tablet_id);
    common::ObTabletID cur_tablet_id_;
    ObLSTabletService *tablet_svr_;
  };
  class ObUpdateDDLCommitSCN final : public ObITabletMetaModifier
  {
  public:
    explicit ObUpdateDDLCommitSCN(const share::SCN ddl_commit_scn) : ddl_commit_scn_(ddl_commit_scn) {}
    virtual ~ObUpdateDDLCommitSCN() = default;
    virtual int modify_tablet_meta(ObTabletMeta &meta) override;
  private:
    const share::SCN ddl_commit_scn_;
    DISALLOW_COPY_AND_ASSIGN(ObUpdateDDLCommitSCN);
  };
private:
  static int safe_update_cas_tablet(
      const ObTabletMapKey &key,
      const ObMetaDiskAddr &addr,
      const ObTabletHandle &old_handle,
      ObTabletHandle &new_handle,
      ObTimeGuard &time_guard);
  static int safe_update_cas_empty_shell(
      const ObTabletMapKey &key,
      const ObTabletHandle &old_handle,
      ObTabletHandle &new_handle,
      ObTimeGuard &time_guard);
  int safe_create_cas_tablet(
      const ObTabletID &tablet_id,
      const ObMetaDiskAddr &addr,
      ObTabletHandle &tablet_handle,
      ObTimeGuard &time_guard, bool native_storage = false, bool pending_backfill = false);
  void report_tablet_to_rs(const common::ObTabletID &tablet_id);
  void report_tablet_to_rs(const common::ObIArray<common::ObTabletID> &tablet_id_array);

  int direct_get_tablet(
      const common::ObTabletID &tablet_id,
      ObTabletHandle &handle);
  int inner_table_scan(
      ObTabletHandle &tablet_handle,
      ObTableScanIterator &iter,
      ObTableScanParam &param);
  int get_tablet_addr(const ObTabletMapKey &key, ObMetaDiskAddr &addr);
  int has_tablet(
      const common::ObTabletID &tablet_id,
      bool &b_exist);
  int persist_new_tablet(
      const common::ObTabletID &tablet_id,
      const common::ObTabletID &data_tablet_id,
      const LobTabletBinding &binding,
      const share::SCN &create_scn,
      int64_t snapshot_version,
      const ObCreateTabletSchema &create_tablet_schema,
      bool need_create_empty_major_sstable,
      const share::SCN &clog_checkpoint_scn,
      bool micro_index_clustered,
      const share::ObForkTabletInfo &fork_info = share::ObForkTabletInfo(), bool native_storage = false,
      bool rebuild_rows = false);
  int refresh_tablet_addr(
      const common::ObTabletID &tablet_id,
      const ObUpdateTabletPointerParam &param,
      ObTabletHandle &tablet_handle);
  int do_remove_tablet(
      const common::ObTabletID &tablet_id);
  int inner_remove_tablet(
      const common::ObTabletID &tablet_id);
  int rollback_remove_tablet_without_lock(
      const common::ObTabletID &tablet_id);
  int delete_all_tablets();
  int offline_build_tablet_without_memtable_();
  int offline_gc_uncommitted_tablets_();
  int offline_destroy_memtable_and_mds_table_();

  static int prepare_scan_table_param(
      ObTableScanParam &param,
      share::schema::ObMultiVersionSchemaService &schema_service);
  int inner_get_read_tables(
      const common::ObTabletID tablet_id,
      const int64_t timeout_us,
      const int64_t snapshot_version_for_tablet,
      const int64_t snapshot_version_for_tables,
      ObTabletTableIterator &iter,
      const bool allow_no_ready_read,
      const ObMDSGetTabletMode mode);

private:
  friend class ObLSTabletIterator;
  friend class ObLSTabletAddrIterator;
  friend class ObTabletCreateMdsHelper;
  friend class ObLSTabletFastIter;

  ObLS *ls_;
  mds::ObMdsTableMgr mds_table_mgr_;
  ObTabletIDSet tablet_id_set_;
  common::ObBucketLock bucket_lock_; // for tablet update, not for dml
  std::atomic<uint64_t> catalog_revision_{0};
  bool is_inited_;
  bool is_stopped_;
};

inline int64_t ObLSTabletService::get_tablet_count() const
{
  return tablet_id_set_.size();
}
} // namespace storage
} // namespace oceanbase

#endif // OCEANBASE_STORAGE_OB_LS_TABLET_SERVICE
