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

#ifndef OCEABASE_STORAGE_LS_SERVICE_
#define OCEABASE_STORAGE_LS_SERVICE_

#include <deque>
#include <functional>
#include <condition_variable>
#include <mutex>
#include <optional>
#include <vector>
#include "storage/tablet/ob_batch_create_tablet_arg.h"
#include "lib/allocator/ob_concurrent_fifo_allocator.h"          // ObConcurrentFIFOAllocator
#include "storage/ls/ob_ls.h"

namespace oceanbase
{
namespace common::occam
{
class ObOccamThreadPool;
}
namespace data_plane
{
class ILocalTransaction;
struct LocalRollbackResult;
}
namespace transaction::transaction_rs
{
struct SnapshotHandle;
struct TransactionResult;
}
namespace storage
{
class ObLS;
struct ObLSMeta;
class TransactionEngineLease;

// Maintain the single local log stream and its persistent metadata/checkpoint.
class ObLSService
{
  static const int64_t DEFAULT_LOCK_TIMEOUT = 60_s;
public:
  int64_t break_point = -1; // just for test
public:
  ObLSService();
  ~ObLSService();

  int init(storage_io::BlockOwner &block_file);
  int start();
  int stop();
  int wait();
  void destroy();
public:
  // create a LS
  int create_ls();
  int create_ls_for_restore(
      const wal::BaseInfo &wal_base_info,
      const share::SCN &restore_checkpoint_scn,
      const std::vector<uint8_t> &transaction_checkpoint);
  int update_ls_meta_for_physical_restore(const ObLSMeta &source_meta);

  // create a LS for replay or update LS's meta
  // @param [in] the epoch increases monotonically in database scope when an LS is created
  // @param [in] ls_meta, all the parameters that is needed to create a LS for replay
  int replay_create_ls(const ObLSMeta &ls_meta);
  // create a LS for replay or update LS's meta
  // @param [in] ls_meta, all the parameters that is needed to create a LS for replay
  // get the only log stream in seekdb.
  int get_ls(ObLS *&ls);
  void run_registered_freeze(uint64_t generation, bool log_stream);
  // Returns whether the LS uses Rust transactions, with zero while its engine is unavailable.
  bool get_rust_read_retention_floor(int64_t &version);
  int lease_transaction_engine(TransactionEngineLease &lease, int64_t deadline_us);
  data_plane::LocalRollbackResult rollback_transaction(
      std::unique_ptr<data_plane::ILocalTransaction> &tx, int64_t deadline_us);
  int dispatch_commit_response(const std::function<void()> &complete);
  int admit_transaction_read(
      std::optional<::rust::Box<transaction::transaction_rs::SnapshotHandle>> &snapshot,
      int64_t deadline_us, bool include_applied_wal = false);

  int refresh_bounded_transaction_read(int64_t deadline_us);
  int admit_bounded_transaction_read(
      std::optional<::rust::Box<transaction::transaction_rs::SnapshotHandle>> &snapshot,
      int64_t max_stale_us, int64_t deadline_us);
  int lookup_transaction_outcome(uint64_t transaction_id,
      transaction::transaction_rs::TransactionResult &outcome, int64_t deadline_us);
  int get_transaction_snapshot_version(share::SCN &version);
  int get_weak_read_snapshot_version(int64_t max_stale_us, share::SCN &version);

  int fence_local_transactions(const int64_t deadline_us);
  int fence_local_append(const int64_t deadline_us);
  int prepare_local_append(const int64_t deadline_us);
  int activate_local_append();

  // Remove an incompletely created LS after recovery.
  int finish_ls_recovery();
  // online the log stream
  int online_ls();

  TO_STRING_KV(K_(is_inited));
private:
  enum class ObLSCreateState {
      CREATE_STATE_INIT = 0, // begin
      CREATE_STATE_LS_ALLOCATED = 1,
      CREATE_STATE_PUBLISHED = 2,
      CREATE_STATE_WAL_ENABLED = 3,
      CREATE_STATE_FINISH = 4
  };

  struct ObCreateLSCommonArg
  {
    share::ObServerRole server_role_;
    ObRestoreStatus restore_status_;
    share::SCN create_scn_;
    wal::BaseInfo wal_base_info_;
  };

  template <typename Visit>
  int with_transaction_runtime_(int64_t deadline_us, Visit visit);

  int create_ls_(const ObCreateLSCommonArg &arg);
  int inner_create_ls_(const ObRestoreStatus &restore_status,
                       const share::SCN &create_scn,
                       const wal::LSN &clog_base_lsn,
                       ObLS *&ls);
  int publish_ls_(ObLS *ls);
  void free_ls_(ObLS *ls);
  void remove_ls_(ObLS *ls, const bool remove_from_disk);
  int stop_and_remove_ls_(ObLS *ls, const bool remove_from_disk);
  int replay_create_ls_(const ObLSMeta &ls_meta);
  int post_create_ls_(const bool is_restore, ObLS *ls);
  void del_ls_after_create_ls_failed_(ObLSCreateState& ls_create_state, ObLS *ls);

private:
  storage_io::BlockOwner *block_file_ = nullptr;
  bool is_inited_;
  bool is_running_; // used by create/remove, only can be used after start and before stop.
  bool is_stopped_;
  bool boot_append_mode_;
  ObLS *ls_;

  common::ObConcurrentFIFOAllocator ls_allocator_;
  // protect the create and remove process
  lib::ObMutex change_lock_;
  std::mutex rollback_pool_lock_;
  std::condition_variable rollback_drained_;
  int64_t pending_rollbacks_ = 0;
  int64_t response_workers_ = 0;
  std::deque<std::function<void()>> responses_;
  std::unique_ptr<common::occam::ObOccamThreadPool> rollback_pool_;

  DISALLOW_COPY_AND_ASSIGN(ObLSService);
};

}
}
namespace oceanbase
{
namespace storage
{
int get_sys_ls_readable_scn(share::SCN &readable_scn);
}
}

#endif
