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

#ifndef OCEABASE_STORAGE_OB_LS_
#define OCEABASE_STORAGE_OB_LS_

#include <vector>
#include <memory>
#include <mutex>
#include "lib/utility/ob_print_utils.h"
#include "share/ob_delegate.h"
#include "lib/worker.h"
#include "storage/ls/ob_ls_lock.h"
#include "storage/ls/ob_ls_tablet_service.h"
#include "storage/ls/ob_ls_fo_handler.h"
#include "storage/ls/ob_ls_meta.h"
#include "storage/ls/ob_freezer.h"
#include "storage/ls/ob_ls_sync_tablet_seq_handler.h"
#include "storage/ls/ob_ls_ddl_log_handler.h"
#include "storage/ls/ob_ls_wrs_handler.h"
#include "storage/ls/ob_ls_reserved_snapshot_mgr.h"
#include "storage/ls/ob_ls_storage_clog_handler.h"
#include "storage/checkpoint/ob_checkpoint_executor.h"
#include "share/ls/ob_restore_status.h"
#include "storage/checkpoint/ob_data_checkpoint.h"
#include "storage/ls/ob_keep_alive_ls_handler.h"
#include "logservice/applyservice/ob_log_apply_service.h"
#include "logservice/replayservice/ob_replay_handler.h"
#include "logservice/localservice/ob_local_log_handler_set.h"
#include "logservice/ob_log_handler.h"
#include "storage/tx_storage/ob_tablet_gc_service.h"
#include "storage/tx_storage/ob_empty_shell_task.h"
#include "data_plane/vector/ob_i_vector_index_runtime.h"
#include "storage/ls/ob_freezer_define.h"

namespace oceanbase::storage_io { struct BlockOwner; }

