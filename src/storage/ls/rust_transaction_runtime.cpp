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

#include "storage/ls/rust_transaction_runtime.h"

#include "lib/alloc/alloc_func.h"
#include "logservice/replayservice/ob_replay_handler.h"
#include "share/scn.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "storage/ls/ob_ls.h"
#include "storage/meta_store/storage_meta_service.h"
#include "storage/tablet/ob_tablet_binding_helper.h"
#include "storage/tablet/ob_tablet_create_mds_helper.h"
#include "storage/tablet/ob_tablet_fork_mds_helper.h"
#include "storage/tablet/ob_tablet_ddl_complete_mds_helper.h"
#include "storage/truncate_info/ob_truncate_info_mds_helper.h"

namespace oceanbase
{
using namespace common;
namespace storage
{
namespace
{
namespace native_tx = transaction::transaction_rs;

int replay_error(const native_tx::Code code)
{
  switch (code) {
    case native_tx::Code::Ok: return common::OB_SUCCESS;
    case native_tx::Code::ReplayIncomplete: return common::OB_STATE_NOT_MATCH;
    case native_tx::Code::LocalAppendDisabled: return common::OB_NOT_MASTER;
    case native_tx::Code::WalError: return common::OB_IO_ERROR;
    case native_tx::Code::InvalidLog:
    case native_tx::Code::InvalidCheckpoint:
    case native_tx::Code::PhysicalMergeRequired: return common::OB_CHECKSUM_ERROR;
    default: return common::OB_ERR_UNEXPECTED;
  }
}
}

static int install_tablet_removals(const ::rust::Slice<const uint8_t> payload,
                                   const share::SCN &scn)
{
  if (payload.empty() || payload.size() % sizeof(uint64_t) != 0) {
    return OB_CHECKSUM_ERROR;
  }
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  if (OB_FAIL(share::server_service<ObLSService>()->get_ls(ls))) {
  } else {
    for (size_t offset = 0; OB_SUCC(ret) && offset < payload.size(); offset += sizeof(uint64_t)) {
      uint64_t id = 0;
      for (size_t byte = 0; byte < sizeof(uint64_t); ++byte) {
        id |= static_cast<uint64_t>(payload[offset + byte]) << (byte * 8);
      }
      ret = ls->get_tablet_svr()->install_tablet_removal(ObTabletID(id), scn);
    }
  }
  return ret;
}

int TransactionEffectSource::source_version(uint64_t &version) const
{
  const auto result = commit_ != nullptr ? commit_->effect_source_version()
                                        : recovery_->effect_source_version(lsn_);
  version = result.version;
  return replay_error(result.code);
}

::rust::Box<native_tx::FrozenTabletHandle> TransactionEffectSource::freeze(
    uint64_t tablet, uint64_t lower, uint64_t through) const
{
  return commit_ != nullptr ? commit_->freeze_effect_source(tablet, lower, through)
                            : recovery_->freeze_effect_source(lsn_, tablet, lower, through);
}

int TransactionEffectSource::finish_backfill(::rust::Slice<const uint8_t> payload) const
{
  return commit_ != nullptr ? STORAGE_META_SERVICE.finish_native_backfill(payload, *commit_)
                            : STORAGE_META_SERVICE.finish_native_backfill(payload, *recovery_, lsn_);
}

int TransactionEffectSource::fork_native_tablet(const ObTabletID &source, const ObTabletID &target,
                                               const uint64_t version) const
{
  return commit_ != nullptr ? STORAGE_META_SERVICE.fork_native_tablet(source, target, version, *commit_)
                            : STORAGE_META_SERVICE.fork_native_tablet(source, target, version, *recovery_, lsn_);
}

static int install_transaction_effect(const native_tx::StorageEffectKind kind,
                               const ::rust::Slice<const uint8_t> payload, const share::SCN &scn,
                               const TransactionEffectSource &source)
{
  switch (kind) {
    case native_tx::StorageEffectKind::CreateTablets:
    case native_tx::StorageEffectKind::CreateForkTablets:
    case native_tx::StorageEffectKind::CreateNativeTablets:
      return ObTabletCreateMdsHelper::install_create_effect(
          reinterpret_cast<const char *>(payload.data()), payload.size(), scn, source,
          kind == native_tx::StorageEffectKind::CreateForkTablets,
          kind == native_tx::StorageEffectKind::CreateNativeTablets);
    case native_tx::StorageEffectKind::TruncateIndex:
      return ObTruncateInfoMdsHelper::install_truncate_effect(
          reinterpret_cast<const char *>(payload.data()), payload.size(), scn, source);
    case native_tx::StorageEffectKind::ForkTabletMetadata:
      return ObTabletForkMdsHelper::install_fork_effect(
          reinterpret_cast<const char *>(payload.data()), payload.size(), scn);
    case native_tx::StorageEffectKind::TabletBinding:
      return ObTabletBindingMdsHelper::install_binding_effect(
          reinterpret_cast<const char *>(payload.data()), payload.size(), scn);
    case native_tx::StorageEffectKind::CompleteTabletDdl:
      return ObTabletDDLCompleteMdsHelper::install_complete_effect(
          reinterpret_cast<const char *>(payload.data()), payload.size(), scn);
    case native_tx::StorageEffectKind::StageTabletBackfill:
      return STORAGE_META_SERVICE.apply_native_backfill_record(payload, scn.get_val_for_logservice());
    case native_tx::StorageEffectKind::ReserveTabletSequence:
      return STORAGE_META_SERVICE.apply_native_tablet_sequence(payload);
    case native_tx::StorageEffectKind::FinishTabletBackfill:
      return source.finish_backfill(payload);
    case native_tx::StorageEffectKind::DropTablets:
      return install_tablet_removals(payload, scn);
    case native_tx::StorageEffectKind::DdlSignal:
    case native_tx::StorageEffectKind::WriteSchema:
    case native_tx::StorageEffectKind::SnapshotRetention:
    case native_tx::StorageEffectKind::WriteReservation:
    case native_tx::StorageEffectKind::ObjectLocks:
      return OB_SUCCESS;
    default:
      return OB_CHECKSUM_ERROR;
  }
}

int TransactionEffectSource::install_all(const share::SCN &scn) const
{
  const size_t count = commit_ != nullptr ? commit_->effect_count() : recovery_->effect_count(lsn_);
  // Replay may be called with a later LSN while an earlier installation is pending.
  if (count == 0) {
    return OB_EAGAIN;
  }
  for (size_t i = 0; i < count; ++i) {
    const auto kind = commit_ != nullptr ? commit_->effect_kind(i) : recovery_->effect_kind(lsn_, i);
    const auto payload = commit_ != nullptr ? commit_->effect_payload(i) : recovery_->effect_payload(lsn_, i);
    const int ret = install_transaction_effect(kind, payload, scn, *this);
    if (ret != OB_SUCCESS) {
      LOG_WARN("failed to install durable transaction effect", K(ret), K(scn), K(kind), K(i));
      return ret;
    }
  }
  return OB_SUCCESS;
}

native_tx::Code TransactionEngineLease::commit(const native_tx::TransactionHandle &tx) const
{
  auto receipt = get()->commit_with_storage(tx);
  if (receipt->status() != native_tx::Code::Ok || receipt->effect_count() == 0) {
    return receipt->status();
  }
  share::SCN scn;
  int ret = OB_SUCCESS;
  if (OB_FAIL(scn.convert_for_logservice(receipt->version()))
      || OB_FAIL(TransactionEffectSource(*receipt).install_all(scn))) {
    LOG_ERROR("durable transaction requires recovery", K(ret), K(scn));
    // Dropping the unpublished receipt fences the engine before returning to SQL.
    return native_tx::Code::CommitUnknown;
  }
  const auto code = native_tx::publish_storage_commit(std::move(receipt));
  if (code != native_tx::Code::Ok) {
    LOG_ERROR("failed to publish installed transaction", K(code), K(scn));
    return native_tx::Code::CommitUnknown;
  }
  return code;
}

static int validate_transaction_checkpoint_roots(ObLS &ls, native_tx::RecoveryHandle &recovery)
{
  const auto required = recovery.required_physical_tablets();
  if (required.empty()) {
    return OB_SUCCESS;
  }

  int ret = OB_SUCCESS;
  std::vector<native_tx::TabletCoverage> installed;
  installed.reserve(required.size());
  for (const uint64_t id : required) {
    if (OB_FAIL(ret)) {
      break;
    }
    const ObTabletID tablet_id(id);
    ObTabletHandle pinned;
    ObTabletMemberWrapper<ObTabletTableStore> store;
    if (OB_FAIL(ls.get_tablet(tablet_id, pinned, ObTabletCommon::DEFAULT_GET_TABLET_NO_WAIT,
                             ObMDSGetTabletMode::READ_WITHOUT_CHECK))) {
      LOG_ERROR("required transaction checkpoint tablet unavailable", KR(ret), K(tablet_id));
      if (ret == OB_TABLET_NOT_EXIST) {
        ret = OB_CHECKSUM_ERROR;
      }
    } else if (OB_ISNULL(pinned.get_obj())) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      auto &tablet = *pinned.get_obj();
      const auto &meta = tablet.get_tablet_meta();
      const auto &coverage = meta.transaction_row_coverage_;
      const tablet_storage_rs::StoreHandle *native_store = nullptr;
      // The installed root certifies coverage. A restore shell or an
      // unpersisted root cannot stand in for the copied physical history.
      if (!tablet.get_tablet_addr().is_disked() || meta.is_empty_shell_
          || meta.tablet_id_ != tablet_id) {
        ret = OB_CHECKSUM_ERROR;
        LOG_ERROR("required transaction checkpoint tablet lacks durable coverage",
                 KR(ret), K(tablet_id), K(coverage));
      } else if (OB_FAIL(STORAGE_META_SERVICE.get_native_row_store(tablet_id, native_store))) {
        LOG_ERROR("required transaction checkpoint tablet owner unavailable", KR(ret), K(tablet_id));
      } else if (native_store != nullptr) {
        TransactionRowCoverage physical;
        if (OB_FAIL(StorageMetaService::get_native_row_coverage(*native_store, tablet_id, physical))) {
          LOG_ERROR("could not read required native tablet root", KR(ret), K(tablet_id));
          if (ret == OB_TABLET_NOT_EXIST) {
            ret = OB_CHECKSUM_ERROR;
          }
        } else if (!physical.is_valid()) {
          ret = OB_CHECKSUM_ERROR;
          LOG_ERROR("required native tablet root lacks durable coverage", KR(ret), K(tablet_id));
        } else {
          installed.push_back({tablet_id.id(), physical.from_version_,
                               physical.through_version_, physical.replay_lsn_});
        }
      } else if (!coverage.is_valid()) {
        ret = OB_CHECKSUM_ERROR;
        LOG_ERROR("required transaction checkpoint tablet lacks durable coverage",
                  KR(ret), K(tablet_id), K(coverage));
      } else if (OB_FAIL(tablet.fetch_table_store(store))) {
        LOG_ERROR("could not load required transaction table store", KR(ret), K(tablet_id));
      } else if (OB_ISNULL(store.get_member()) || store.get_member()->get_table_count() == 0) {
        ret = OB_CHECKSUM_ERROR;
        LOG_ERROR("required transaction checkpoint tablet has no SSTables", KR(ret), K(tablet_id));
      } else {
        installed.push_back({tablet_id.id(), coverage.from_version_,
                             coverage.through_version_, coverage.replay_lsn_});
      }
    }
  }
  if (OB_SUCC(ret) && OB_FAIL(replay_error(recovery.validate_physical_coverage(
                         {installed.data(), installed.size()})))) {
    LOG_ERROR("installed tablet coverage does not satisfy transaction checkpoint", KR(ret));
  }
  if (OB_SUCC(ret)) {
    LOG_INFO("validated installed tablet roots for transaction checkpoint", "tablet_count", installed.size());
  }
  return ret;
}

int RustTransactionRuntime::attach(ObLS &ls, const wal::wal_rs::Stream &stream,
                                  logservice::ObReplayHandler &replay_handler,
                                  const ::rust::Slice<const uint8_t> checkpoint,
                                  const wal::LSN &replay_lsn, const share::SCN &replay_scn,
                                  const bool importing)
{
  int ret = OB_SUCCESS;
  if (registry_ != nullptr) {
    ret = OB_INIT_TWICE;
  } else if (!replay_lsn.is_valid() || !replay_scn.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    auto recovery = importing ? native_tx::open_imported_transaction_recovery(stream, checkpoint)
                              : native_tx::open_transaction_recovery(stream, checkpoint);
    if (OB_FAIL(replay_error(recovery->status()))) {
    } else if (OB_FAIL(replay_error(recovery->check_replay_start(
                   replay_lsn.val_, replay_scn.get_val_for_logservice())))) {
    } else if (OB_FAIL(validate_transaction_checkpoint_roots(ls, *recovery))) {
    } else {
      recovery->enable_history_retention();
      recovery_.emplace(std::move(recovery));
      if (OB_FAIL(replay_handler.register_handler(logservice::RUST_TRANS_SERVICE_LOG_BASE_TYPE, this))) {
        recovery_.reset();
      } else {
        registry_ = &replay_handler;
      }
    }
  }
  return ret;
}

void RustTransactionRuntime::detach()
{
  if (registry_ != nullptr) {
    registry_->unregister_handler(logservice::RUST_TRANS_SERVICE_LOG_BASE_TYPE);
    registry_ = nullptr;
  }
  lib::ObMutexGuard guard(mutex_);
  bounded_read_.reset();
  bounded_read_time_ = 0;
  recovery_.reset();
  if (engine_) {
    (*engine_)->retire();
  }
  engine_.reset();
  takeover_error_ = OB_SUCCESS;
}

int RustTransactionRuntime::replay(const void *buffer, const int64_t nbytes,
                                  const wal::LSN &lsn, const share::SCN &scn)
{
  if (buffer == nullptr || nbytes <= 0 || !lsn.is_valid() || !scn.is_valid_and_not_min()) {
    return OB_INVALID_ARGUMENT;
  }
  lib::ObMutexGuard guard(mutex_);
  if (!recovery_) {
    return OB_NOT_INIT;
  }
  const ::rust::Slice<const uint8_t> bytes(static_cast<const uint8_t *>(buffer), nbytes);
  auto &recovery = **recovery_;
  const auto code = recovery.apply_record(lsn.val_, scn.get_val_for_logservice(), bytes);
  if (code != native_tx::Code::ApplyPending) {
    return replay_error(code);
  }
  int ret = TransactionEffectSource(recovery, lsn.val_).install_all(scn);
  if (OB_SUCC(ret)) {
    ret = replay_error(recovery.acknowledge_effect_commit(lsn.val_));
  }
  return ret;
}

int RustTransactionRuntime::seal(const wal::LSN &replayed_through)
{
  int ret = OB_SUCCESS;
  lib::ObMutexGuard guard(mutex_);
  if (!replayed_through.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!recovery_) {
    ret = OB_NOT_INIT;
  } else {
    ret = replay_error((*recovery_)->seal(replayed_through.val_));
  }
  return ret;
}

int RustTransactionRuntime::promote()
{
  int ret = OB_SUCCESS;
  lib::ObMutexGuard guard(mutex_);
  if (engine_) {
    // Activation of another LS log handler can fail after this handoff.
  } else if (takeover_error_ != OB_SUCCESS) {
    ret = takeover_error_;
  } else if (!recovery_) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(replay_error((*recovery_)->check_promotion()))) {
  } else {
    auto primary = native_tx::promote_transaction_recovery(
        std::move(*recovery_), static_cast<size_t>(MAX(0L, lib::get_memory_budget())));
    recovery_.reset();
    if (OB_FAIL(replay_error(primary->status()))) {
      // The WAL can contain a partial set of recovery decisions. Reopen and
      // replay the durable tail before attempting to finish takeover again.
      takeover_error_ = ret;
      LOG_ERROR("Rust transaction takeover requires a restart", K(ret));
    } else {
      engine_.emplace(std::move(primary));
    }
  }
  return ret;
}

