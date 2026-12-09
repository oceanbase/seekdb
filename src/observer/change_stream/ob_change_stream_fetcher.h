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
 *
 * Change Stream Fetcher: data structures for consuming CLOG by transaction.
 * Single-threaded Fetcher maintains ObCSTxInfo per tx_id and pushes committed
 * transactions into the Dispatcher ring buffer.
 */

#ifndef OB_CS_FETCHER_H_
#define OB_CS_FETCHER_H_

#include <memory>
#include <optional>
#include "lib/ob_define.h"
#include "lib/container/ob_array.h"
#include "lib/container/ob_se_array.h"
#include "lib/hash/ob_hashmap.h"
#include "lib/lock/ob_scond.h"
#include "lib/lock/ob_spin_lock.h"
#include "common/ob_tablet_id.h"
#include "share/scn.h"
#include "share/ob_thread_pool.h"
#include "lib/atomic/ob_atomic.h"
#include "share/log/types/lsn.h"
#include "logservice/wal_adapter/handle.h"
#include "logservice/wal_adapter/callback.h"
#include "rust/cxx.h"

namespace oceanbase::table_access {
class ChangeStreamCatalog;
struct StreamReadiness;
}
#include "storage/concurrency_control/ob_transaction_types.h"

namespace oceanbase
{
namespace wal
{
class Env;
}
namespace transaction::transaction_rs
{
struct CatalogCursorHandle;
struct CatalogPoll;
struct ChangeCommitInfo;
struct ChangeRowReaderHandle;
}
namespace share
{
namespace schema
{
class CatalogPublicationSignal;
}

/// Interval for refreshing the in-memory min_dep_lsn (us).
static constexpr int64_t CS_FETCHER_MIN_DEP_LSN_UPDATE_INTERVAL_US = 5 * 1000 * 1000;
/// Interval for schema version check and mode switching (us).
/// Reuses the ready proof when the runtime schema version has not changed.
static constexpr int64_t CS_FETCHER_SCHEMA_CHECK_INTERVAL_US = 10 * 1000;
/// Sleep when init checks (sql_proxy not ready, etc.).
static constexpr int64_t CS_FETCHER_INIT_RETRY_SLEEP_US = 500 * 1000;
/// Sleep when activating log consumption fails.
static constexpr int64_t CS_FETCHER_INIT_FAIL_SLEEP_US = 1000 * 1000;
/// Cond wait timeout in IDLE mode. Keep it no longer than the min_dep_lsn refresh interval.
static constexpr int64_t CS_FETCHER_IDLE_COND_WAIT_MS = 5 * 1000;
/// Sleep when caught up (OB_ITER_END).
static constexpr int64_t CS_FETCHER_ITER_END_SLEEP_US = 200 * 1000;
/// Sleep when iter.next/get_entry fails.
static constexpr int64_t CS_FETCHER_ITER_ERR_SLEEP_US = 100 * 1000;
/// tx_info_ hash bucket count.
static constexpr int64_t CS_FETCHER_TX_INFO_BUCKET_CNT = 1024;
class ObCSDispatcher;
struct NativeChangeSource;

struct ObCSTxInfo
{
  int64_t   tx_id_ = 0;
  int64_t   commit_version_ = 0;   // Used for refresh_scn and filtering.
  wal::LSN start_lsn_;           // Used by get_min_dep_lsn for log reclaim and init restart.
  int64_t   schema_version_ = 0;  // Assigned from Fetcher's current_schema_version_ at commit time.
  int64_t in_dispatch_time_ = 0;

  std::optional<::rust::Box<transaction::transaction_rs::ChangeRowReaderHandle>> native_reader_;

  ObCSTxInfo();
  ~ObCSTxInfo();
  TO_STRING_KV(K_(tx_id), K_(commit_version), K_(start_lsn), K_(schema_version), K_(in_dispatch_time));
};

/// A versioned proof published by the single Fetcher thread.
/// ready_schema_version is meaningful only together with has_async_index and
/// error_code from the same snapshot.
struct ObCSAsyncSchemaState
{
  ObCSAsyncSchemaState()
    : ready_schema_version_(0),
      last_no_async_index_drained_schema_version_(0),
      has_async_index_(false),
      error_code_(OB_SUCCESS)
  {}

  void reset()
  {
    ready_schema_version_ = 0;
    last_no_async_index_drained_schema_version_ = 0;
    has_async_index_ = false;
    error_code_ = OB_SUCCESS;
    native_replay_lsn_.reset();
  }

  int64_t ready_schema_version_;
  int64_t last_no_async_index_drained_schema_version_;
  bool has_async_index_;
  int error_code_;
  wal::LSN native_replay_lsn_;

  TO_STRING_KV(K_(ready_schema_version),
               K_(last_no_async_index_drained_schema_version),
               K_(has_async_index),
               K_(error_code),
               K_(native_replay_lsn));
};

struct ObCSFetchPosition
{
  int64_t tx_id_ = 0;
  wal::LSN lsn_;
  SCN scn_ = SCN::min_scn();
};

// ---------------------------------------------------------------------------
// ObCSFetcher: single-threaded CLOG consumer, assembles by transaction, pushes on commit.
// ---------------------------------------------------------------------------

class ObCSFetcher : public share::ObThreadPool, private wal::FsyncCallback
{
public:
  ObCSFetcher();
  virtual ~ObCSFetcher();

  int init(
      ObCSDispatcher *dispatcher,
      wal::Env &wal_env,
      schema::CatalogPublicationSignal &schema_publish_signal,
      lib::IRunWrapper *run_wrapper);
  int start();
  void stop();
  void wait();
  void destroy();