namespace oceanbase
{
namespace share
{
class SCN;
namespace schema { class ObTableSchema; }
}
namespace transaction
{
class ObTransID;
}
namespace compaction
{
class ObCompactionScheduleIterator;
}
namespace storage
{
namespace tablet_storage_rs { struct StoreHandle; }

struct ObLSVTInfo
{
  int64_t tablet_count_;
  share::SCN weak_read_scn_;
  share::SCN checkpoint_scn_;
  //TODO SCN
  int64_t checkpoint_lsn_;
  share::SCN tablet_change_checkpoint_scn_;
  bool tx_blocked_;
  TO_STRING_KV(K_(tablet_count),
               K_(weak_read_scn),
               K_(checkpoint_scn),
               K_(checkpoint_lsn),
               K_(tablet_change_checkpoint_scn),
               K_(tx_blocked));
};
class ObIComponentFactory;
class RustTransactionRuntime;
class TransactionEngineLease;
class TransactionEffectSource;

class ObLS
{
public:
  typedef common::ObLatch RWLock;
  friend ObLSLockGuard;
  friend class ObFreezer;
  friend class checkpoint::ObDataCheckpoint;
  friend class ObLSSwitchChecker;
public:
  static const share::SCN LS_INNER_TABLET_FROZEN_SCN;
public:
  class RDLockGuard
  {
    static const int64_t LOCK_CONFLICT_WARN_TIME = 100 * 1000; // 100 ms
  public:
    [[nodiscard]] explicit RDLockGuard(RWLock &lock, const int64_t abs_timeout_us = INT64_MAX);
    ~RDLockGuard();
    inline int get_ret() const { return ret_; }
  private:
    RWLock &lock_;
    int ret_;
    int64_t start_ts_;
  private:
    DISALLOW_COPY_AND_ASSIGN(RDLockGuard);
  };
  class WRLockGuard
  {
    static const int64_t LOCK_CONFLICT_WARN_TIME = 100 * 1000; // 100 ms
  public:
    [[nodiscard]] explicit WRLockGuard(RWLock &lock, const int64_t abs_timeout_us = INT64_MAX);
    ~WRLockGuard();
    inline int get_ret() const { return ret_; }
  private:
    RWLock &lock_;
    int ret_;
    int64_t start_ts_;
  private:
    DISALLOW_COPY_AND_ASSIGN(WRLockGuard);
  };
public:
  explicit ObLS(storage_io::BlockOwner &block_file);
  virtual ~ObLS();
  int init(const ObRestoreStatus &restore_status,
           const share::SCN &create_scn,
           const wal::LSN &clog_base_lsn);
  // I am ready to work now.
  int stop();
  void wait();
  int prepare_for_safe_destroy();
  void destroy();
  int offline();
  int online();
  int online_without_lock();
  int online_in_replay_mode_without_lock();
  // Caller holds the LS lock, and physical tablet installation has finished.
  int prepare_restored_transaction_runtime();
  int resolve_pending_row(uint64_t id, uint64_t sequence, bool &pending, int64_t &commit_version);
  int pending_row_resolution_scn(uint64_t &scn);
  bool is_offline() const
  { return running_state_.is_offline(); }
  bool is_stopped() const
  { return running_state_.is_stopped(); }
  int64_t get_switch_epoch() const { return ATOMIC_LOAD(&switch_epoch_); }
  ObLSWRSHandler *get_ls_wrs_handler() { return &ls_wrs_handler_; }
  storage_io::BlockOwner &block_file() const { return block_file_; }
  ObLSTabletService *get_tablet_svr() { return &ls_tablet_svr_; }
  ObFreezer *get_freezer() { return &ls_freezer_; }
  checkpoint::ObCommonCheckpointSet &get_checkpoint_units() { return checkpoint_units_; }
  checkpoint::ObCheckpointExecutor *get_checkpoint_executor() { return &checkpoint_executor_; }
  checkpoint::ObDataCheckpoint *get_data_checkpoint() { return &data_checkpoint_; }
  transaction::ObKeepAliveLSHandler *get_keep_alive_ls_handler() { return &keep_alive_ls_handler_; }
  ObLSDDLLogHandler *get_ddl_log_handler() { return &ls_ddl_log_handler_; }
  // ObObLogHandler interface:
  // get the log_service pointer
  logservice::ObLogHandler *get_log_handler() { return &log_handler_; }

  //remove member handler

  checkpoint::ObTabletGCHandler *get_tablet_gc_handler() { return &tablet_gc_handler_; }
  checkpoint::ObTabletEmptyShellHandler *get_tablet_empty_shell_handler() { return &tablet_empty_shell_handler_; }

  // get ls info
  int get_ls_info(ObLSVTInfo &ls_info);
  // set disk state of ls.
  int set_start_work_state();
  int set_start_restore_state();
  int set_remove_state();
  ObLSPersistentState get_persistent_state() const;
  int finish_create_ls();

  // create myself at disk
  // @param[in] wal_base_info, all the info that wal needed
  int create_ls(const wal::BaseInfo &wal_base_info);
  // load ls info from disk
  int load_ls();
  // remove the durable info of myself from disk.
  int remove_ls();
  // create all the inner tablet.

  // get only the meta of ls.
  const ObLSMeta &get_ls_meta() const { return ls_meta_; }
  // get current ls meta.
  // @param[out] ls_meta, store ls's current meta.
  int get_ls_meta(ObLSMeta &ls_meta) const;
  int get_physical_restore_base(
      ObLSMeta &ls_meta,
      share::SCN &checkpoint_scn,
      std::vector<uint8_t> &transaction_checkpoint);
  // update the ls meta of ls.
  // @param[in] ls_meta, which is used to update the ls's meta.
  int set_ls_meta(const ObLSMeta &ls_meta);
  int update_meta_for_physical_restore(const ObLSMeta &source_meta);

  int finish_storage_meta_replay();