int RustTransactionRuntime::admit_read(
    const share::SCN &replayed_scn,
    std::optional<::rust::Box<native_tx::SnapshotHandle>> &snapshot,
    const bool include_applied_wal)
{
  lib::ObMutexGuard guard(mutex_);
  return admit_read_locked_(replayed_scn, snapshot, include_applied_wal);
}

int RustTransactionRuntime::admit_read_locked_(
    const share::SCN &replayed_scn,
    std::optional<::rust::Box<native_tx::SnapshotHandle>> &snapshot,
    const bool include_applied_wal)
{
  if (takeover_error_ != OB_SUCCESS) {
    return takeover_error_;
  } else if (engine_) {
    snapshot.emplace(include_applied_wal ? (*engine_)->read_applied_wal() : (*engine_)->read_current());
  } else if (recovery_ && replayed_scn.is_valid_and_not_min()) {
    snapshot.emplace((*recovery_)->admit_replayed_read(replayed_scn.get_val_for_logservice()));
  } else {
    return OB_EAGAIN;
  }
  return OB_SUCCESS;
}

int RustTransactionRuntime::refresh_bounded_read(const SCN &replayed_scn)
{
  lib::ObMutexGuard guard(mutex_);
  std::optional<::rust::Box<native_tx::SnapshotHandle>> snapshot;
  int ret = admit_read_locked_(replayed_scn, snapshot);
  if (OB_SUCC(ret) && OB_SUCC(ret = replay_error((*snapshot)->status()))) {
    bounded_read_ = std::move(snapshot);
    bounded_read_time_ = ObClockGenerator::getClock();
  }
  return ret;
}