  /// Return the latest Fetcher-published minimum depended LSN.
  /// This is an atomic cached read and never scans Fetcher transaction state.
  int get_min_dep_lsn(wal::LSN &min_lsn) const;
  int get_rust_wal_recycle_limit(wal::LSN &min_lsn) const;

  /// Get one internally consistent copy of the Fetcher-owned schema state.
  int get_async_schema_state(ObCSAsyncSchemaState &state) const;
  /// Wait until Fetcher has prepared exactly schema_version.  If runtime schema
  /// changes first, returns OB_EAGAIN so the caller can recapture its target.
  int wait_async_schema_ready(const int64_t schema_version,
                              const int64_t abs_timeout_us,
                              ObCSAsyncSchemaState &state);
  /// Recovery invalidates prior ready proofs; Fetcher will rebuild the state.
  void reset_async_schema_state();
  int wait_for_native_index_writes(const common::ObTabletID &tablet, int64_t schema_version, int64_t abs_timeout_us);

  enum class RefreshProgress { Pending, CompletedFence, Drained };

  /// A default LSN asks for the drained proof of a no-async schema.
  int get_refresh_progress(int64_t schema_version, const wal::LSN &fence,
                           RefreshProgress &progress) const;

  int64_t get_current_processing_tx_count() const;
  ObCSFetchPosition get_fetch_position() const;

  /// Called by Dispatcher drain loop after Worker commits a batch.
  /// Removes and destroys the transaction and its retained WAL reader.
  /// Thread-safe: ObHashMap uses bucket-level locking.
  int release_committed_tx(const ObCSTxInfo &tx);

protected:
  void run1() override;

private:
  friend class table_access::ChangeStreamCatalog;
  ObCSFetcher(const ObCSFetcher &) = delete;
  ObCSFetcher &operator=(const ObCSFetcher &) = delete;
  enum RunningMode { IDLE = 0, ACTIVE = 1 };

  int init_consumption_position_();
  int bind_log_();
  void unbind_log_();
  int next_log_(transaction::transaction_rs::CatalogPoll &entry);
  int next_applied_log_(transaction::transaction_rs::CatalogPoll &entry);
  int publish_native_progress_(uint64_t end_lsn, uint64_t scn);
  void reset_fetch_position_();
  // The Fetcher thread retains the lease on enqueue failure so it can retry.
  int enqueue_native_commit_(
      const transaction::transaction_rs::ChangeCommitInfo &commit,
      int64_t schema_version,
      const ObCSFetchPosition &position,
      ::rust::Box<transaction::transaction_rs::ChangeRowReaderHandle> &reader,
      int64_t &completion_sn);
  int open_native_source_();
  int consume_native_source_();
  bool is_native_base_tablet_(uint64_t tablet) const;
  int finish_native_delivery_();
  int checkpoint_native_scan_();
  void publish_native_replay_lsn_();
  int retire_native_position_();
  int update_end_lsn(const wal::LSN &end_lsn, const SCN &end_scn) override;
  int calc_min_dep_lsn_(wal::LSN &min_lsn);
  void try_update_min_dep_lsn_();
  void publish_min_dep_lsn_(const wal::LSN &min_lsn);
  int get_runtime_schema_version_(int64_t &schema_version) const;
  /// Check exactly the requested runtime schema version.
  int check_has_async_index_tables_(
      int64_t schema_version, bool &has_async,
      common::ObIArray<uint64_t> &base_tablets);
  int refresh_catalog_(bool &iter_ready);
  int drain_to_idle_(const int64_t schema_version);
  void publish_schema_state_(const int64_t schema_version,
                             const bool has_async_index,
                             const bool advance_drained_version);
  void publish_schema_error_(const int error_code);
  bool is_inited_;
  ObCSDispatcher *dispatcher_;
  wal::Env *wal_env_;
  wal::Handle read_handle_;
  common::SimpleCond log_ready_;
  int32_t wake_armed_;
  wal::LSN current_lsn_;
  wal::LSN min_dep_lsn_;          // Atomically published; only Fetcher writes.
  uint64_t completed_end_lsn_;
  SCN current_scn_;
  mutable common::ObSpinLock fetch_position_lock_;
  ObCSFetchPosition fetch_position_;
  int64_t current_schema_version_;
  common::hash::ObHashMap<int64_t, ObCSTxInfo *> tx_info_; // tx_id -> ObCSTxInfo
  int64_t total_tx_committed_;
  RunningMode running_mode_;           // IDLE: no async-index tables; ACTIVE: consuming logs.
  int64_t pending_ready_schema_version_;
  rust::Box<table_access::StreamReadiness> stream_readiness_;
  schema::CatalogPublicationSignal *schema_publish_signal_;
  int64_t observed_schema_publish_epoch_;
  std::optional<::rust::Box<transaction::transaction_rs::CatalogCursorHandle>> native_cursor_;
  std::unique_ptr<NativeChangeSource> native_source_;
  common::ObArray<uint64_t> native_base_tablets_;
  int64_t native_pending_transactions_ = 0;
  int64_t native_base_tablets_schema_version_ = 0;
  SCN native_applied_scn_ = SCN::min_scn();
  wal::LSN native_replay_lsn_;
  mutable common::ObThreadCond schema_state_cond_; // Protects native cursor readiness and tablet membership.
};

}  // namespace share
}  // namespace oceanbase

#endif  // OB_CS_FETCHER_H_