  // get tablet while replaying clog
  int replay_get_tablet(const common::ObTabletID &tablet_id,
                        const share::SCN &scn,
                        const bool is_update_mds_table,
                        ObTabletHandle &handle,
                        const transaction::ObTransID *row_owner = nullptr) const;
  // get tablet but don't check user_data while replaying clog, because user_data may not exist.
  int replay_get_tablet_no_check(
      const common::ObTabletID &tablet_id,
      const share::SCN &scn,
      const bool replay_allow_tablet_not_exist,
      ObTabletHandle &tablet_handle) const;

  int flush_to_recycle_clog();
  int flush_native_tablet_through(const tablet_storage_rs::StoreHandle &store,
                                  const ObTablet &tablet, uint64_t cutoff);
  int finish_native_major_merge(const tablet_storage_rs::StoreHandle &store,
                                const ObTablet &tablet, uint64_t cutoff);
  int try_sync_reserved_snapshot(const int64_t new_reserved_snapshot, const bool update_flag);
  int check_can_replay_clog(bool &can_replay);
  int check_ls_need_online(bool &need_online);
  int update_tablet_to_empty_shell(const common::ObTabletID &tablet_id);

  TO_STRING_KV(K_(running_state), K_(ls_meta), K_(switch_epoch), K_(log_handler) ,K_(is_inited),
    K_(tablet_gc_handler));
private:
  friend class ObLSService;
  friend class ObLSTabletService;
  enum class LocalLogMode
  {
    APPEND,
    REPLAY,
  };

  int stop_();
  void wait_();
  int prepare_for_safe_destroy_();
  int offline_();
  int offline_compaction_();
  int online_compaction_();
  int prepare_online_();
  int online_without_lock_(const LocalLogMode log_mode);
  int read_rust_transaction_restore_checkpoint_(std::vector<uint8_t> &image);
  int flush_rust_transaction_checkpoint_();
  bool checkpoint_allows_tablet_release_(const common::ObTabletID &tablet_id);
  int publish_rust_transaction_checkpoint_();
  int materialize_rust_tablets_(uint64_t minimum, int64_t deadline_us, bool installed_only = false);
  int resume_installed_rust_eviction_(const ObTabletID &tablet_id, int64_t deadline_us,
                                     TransactionEngineLease &lease, bool no_pending_sstables = false);
  int materialize_rust_tablet_(const ObTabletID &tablet_id, uint64_t minimum, int64_t deadline_us,
                              const TransactionEffectSource *effect_source = nullptr,
                              const share::schema::ObTableSchema *effect_schema = nullptr,
                              int64_t effect_storage_schema_version = 0,
                              bool allow_truncate_info = false, bool include_pending = true);
  int online_local_log_(const LocalLogMode log_mode);
  int finish_local_replay_(int64_t deadline_us);
  int start_local_log_(const int64_t deadline_us = INT64_MAX,
                       const bool activate_handlers = true);
  int stop_local_log_(const int64_t deadline_us = INT64_MAX);
  int prepare_local_append_(const int64_t deadline_us);
  int activate_local_append_();
  int fence_local_append_(int64_t deadline_us);
  int update_tablet_table_store_without_lock_(
      const ObTabletID &tablet_id,
      const ObUpdateTableStoreParam &param,
      ObTabletHandle &handle);
  int offline_advance_epoch_();
  int online_advance_epoch_();
  int register_to_service_();
  int register_common_service();
  int register_local_services_();

