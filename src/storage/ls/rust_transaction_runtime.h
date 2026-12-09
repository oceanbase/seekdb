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

#pragma once

#include <optional>
#include "lib/lock/ob_mutex.h"
#include "rust/transaction.h"
#include "share/log/ob_log_base_type.h"

namespace oceanbase
{
namespace common { class ObTabletID; }
namespace logservice
{
class ObReplayHandler;
}
namespace storage
{

class TransactionEffectSource
{
public:
  explicit TransactionEffectSource(const transaction::transaction_rs::StorageCommitHandle &commit)
    : commit_(&commit) {}
  TransactionEffectSource(const transaction::transaction_rs::RecoveryHandle &recovery, uint64_t lsn)
    : recovery_(&recovery), lsn_(lsn) {}

  int install_all(const share::SCN &scn) const;
  int source_version(uint64_t &version) const;
  int finish_backfill(::rust::Slice<const uint8_t> payload) const;
  int fork_native_tablet(const common::ObTabletID &source, const common::ObTabletID &target,
                         uint64_t version) const;
  ::rust::Box<transaction::transaction_rs::FrozenTabletHandle> freeze(
      uint64_t tablet, uint64_t lower, uint64_t through) const;

private:
  const transaction::transaction_rs::StorageCommitHandle *commit_ = nullptr;
  const transaction::transaction_rs::RecoveryHandle *recovery_ = nullptr;
  uint64_t lsn_ = 0;
};

class TransactionEngineLease
{
public:
  const transaction::transaction_rs::EngineHandle *get() const
  {
    return engine_ ? engine_->operator->() : nullptr;
  }
  transaction::transaction_rs::Code commit(const transaction::transaction_rs::TransactionHandle &tx) const;
  void reset() { engine_.reset(); }

private:
  friend class RustTransactionRuntime;
  std::optional<::rust::Box<transaction::transaction_rs::EngineHandle>> engine_;
};

class ObLS;

class RustTransactionRuntime final : public logservice::ObIReplaySubHandler
{
public:
  ~RustTransactionRuntime() { detach(); }
  // The owner attaches before enabling LS replay and detaches before destroying
  // the registry. Promotion requires the replay and import producers to stop.
  int attach(ObLS &ls, const wal::wal_rs::Stream &stream,
             logservice::ObReplayHandler &replay_handler,
             ::rust::Slice<const uint8_t> checkpoint,
             const wal::LSN &replay_lsn, const share::SCN &replay_scn,
             bool importing = false);
  void detach();
  int replay(const void *buffer, int64_t nbytes, const wal::LSN &lsn,
             const share::SCN &scn) override;
  // Seal after replay finishes and before opening local append. Promote after
  // the primary role is durable and before enabling foreground transactions.
  int seal(const wal::LSN &replayed_through);
  int promote();
  int lease_engine(TransactionEngineLease &lease);
  int lookup_outcome(uint64_t id, transaction::transaction_rs::TransactionResult &outcome);
  int resolve_pending_row(uint64_t id, uint64_t sequence, bool &pending, int64_t &commit_version);
  int admit_read(const share::SCN &replayed_scn,
      std::optional<::rust::Box<transaction::transaction_rs::SnapshotHandle>> &snapshot,
      bool include_applied_wal);
  int refresh_bounded_read(const share::SCN &replayed_scn);
  int admit_bounded_read(const share::SCN &replayed_scn, int64_t max_stale_us,
      std::optional<::rust::Box<transaction::transaction_rs::SnapshotHandle>> &snapshot);
  // Borrow while the owning LS is pinned and its lifecycle cannot change.
  const transaction::transaction_rs::EngineHandle *running_engine() const
  {
    return engine_ ? &**engine_ : nullptr;
  }

private:
  int admit_read_locked_(const share::SCN &replayed_scn,
      std::optional<::rust::Box<transaction::transaction_rs::SnapshotHandle>> &snapshot,
      bool include_applied_wal = false);
  lib::ObMutex mutex_;
  logservice::ObReplayHandler *registry_ = nullptr;
  std::optional<::rust::Box<transaction::transaction_rs::RecoveryHandle>> recovery_;
  std::optional<::rust::Box<transaction::transaction_rs::EngineHandle>> engine_;
  // The periodic snapshot keeps its Rust retention reservation across physical freezes.
  std::optional<::rust::Box<transaction::transaction_rs::SnapshotHandle>> bounded_read_;
  int64_t bounded_read_time_ = 0;
  int takeover_error_ = common::OB_SUCCESS;
};

}
}