int RustTransactionRuntime::admit_bounded_read(
    const SCN &replayed_scn, const int64_t max_stale_us,
    std::optional<::rust::Box<native_tx::SnapshotHandle>> &snapshot)
{
  lib::ObMutexGuard guard(mutex_);
  if (takeover_error_ != OB_SUCCESS) {
    return takeover_error_;
  } else if (bounded_read_ && (max_stale_us < 0
             || ObClockGenerator::getClock() - bounded_read_time_ <= max_stale_us)) {
    const auto &sample = **bounded_read_;
    snapshot.emplace(sample.committed_at(sample.version()));
    return OB_SUCCESS;
  }
  return admit_read_locked_(replayed_scn, snapshot);
}

int RustTransactionRuntime::lookup_outcome(
    const uint64_t id, native_tx::TransactionResult &outcome)
{
  lib::ObMutexGuard guard(mutex_);
  if (takeover_error_ != OB_SUCCESS) {
    return takeover_error_;
  } else if (engine_) {
    outcome = (*engine_)->lookup_outcome(id);
  } else if (recovery_) {
    outcome = (*recovery_)->lookup_outcome(id);
  } else {
    return OB_EAGAIN;
  }
  return replay_error(outcome.code);
}

int RustTransactionRuntime::resolve_pending_row(
    const uint64_t id, const uint64_t sequence, bool &pending, int64_t &commit_version)
{
  lib::ObMutexGuard guard(mutex_);
  if (takeover_error_ != OB_SUCCESS) {
    return takeover_error_;
  } else if (!engine_ && !recovery_) {
    return OB_EAGAIN;
  }
  auto outcome = engine_ ? (*engine_)->pending_row_outcome(id, sequence)
                         : (*recovery_)->pending_row_outcome(id, sequence);
  const int ret = replay_error(outcome.code);
  if (ret == OB_SUCCESS) {
    pending = outcome.state == native_tx::ResultState::Active;
    commit_version = outcome.state == native_tx::ResultState::Committed ? outcome.version : 0;
  }
  return ret;
}

int RustTransactionRuntime::lease_engine(TransactionEngineLease &lease)
{
  int ret = OB_SUCCESS;
  lib::ObMutexGuard guard(mutex_);
  lease.reset();
  if (takeover_error_ != OB_SUCCESS) {
    ret = takeover_error_;
  } else if (!engine_) {
    ret = OB_EAGAIN;
  } else {
    lease.engine_.emplace((*engine_)->clone_engine());
  }
  return ret;
}

}
}