  void unregister_from_service_();
  void unregister_common_service_();
  void unregister_local_services_();
public:
  // ObLSMeta interface:
  int update_id_meta(const int64_t service_type,
                     const int64_t limited_id,
                     const share::SCN &latest_scn,
                     const bool persist_change)
  {
    return ls_meta_.update_id_meta(service_type, limited_id, latest_scn, persist_change);
  }
  // protect in ls lock
  int set_clog_checkpoint(const wal::LSN &clog_checkpoint_lsn,
                          const share::SCN &clog_checkpoint_scn,
                          const bool persist_change)
  {
    return ls_meta_.set_clog_checkpoint(clog_checkpoint_lsn, clog_checkpoint_scn, persist_change);
  }
  CONST_DELEGATE_WITH_RET(ls_meta_, get_clog_checkpoint_scn, share::SCN);
  share::SCN rust_transaction_checkpoint_scn() const
  {
    return rust_transaction_checkpoint_scn_.atomic_load();
  }
  DELEGATE_WITH_RET(ls_meta_, get_clog_base_lsn, wal::LSN);
  CONST_DELEGATE_WITH_RET(ls_meta_, get_tablet_change_checkpoint_scn, share::SCN);
  DELEGATE_WITH_RET(ls_meta_, set_tablet_change_checkpoint_scn, int);
  int set_tablet_change_checkpoint_scn(const share::SCN &tablet_change_checkpoint_scn)
  {
    return ls_meta_.set_tablet_change_checkpoint_scn(tablet_change_checkpoint_scn);
  }
  int set_restore_status(const ObRestoreStatus &restore_status);
  // get restore status
  // @param [out] restore status.
  // int get_restore_status(share::ObRestoreStatus &status);
  DELEGATE_WITH_RET(ls_meta_, get_restore_status, int);
  // ObLSTabletService interface:
  // update tablet by checkpoint
  // @param [in] key, key of tablet that will be updated
  // @param [in] new_addr, new addr of the tablet
  // @param [out] new_handle, new tablet handle
  // get a tablet handle
  // @param [in] tablet_id, the tablet needed
  // @param [out] handle, store the tablet and inc ref.
  // @param [in] timeout_us, timeout(mircosecond) for get tablet
  // @param [in] mode, read mds tablet isolation level
  int get_tablet(
      const common::ObTabletID &tablet_id,
      ObTabletHandle &handle,
      const int64_t timeout_us = ObTabletCommon::DEFAULT_GET_TABLET_DURATION_US,
      const ObMDSGetTabletMode mode = ObMDSGetTabletMode::READ_READABLE_COMMITED)
  {
    return ls_tablet_svr_.get_tablet(tablet_id, handle, timeout_us, mode);
  }
 // get ls tablet iterator
  // @param [out] iterator, ls tablet iterator to iterate all tablets in ls
  // int build_tablet_iter(ObLSTabletIterator &iter);
  DELEGATE_WITH_RET(ls_tablet_svr_, build_tablet_iter, int);
  DELEGATE_WITH_RET(ls_tablet_svr_, get_catalog_revision, uint64_t);
  // update medium compaction info for tablet
  DELEGATE_WITH_RET(ls_tablet_svr_, update_medium_compaction_info, int);
  DELEGATE_WITH_RET(ls_tablet_svr_, remove_tablet, int);
  DELEGATE_WITH_RET(ls_tablet_svr_, get_tablet_without_memtables, int);
  DELEGATE_WITH_RET(ls_tablet_svr_, update_tablet_restore_status, int);
  DELEGATE_WITH_RET(ls_tablet_svr_, flush_mds_table, int);
  DELEGATE_WITH_RET(ls_tablet_svr_, get_tablet_with_timeout, int);
  DELEGATE_WITH_RET(ls_tablet_svr_, get_mds_table_mgr, int);
  // check that tablets have no active memtable
  DELEGATE_WITH_RET(ls_tablet_svr_, check_tablet_no_active_memtable, int);

  // disable clog sync.
  // with ls read lock and log write lock.
  // WARNING: must has ls read lock and log write lock.
  // @brief, disable replay for current ls.
  // with ls read lock and log write lock.
  // WARNING: must has ls read lock and log write lock.
  // @brief, get max decided log scn considering both apply and replay.
  // @param[out] share::SCN&, max decided log scn.
  DELEGATE_WITH_RET(log_handler_, get_max_decided_scn, int);
  // @brief append count bytes from the buffer starting at buf to the wal handle, return the LSN and timestamp
  // @param[in] const void *, the data buffer.
  // @param[in] const uint64_t, the length of data buffer.
  // @param[in] const int64_t, the base timestamp(ns), wal will ensure that the return tiemstamp will greater
  //            or equal than this field.
  // @param[in] const bool, decide this append option whether need block thread.
  // @param[int] AppendCb*, the callback of this append option, log handler will ensure that cb will be called after log has been committed
  // @param[out] LSN&, the append position.
  // @param[out] int64_t&, the append timestamp.
  // @retval
  //    OB_SUCCESS
  DELEGATE_WITH_RET(log_handler_, append, int);
  DELEGATE_WITH_RET(log_handler_, get_end_scn, int);
  DELEGATE_WITH_RET(log_handler_, get_end_lsn, int);

  DELEGATE_WITH_RET(checkpoint_units_, get_common_checkpoint_info, int);
  // Check whether all the transactions that modify the specified tablet before
  // a schema version are finished.
  // @param [in] schema_version: the schema_version to check
  // @param [out] block_tx_id: a running transaction that modify the tablet before schema version.
  // Return Values That Need Attention:
  // @return OB_EAGAIN: Some TxCtx that has modify the tablet before schema
  // version is running;
  // int check_modify_schema_elapsed(const common::ObTabletID &tablet_id,
  //                                 const int64_t schema_version,
  //                                 ObTransID &block_tx_id);
  int check_modify_schema_elapsed(const common::ObTabletID &tablet_id,
                                int64_t schema_version, transaction::ObTransID &block_tx_id);
  // Check whether all the transactions that modify the specified tablet before
  // a timestamp are finished.
  // @param [in] timestamp: the timestamp to check
  // @param [out] block_tx_id: a running transaction that modify the tablet before timestamp.
  // Return Values That Need Attention:
  // @return OB_EAGAIN: Some TxCtx that has modify the tablet before timestamp
  // is running;
  // int check_modify_time_elapsed(const common::ObTabletID &tablet_id,
  //                               const int64_t timestamp,
  //                               ObTransID &block_tx_id);
  int check_modify_time_elapsed(const common::ObTabletID &tablet_id,
                                int64_t timestamp, transaction::ObTransID &block_tx_id);
  // get tx start session_id in ls tx service
  // @param [in] tx_id: wish to get this tx_id start session_id
  // @param [out] session_id: session_id of this tx_id
  // ObReplayHandler interface:
  DELEGATE_WITH_RET(replay_handler_, replay, int);

  /**
   * @brief freeze this logstream
   *
   * @param[in] is_sync if is_sync == true, call logstream_freeze_task directly. Or commit an async task to execute
   * logstream_freeze_task
   * @param[in] abs_timeout_ts only used when is_sync == true, 0 as default, which means retry for
   *            ObFreezer::SYNC_FREEZE_DEFAULT_RETRY_TIME seconds
   * @param[in] source means the input source of the freeze
   */
  int logstream_freeze(const bool is_sync,
                       const int64_t abs_timeout_ts = 0,
                       const ObFreezeSourceFlag source = ObFreezeSourceFlag::INVALID_SOURCE);
  int logstream_freeze_task(const int64_t abs_timeout_ts, bool materialize_transaction_rows);
  int64_t prepare_transaction_writeback(const int64_t limit, common::ObIArray<ObTabletID> &writeback);
  int writeback_transaction_tablet(const ObTabletID &id);

  int tablet_freeze(const ObTabletID &tablet_id,
                    const bool is_sync,
                    const int64_t input_abs_timeout_ts = 0,
                    const bool need_rewrite_meta = false,
                    const ObFreezeSourceFlag source = ObFreezeSourceFlag::INVALID_SOURCE);
  /**
   * @brief freeze one or multiple tablets. if is_sync is true, retry until timeout. or commit an async task and retry
   * till die
   *
   * @param[in] tablet_ids
   * @param[in] is_sync if is_sync == true, call tablet_freeze_task directly. Or commit an async task to execute
   * logstream_freeze_task
   * @param[in] need_rewrite_meta
   * @param[in] abs_timeout_ts only used when is_sync == true, 0 as default, which means retry for
   *            ObFreezer::SYNC_FREEZE_DEFAULT_RETRY_TIME seconds
   * @param[in] source means the input source of the freeze
   */
  int tablet_freeze(const ObIArray<ObTabletID> &tablet_ids,
                    const bool is_sync,
                    const int64_t abs_timeout_ts = 0,
                    const bool need_rewrite_meta = false,
                    const ObFreezeSourceFlag source = ObFreezeSourceFlag::INVALID_SOURCE);
  int tablet_freeze_task(const ObIArray<ObTabletID> &tablet_ids,
                         const bool need_rewrite_meta,
                         const bool is_sync,
                         const int64_t abs_timeout_ts,
                         const int64_t freeze_epoch,
                         bool *rust_materialization_pending = nullptr);


  // ObCheckpointExecutor interface:
  DELEGATE_WITH_RET(checkpoint_executor_, get_checkpoint_info, int);
  // advance the checkpoint of this ls
  // @param [in] abs_timeout_ts, wait until timeout if lock conflict
  int advance_checkpoint_by_flush(share::SCN recycle_scn,
                                  const int64_t abs_timeout_ts = INT64_MAX,
                                  const bool is_global_freeze = false,
                                  const ObFreezeSourceFlag source = ObFreezeSourceFlag::INVALID_SOURCE);
  int materialize_effect_source(const ObTabletID &source_tablet, uint64_t through,
                                const TransactionEffectSource &effect_source,
                                const share::schema::ObTableSchema &effect_schema,
                                int64_t effect_storage_schema_version,
                                bool allow_truncate_info = false);
  int prepare_data_for_major_freeze(const share::SCN &cutoff, int64_t deadline_us);

  // ObDataCheckpoint interface:
  DELEGATE_WITH_RET(data_checkpoint_, get_freezecheckpoint_info, int);
  DELEGATE_WITH_RET(keep_alive_ls_handler_, get_min_start_scn, void);
  DELEGATE_WITH_RET(keep_alive_ls_handler_, clear_keep_alive_smaller_scn_info, void);

  // update tablet table store here do not using Macro because need lock ls and tablet
  // update table store for tablet
  // @param [in] tablet_id, the tablet id for target tablet
  // @param [in] param, parameters needed to update tablet
  // @param [out] handle, new tablet handle
  int update_tablet_table_store(
      const ObTabletID &tablet_id,
      const ObUpdateTableStoreParam &param,
      ObTabletHandle &handle);
  int update_tablet_table_store(
      const ObTabletHandle &old_tablet_handle,
      const ObIArray<storage::ObITable *> &tables);
  int build_tablet_with_batch_tables(
      const ObTabletID &tablet_id,
      const ObBatchUpdateTableStoreParam &param);
  int build_new_tablet_from_mds_table(
      compaction::ObTabletMergeCtx &ctx,
      const common::ObTabletID &tablet_id,
      const ObTableHandleV2 &mds_mini_sstable_handle,
      const share::SCN &flush_scn,
      ObTabletHandle &handle);
  DELEGATE_WITH_RET(reserved_snapshot_mgr_, replay_reserved_snapshot_log, int);
  DELEGATE_WITH_RET(reserved_snapshot_mgr_, get_min_reserved_snapshot, int64_t);
  DELEGATE_WITH_RET(reserved_snapshot_mgr_, add_dependent_medium_tablet, int);
  DELEGATE_WITH_RET(reserved_snapshot_mgr_, del_dependent_medium_tablet, int);

private:
  int prepare_rust_transaction_runtime_(LocalLogMode log_mode);
  void record_async_freeze_tablets_(const ObIArray<ObTabletID> &tablet_ids, const int64_t epoch);
  int inner_build_tablet_with_batch_tables_(
      const ObTabletID &tablet_id,
      const ObBatchUpdateTableStoreParam &param);
private:
  // StorageBaseUtil
  // table manager: create, remove and guard get.
  ObLSTabletService ls_tablet_svr_;
  // log service for ls
  // log_service manager: create, remove and get
  logservice::ObLogHandler log_handler_;
  logservice::ObLocalLogHandlerSet local_log_handler_set_;
  // for log replay
  logservice::ObReplayHandler replay_handler_;
  std::unique_ptr<RustTransactionRuntime> rust_transaction_runtime_;

  // for obIcheckpoint manager
  checkpoint::ObCheckpointExecutor checkpoint_executor_;
  checkpoint::ObCommonCheckpointSet checkpoint_units_;
  std::mutex rust_transaction_checkpoint_mutex_;
  // Protected by rust_transaction_checkpoint_mutex_. Scan once after startup.
  bool rust_transaction_pending_sstables_ = true;
  share::SCN rust_transaction_checkpoint_scn_ = share::SCN::min_scn();
  // for ls freeze
  ObFreezer ls_freezer_;
  // for FO
  // ObLSFailoverHandler ls_failover_handler_;
  // for restore
  checkpoint::ObDataCheckpoint data_checkpoint_;
  // handler for TABLET_SEQ_SYNC_LOG
  ObLSSyncTabletSeqHandler ls_sync_tablet_seq_handler_;
  // log handler for DDL
  ObLSDDLLogHandler ls_ddl_log_handler_;
  // interface for submit keep alive log
  transaction::ObKeepAliveLSHandler keep_alive_ls_handler_;

  ObLSWRSHandler ls_wrs_handler_;
  // for tablet gc
  checkpoint::ObTabletGCHandler tablet_gc_handler_;
  // for update tablet to empty shell
  checkpoint::ObTabletEmptyShellHandler tablet_empty_shell_handler_;
  // record reserved snapshot
  ObLSReservedSnapshotMgr reserved_snapshot_mgr_;
  ObLSResvSnapClogHandler reserved_snapshot_clog_handler_;
  ObMediumCompactionClogHandler medium_compaction_clog_handler_;
  template <typename GetReplay, typename GetLocal, typename GetCheckpoint>
  int register_log_handlers_(logservice::ObLogBaseType type,
                             GetReplay get_replay, GetLocal get_local, GetCheckpoint get_checkpoint);
  int register_vector_index_log_handler_(
      logservice::ObLogBaseType type,
      data_plane::ObIVectorIndexLogHandler &handler);
  void unregister_log_handlers_(logservice::ObLogBaseType type);
  int register_composition_log_handler_(logservice::ObLogBaseType type);
  int init_vector_idx_scheduler_();
  void stop_vector_idx_scheduler_();
  void destroy_vector_idx_scheduler_();
  // table_api removed from build: the vector index scheduler used to be hosted by
  // table::ObTenantTabletTTLMgr (together with tablet TTL); only the vector index
  // scheduler part is preserved here, driven by its own timer.
  data_plane::ObIVectorIndexScheduler *vector_idx_scheduler_;
  common::ObTimer vector_idx_scheduler_timer_;
private:
  storage_io::BlockOwner &block_file_;
  bool is_inited_;
  
  // set running state of ls.
  // WARN: MUST PROTECT WITH LS LOCK.
  ObLSRunningState running_state_;
  uint64_t switch_epoch_;// started from 0, odd means online, even means offline
  bool is_local_append_mode_;
  ObLSMeta ls_meta_;
  ObLSLock lock_;
  // this is used for the meta lock, and will be removed later
  RWLock meta_rwlock_;

};

}
}
#endif
