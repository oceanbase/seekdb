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

#include "storage/multi_data_source/ob_transaction_data_source.h"
#include <new>

#include "data_plane/transaction/ob_tx_control.h"
#include "share/rc/ob_server_runtime.h"
#include "share/ob_debug_sync.h"
#include "storage/ls/ob_ls.h"
#include "storage/ls/rust_transaction_runtime.h"
#include "storage/ls/transaction_row_batch.h"
#include "storage/ls/transaction_lob_batch.h"
#include "storage/meta_store/storage_meta_service.h"
#include "rust/tablet_storage.h"
#include "storage/memtable/ob_lock_wait_mgr.h"
#include "storage/tablelock/ob_table_lock_rpc_struct.h"
#include "storage/tablet/ob_tablet_binding_helper.h"
#include "storage/tablet/ob_tablet_create_mds_helper.h"
#include "storage/tablet/ob_tablet_ddl_complete_mds_helper.h"
#include "storage/tablet/ob_tablet_fork_mds_helper.h"
#include "storage/truncate_info/ob_truncate_info_mds_helper.h"
#include "storage/concurrency_control/ob_tx_stat.h"
#include "storage/tx_storage/ob_access_service.h"
#include "storage/tx_storage/ob_ls_service.h"

namespace oceanbase
{
using namespace share;

namespace data_plane
{

namespace
{
namespace native_tx = transaction::transaction_rs;
namespace native_tablet = storage::tablet_storage_rs;

int local_transaction_error(native_tx::Code code)
{
  using native_tx::Code;
  using namespace common;
  switch (code) {
    case Code::Ok: return OB_SUCCESS;
    case Code::InvalidSavepoint: return OB_SAVEPOINT_NOT_EXIST;
    case Code::InvalidSavepointName: return OB_ERR_TOO_LONG_IDENT;
    case Code::ReadOnly: return OB_ERR_CANT_EXECUTE_IN_READ_ONLY_TRANSACTION;
    case Code::PhysicalMergeRequired: return OB_NOT_SUPPORTED;
    case Code::InvalidSnapshot: return OB_SNAPSHOT_DISCARDED;
    case Code::SnapshotNotYetReadable: return OB_SNAPSHOT_NOT_YET_READABLE;
    case Code::SnapshotExpired: return OB_SNAPSHOT_EXPIRED;
    case Code::InvalidStatement: return OB_ERR_UNEXPECTED;
    case Code::RollbackRequired: return OB_TRANS_NEED_ROLLBACK;
    case Code::Conflict: return OB_TRY_LOCK_ROW_CONFLICT;
    case Code::Deadlock: return OB_DEAD_LOCK;
    case Code::TimedOut: return OB_TRANS_TIMEOUT;
    case Code::StaleWrite: return OB_TRANSACTION_SET_VIOLATION;
    case Code::StaleSchema: return OB_SCHEMA_EAGAIN;
    case Code::DuplicateKey: return OB_ERR_PRIMARY_KEY_DUPLICATE;
    case Code::AdmissionClosed:
    case Code::LocalAppendDisabled: return OB_NOT_MASTER;
    case Code::CommitUnknown: return OB_TRANS_UNKNOWN;
    case Code::Finished:
    case Code::Fenced: return OB_TRANS_HAS_DECIDED;
    case Code::ReplayIncomplete:
    case Code::ApplyPending: return OB_EAGAIN;
    case Code::WalError: return OB_IO_ERROR;
    default: return OB_ERR_UNEXPECTED;
  }
}

::rust::Slice<const uint8_t> savepoint_name(const common::ObString &name)
{
  return {reinterpret_cast<const uint8_t *>(name.ptr()), static_cast<size_t>(name.length())};
}

native_tx::BoundKind local_bound_kind(const LocalScanBound &bound)
{
  return !bound.key ? native_tx::BoundKind::Unbounded
      : (bound.inclusive ? native_tx::BoundKind::Included : native_tx::BoundKind::Excluded);
}

::rust::Slice<const uint8_t> local_bound_bytes(const LocalScanBound &bound)
{
  if (!bound.key) {
    return {};
  }
  const auto key = *bound.key;
  return {reinterpret_cast<const uint8_t *>(key.data()), key.size()};
}

class LocalScanPage final : public ILocalScanPage
{
public:
  explicit LocalScanPage(native_tx::ScanChanges page) : page_(std::move(page)) {}

  int validate() const
  {
    for (const auto &row : page_.rows) {
      if (!valid_slice(row.key) || !valid_slice(row.value) || (row.deleted && row.value.len != 0)) {
        return common::OB_DESERIALIZE_ERROR;
      }
    }
    return common::OB_SUCCESS;
  }

  size_t size() const override { return page_.rows.size(); }

  LocalScanChange get(const size_t index) const override
  {
    const auto &row = page_.rows[index];
    return {view(row.key), view(row.value), row.deleted, row.own_write, row.version,
            row.is_delta, row.base_version, row.base_sequence};
  }

private:
  bool valid_slice(const native_tx::ScanSlice &slice) const
  {
    return slice.len == 0 || slice.address != 0;
  }

  std::string_view view(const native_tx::ScanSlice &slice) const
  {
    return {reinterpret_cast<const char *>(slice.address), slice.len};
  }

  native_tx::ScanChanges page_;
};

class LocalPhysicalRead final : public ILocalPhysicalRead
{
public:
  explicit LocalPhysicalRead(::rust::Box<native_tx::PhysicalReadHandle> lease)
    : lease_(std::move(lease))
  {}

  int resolve_pending_row(const uint64_t id, const uint64_t sequence, int64_t &visible_version) const override
  {
    const auto result = lease_->resolve_pending_row(id, sequence);
    visible_version = 0;
    if (result.code != native_tx::Code::Ok) {
      return local_transaction_error(result.code);
    }
    switch (result.state) {
      case native_tx::ResultState::Active:
        visible_version = INT64_MAX;
        break;
      case native_tx::ResultState::Committed:
        if (result.version == 0 || result.version >= INT64_MAX) {
          return common::OB_INVALID_DATA;
        }
        visible_version = static_cast<int64_t>(result.version);
        break;
      case native_tx::ResultState::Aborted:
        break;
      default:
        return common::OB_INVALID_DATA;
    }
    return common::OB_SUCCESS;
  }

  int check_no_resident_rows() const override
  {
    return local_transaction_error(lease_->check_no_resident_rows());
  }

  int count_uncovered_row_delta(const size_t version_budget, int64_t &delta) const override
  {
    const auto result = lease_->count_uncovered_row_delta(version_budget);
    delta = result.delta;
    return local_transaction_error(result.code);
  }

  int check_physical_scan(const LocalScanBound lower, const LocalScanBound upper) const override
  {
    return local_transaction_error(lease_->check_physical_scan(
        local_bound_kind(lower), local_bound_bytes(lower), local_bound_kind(upper), local_bound_bytes(upper)));
  }

  int count_uncovered_rows(const LocalScanBound lower, const LocalScanBound upper,
                           const size_t version_budget, BoundedRowCount &count) const override
  {
    const auto result = lease_->count_uncovered_rows(
        local_bound_kind(lower), local_bound_bytes(lower), local_bound_kind(upper),
        local_bound_bytes(upper), version_budget);
    count = {result.rows, result.complete};
    return local_transaction_error(result.code);
  }

  int estimate_resident_rows(const size_t version_budget, std::optional<size_t> &rows) const override
  {
    const auto result = lease_->estimate_resident_rows(version_budget);
    rows.reset();
    if (result.code == native_tx::Code::Ok && result.complete) {
      rows = result.rows;
    }
    return local_transaction_error(result.code);
  }

  int read_point_changes(const std::string_view bytes,
                         const std::vector<LocalPointKey> &keys,
                         std::vector<LocalPointChange> &changes) const override
  {
    std::vector<native_tx::ByteRange> ranges;
    ranges.reserve(keys.size());
    for (const auto &key : keys) {
      ranges.push_back({key.offset, key.length});
    }
    auto result = lease_->read_point_changes(
        {ranges.data(), ranges.size()},
        {reinterpret_cast<const uint8_t *>(bytes.data()), bytes.size()});
    if (result.code == native_tx::Code::Ok) {
      if (result.rows.size() != keys.size()) {
        return common::OB_ERR_UNEXPECTED;
      }
      changes.clear();
      changes.reserve(keys.size());
      for (const auto &row : result.rows) {
        changes.emplace_back(copy_change(row));
      }
    }
    return local_transaction_error(result.code);
  }

  int scan_changes(const LocalScanBound lower,
                   const LocalScanBound upper, const bool reverse, const size_t limit,
                   LocalScanScope scope, std::unique_ptr<ILocalScanPage> &page) const override
  {
    if (scope != LocalScanScope::ALL) {
      return common::OB_NOT_SUPPORTED;
    }
    const auto pack = [](const LocalScanBound bound, std::string &bytes) -> native_tx::ScanBound {
      const auto kind = !bound.key ? native_tx::BoundKind::Unbounded
          : (bound.inclusive ? native_tx::BoundKind::Included : native_tx::BoundKind::Excluded);
      native_tx::ScanBound result{kind, {bytes.size(), bound.key ? bound.key->size() : 0}};
      if (bound.key) {
        bytes.append(*bound.key);
      }
      return result;
    };
    std::string bytes;
    const native_tx::ScanRequest request{pack(lower, bytes), pack(upper, bytes), limit, reverse};
    auto result = lease_->scan_changes(request,
        {reinterpret_cast<const uint8_t *>(bytes.data()), bytes.size()});
    if (result.code != native_tx::Code::Ok) {
      return local_transaction_error(result.code);
    }
    auto next = std::make_unique<LocalScanPage>(std::move(result));
    const int ret = next->validate();
    if (OB_SUCCESS != ret) {
      return ret;
    }
    page = std::move(next);
    return OB_SUCCESS;
  }

private:
  static LocalPointChange copy_change(const native_tx::PointChange &row)
  {
    return {row.found, row.deleted, row.own_write, row.version,
            {row.value.begin(), row.value.end()}, row.is_delta, row.base_version, row.base_sequence};
  }

  ::rust::Box<native_tx::PhysicalReadHandle> lease_;
};

static int native_tablet_read_status(const native_tablet::Status status)
{
  using Code = native_tablet::StorageCode;
  switch (status.storage) {
    case Code::Ok: return OB_SUCCESS;
    case Code::Transaction: return local_transaction_error(status.transaction);
    case Code::NotRegistered:
    case Code::Corrupt: return OB_CHECKSUM_ERROR;
    case Code::Invalid: return OB_INVALID_ARGUMENT;
    case Code::Unsupported: return OB_NOT_SUPPORTED;
    case Code::Limit: return OB_SIZE_OVERFLOW;
    case Code::Busy:
    case Code::StaleRoot: return OB_EAGAIN;
    default: return OB_IO_ERROR;
  }
}

static int native_row_store_for(const common::ObTabletID &id, const native_tablet::StoreHandle *&store)
{
  store = nullptr;
  return STORAGE_META_SERVICE.may_have_native_tablets() && !id.is_ls_inner_tablet()
      ? STORAGE_META_SERVICE.get_native_row_store(id, store) : common::OB_SUCCESS;
}

class NativeTabletPage final : public ILocalScanPage
{
public:
  explicit NativeTabletPage(native_tablet::Rows rows) : rows_(std::move(rows)) {}
  size_t size() const override { return rows_.rows.size(); }
  LocalScanChange get(size_t index) const override
  {
    const auto &row = rows_.rows[index];
    return {part(rows_, row.key), part(rows_, row.value), false, row.own_write, row.version};
  }

  static bool valid(const native_tablet::Rows &rows, const native_tablet::ByteRange range)
  {
    return range.offset <= rows.bytes.size() && range.len <= rows.bytes.size() - range.offset;
  }

  static std::string_view part(const native_tablet::Rows &rows, const native_tablet::ByteRange range)
  {
    return range.len == 0 ? std::string_view{} :
        std::string_view(reinterpret_cast<const char *>(rows.bytes.data() + range.offset), range.len);
  }

  static int create(native_tablet::Rows rows, std::unique_ptr<ILocalScanPage> &page)
  {
    const int ret = native_tablet_read_status(rows.status);
    if (ret == OB_SUCCESS) {
      for (const auto &row : rows.rows) {
        if (!row.found || !valid(rows, row.key) || !valid(rows, row.value)) {
          return OB_DESERIALIZE_ERROR;
        }
      }
      page = std::make_unique<NativeTabletPage>(std::move(rows));
    }
    return ret;
  }

private:
  native_tablet::Rows rows_;
};

class NativeBlockSample final : public ILocalScanCursor
{
public:
  explicit NativeBlockSample(::rust::Box<native_tablet::BlockSampleHandle> sample)
    : sample_(std::move(sample)) {}

  int next_page(size_t limit, std::unique_ptr<ILocalScanPage> &page) override
  {
    return NativeTabletPage::create(sample_->sample_page(limit), page);
  }

private:
  ::rust::Box<native_tablet::BlockSampleHandle> sample_;
};

class NativeTabletRead final : public ILocalRowSource
{
public:
  explicit NativeTabletRead(::rust::Box<native_tablet::ReadHandle> read) : read_(std::move(read)) {}

  int count_rows(size_t row_budget, size_t &rows) const override
  {
    return native_tablet_read_status(read_->count_rows(row_budget, rows));
  }

  int count_range_rows(LocalScanBound lower, LocalScanBound upper, size_t budget,
                       BoundedRowCount &count) const override
  {
    const auto result = read_->count_range_rows(kind(lower), local_bound_bytes(lower), kind(upper),
                                                local_bound_bytes(upper), budget);
    const int ret = native_tablet_read_status(result.status);
    if (ret == OB_SUCCESS) {
      count = {result.rows, result.complete};
    }
    return ret;
  }

  int read_point_changes(std::string_view bytes, const std::vector<LocalPointKey> &keys,
                         std::vector<LocalPointChange> &changes) const override
  {
    std::vector<native_tablet::ByteRange> ranges;
    ranges.reserve(keys.size());
    for (const auto &key : keys) {
      ranges.push_back({key.offset, key.length});
    }
    const auto rows = read_->get_many(
        {reinterpret_cast<const uint8_t *>(bytes.data()), bytes.size()}, {ranges.data(), ranges.size()});
    int ret = native_tablet_read_status(rows.status);
    if (OB_SUCC(ret) && rows.rows.size() != keys.size()) {
      ret = OB_DESERIALIZE_ERROR;
    }
    if (OB_SUCC(ret)) {
      changes.clear();
      changes.reserve(keys.size());
      for (const auto &row : rows.rows) {
        if (!NativeTabletPage::valid(rows, row.value)) {
          ret = OB_DESERIALIZE_ERROR;
          break;
        }
        LocalPointChange change{row.found, false, row.own_write, row.version, {}};
        if (row.value.len != 0) {
          const auto value = NativeTabletPage::part(rows, row.value);
          change.value.assign(value.begin(), value.end());
        }
        changes.push_back(std::move(change));
      }
    }
    return ret;
  }

  int scan_changes(LocalScanBound lower, LocalScanBound upper, bool reverse, size_t limit,
                   LocalScanScope scope, std::unique_ptr<ILocalScanPage> &page) const override
  {
    return NativeTabletPage::create(
        read_->scan_page(kind(lower), local_bound_bytes(lower), kind(upper),
                         local_bound_bytes(upper), reverse, limit, native_scope(scope)), page);
  }

  int open_block_sample(LocalScanBound lower, LocalScanBound upper, double percent, uint64_t seed,
                        bool reverse, LocalScanScope scope, std::unique_ptr<ILocalScanCursor> &cursor) const override
  {
    auto sample = read_->open_block_sample(kind(lower), local_bound_bytes(lower), kind(upper),
                                          local_bound_bytes(upper), percent, seed, reverse, native_scope(scope));
    const int ret = native_tablet_read_status(sample->status());
    if (ret == OB_SUCCESS) {
      cursor = std::make_unique<NativeBlockSample>(std::move(sample));
    }
    return ret;
  }

private:
  static native_tablet::ScanScope native_scope(LocalScanScope scope)
  {
    switch (scope) {
      case LocalScanScope::BASE: return native_tablet::ScanScope::Base;
      case LocalScanScope::INCREMENTAL: return native_tablet::ScanScope::Incremental;
      default: return native_tablet::ScanScope::All;
    }
  }

  static native_tablet::BoundKind kind(LocalScanBound bound)
  {
    return !bound.key ? native_tablet::BoundKind::Unbounded :
        (bound.inclusive ? native_tablet::BoundKind::Included : native_tablet::BoundKind::Excluded);
  }

  ::rust::Box<native_tablet::ReadHandle> read_;
};

class LocalReadView final : public ILocalReadView
{
public:
  explicit LocalReadView(::rust::Box<native_tx::SnapshotHandle> snapshot)
    : snapshot_(std::move(snapshot))
  {}

  int pin_physical(const uint64_t tablet_id, const LocalTabletCoverage &coverage, const bool allow_physical_only,
                   const common::ObIArray<share::schema::ObColDesc> *projection,
                   std::shared_ptr<const ILocalPhysicalRead> &read) const override
  {
    if (allow_physical_only && snapshot_->can_read_physical_only(
        tablet_id, coverage.from_exclusive, coverage.through, coverage.replay_lsn)) {
      read.reset();
      return common::OB_SUCCESS;
    }
    std::vector<uint32_t> columns;
    if (projection != nullptr) {
      columns.reserve(projection->count());
      for (int64_t i = 0; i < projection->count(); ++i) {
        columns.push_back(projection->at(i).col_id_);
      }
    }
    auto lease = snapshot_->pin_physical(
        tablet_id, coverage.from_exclusive, coverage.through, coverage.replay_lsn, {columns.data(), columns.size()});
    const int ret = local_transaction_error(lease->status());
    if (ret == common::OB_SUCCESS) {
      read = std::make_shared<LocalPhysicalRead>(std::move(lease));
    }
    return ret;
  }

private:
  int pin_native_rows(uint64_t tablet_id, std::shared_ptr<const ILocalRowSource> &read) const override
  {
    const common::ObTabletID id(tablet_id);
    read.reset();
    int ret = OB_SUCCESS;
    const native_tablet::StoreHandle *store = nullptr;
    if (OB_FAIL(native_row_store_for(id, store))) {
    } else if (store != nullptr) {
      auto pinned = store->pin_read(*snapshot_, tablet_id);
      if (OB_FAIL(native_tablet_read_status(pinned->read_status()))) {
      } else {
        read = std::make_shared<NativeTabletRead>(std::move(pinned));
      }
    }
    return ret;
  }

  ::rust::Box<native_tx::SnapshotHandle> snapshot_;
};

int set_local_read_view(::rust::Box<native_tx::SnapshotHandle> view,
                        transaction::ObTxReadSnapshot &snapshot)
{
  int ret = local_transaction_error(view->status());
  share::SCN version;
  if (ret == common::OB_SUCCESS) {
    if (view->version() >= share::OB_MAX_SCN_TS_NS) {
      ret = common::OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(version.convert_for_tx(static_cast<int64_t>(view->version())))) {
    } else {
      const bool has_writes = view->has_transaction_writes();
      snapshot.init_local_read(version, std::make_shared<LocalReadView>(std::move(view)));
      snapshot.has_write_state_ = has_writes;
    }
  }
  return ret;
}

class LocalReadTransaction final : public ILocalTransaction
{
public:
  LocalReadTransaction(::rust::Box<native_tx::ReadTransactionHandle> tx, const bool explicit_start)
    : tx_(std::move(tx)), explicit_(explicit_start)
  {}

  int update_idle_isolation(transaction::ObTxIsolationLevel) override { return common::OB_SUCCESS; }

  int read_snapshot(transaction::ObTxReadSnapshot &snapshot, const int64_t deadline_us,
                    LocalReadScope) override
  {
    int ret = local_transaction_error((*tx_)->status());
    if (ret == common::OB_SUCCESS && (*tx_)->requires_refresh()) {
      auto *service = share::server_service<storage::ObLSService>();
      std::optional<::rust::Box<native_tx::SnapshotHandle>> view;
      if (OB_ISNULL(service)) {
        ret = common::OB_NOT_INIT;
      } else if (OB_FAIL(service->admit_transaction_read(view, deadline_us))) {
      } else {
        ret = local_transaction_error((*tx_)->refresh(**view));
      }
    }
    return ret == common::OB_SUCCESS ? set_local_read_view((*tx_)->snapshot(), snapshot) : ret;
  }

  bool is_explicit() const override { return explicit_; }
  int64_t id() const override { return 0; }
  const char *state_name() const override { return tx_ ? "ACTIVE" : "FINISHED"; }
  bool is_read_only() const override { return true; }

  int finish(bool rollback) override
  {
    if (!rollback && tx_ && (*tx_)->status() == native_tx::Code::TimedOut) {
      return common::OB_TRANS_ROLLBACKED;
    }
    tx_.reset();
    return common::OB_SUCCESS;
  }
  int abort() override { return finish(true); }
  int savepoint(const common::ObString &name, const bool replace) override
  {
    return local_transaction_error((*tx_)->savepoint(savepoint_name(name), replace));
  }
  int has_pending_changes(const common::ObString &, bool &has_changes) const override
  {
    has_changes = false;
    return common::OB_SUCCESS;
  }
  int rollback_to(const common::ObString &name) override
  {
    return local_transaction_error((*tx_)->rollback_to(savepoint_name(name)));
  }
  int release_savepoint(const common::ObString &name) override
  {
    return local_transaction_error((*tx_)->release_savepoint(savepoint_name(name)));
  }

private:
  std::optional<::rust::Box<native_tx::ReadTransactionHandle>> tx_;
  const bool explicit_;
};

static void notify_native_waiters(uint64_t transaction_id)
{
  auto *manager = share::server_service<memtable::ObLockWaitMgr>();
  if (manager != nullptr) {
    manager->wakeup_native(transaction_id);
  }
}

static int local_parallel_error(native_tx::Code code)
{
  return code == native_tx::Code::InvalidStatement
      ? common::OB_GOT_SIGNAL_ABORTING : local_transaction_error(code);
}

class LocalParallelWriter final : public ILocalParallelWriter
{
public:
  LocalParallelWriter(::rust::Box<native_tx::WriteBranchHandle> writer, uint64_t transaction_id)
    : writer_(std::move(writer)), transaction_id_(transaction_id) {}
  int write_rows(LocalWriteMode, const common::ObTabletID &, LocalWriteSchema,
                 const transaction::ObTxReadSnapshot &, int64_t,
                 const common::ObIArray<share::schema::ObColDesc> &, int64_t,
                 const blocksstable::ObDatumRow *, int64_t, const blocksstable::ObDatumRow *,
                 int64_t, int64_t *, int64_t *, int64_t *) override;
  int refresh_statement_read(transaction::ObTxReadSnapshot &snapshot) override
  {
    return writer_ ? set_local_read_view((*writer_)->parallel_current_snapshot(), snapshot)
                   : common::OB_STATE_NOT_MATCH;
  }

  int begin_statement_savepoint() override
  {
    return writer_ ? local_parallel_error((*writer_)->begin_parallel_savepoint())
                   : common::OB_STATE_NOT_MATCH;
  }

  int finish_statement_savepoint(bool rollback) override
  {
    if (!writer_) {
      return common::OB_STATE_NOT_MATCH;
    }
    const auto code = (*writer_)->finish_parallel_savepoint(rollback);
    if (rollback && code == native_tx::Code::Ok) {
      notify_native_waiters(transaction_id_);
    }
    return local_parallel_error(code);
  }
  void finish(bool success) override
  {
    if (writer_) {
      native_tx::complete_parallel_writer(std::move(*writer_), success);
      writer_.reset();
    }
  }
private:
  std::optional<::rust::Box<native_tx::WriteBranchHandle>> writer_;
  const uint64_t transaction_id_;
};

class LocalParallelLaunch final : public ILocalParallelLaunch
{
public:
  LocalParallelLaunch(::rust::Box<native_tx::ParallelLaunchHandle> launch,
                      LocalLaunchKind kind, uint64_t transaction_id)
    : launch_(std::move(launch)), kind_(kind), transaction_id_(transaction_id) {}
  int open_task_writer(std::unique_ptr<ILocalParallelWriter> &writer) override
  {
    if (!launch_) {
      return common::OB_STATE_NOT_MATCH;
    }
    if (kind_ == LocalLaunchKind::READ) {
      return common::OB_SUCCESS;
    }
    auto branch = (*launch_)->open_writer(kind_ == LocalLaunchKind::PARTITION_WRITE);
    const int ret = local_parallel_error(branch->status());
    if (ret == common::OB_SUCCESS) {
      writer = std::make_unique<LocalParallelWriter>(std::move(branch), transaction_id_);
    }
    return ret;
  }

  void finish(bool success) override
  {
    if (launch_) {
      native_tx::complete_parallel_launch(std::move(*launch_), success);
      launch_.reset();
    }
  }
private:
  std::optional<::rust::Box<native_tx::ParallelLaunchHandle>> launch_;
  const LocalLaunchKind kind_;
  const uint64_t transaction_id_;
};

// Both primary-server transaction modes use the engine's durable transaction identity.
template <typename Interface>
class LocalEngineTransaction : public Interface
{
public:
  LocalEngineTransaction(storage::TransactionEngineLease lease, const bool explicit_start, const uint32_t session_id)
    : lease_(std::move(lease)), session_id_(session_id), explicit_(explicit_start)
  {}

  int begin(const transaction::ObTxParam &param)
  {
    using transaction::ObTxAccessMode;
    using transaction::ObTxIsolationLevel;
    const bool read_only = this->is_read_only();
    if (!param.is_valid() || param.access_mode_ != (read_only ? ObTxAccessMode::RD_ONLY : ObTxAccessMode::RW)) {
      return common::OB_INVALID_ARGUMENT;
    }
    if (param.isolation_ != ObTxIsolationLevel::RC && !transaction::is_RR_or_SERIAL_isolevel(param.isolation_)) {
      return common::OB_NOT_SUPPORTED;
    }
    const bool repeatable_read = transaction::is_RR_or_SERIAL_isolevel(param.isolation_);
    auto tx = lease_.get()->begin(
        repeatable_read, read_only, param.timeout_us_, session_id_, explicit_);
    const int ret = local_transaction_error(tx->status());
    if (ret == common::OB_SUCCESS) {
      tx_.emplace(std::move(tx));
    }
    return ret;
  }

  int update_idle_isolation(transaction::ObTxIsolationLevel isolation) override
  {
    if (!tx_) {
      return common::OB_ERR_UNEXPECTED;
    }
    return explicit_ ? common::OB_SUCCESS : local_transaction_error(
        lease_.get()->update_idle_isolation(**tx_, transaction::is_RR_or_SERIAL_isolevel(isolation)));
  }

  int read_snapshot(transaction::ObTxReadSnapshot &snapshot, int64_t, LocalReadScope) override
  {
    return set_local_read_view(lease_.get()->txn_snapshot(**tx_), snapshot);
  }

  bool is_explicit() const override { return explicit_; }
  int64_t id() const override { return static_cast<int64_t>((*tx_)->id()); }

  const char *state_name() const override
  {
    const auto outcome = lease_.get()->outcome(**tx_);
    if (outcome.code == native_tx::Code::Fenced) {
      return "COMMIT_UNKNOWN";
    }
    if (outcome.code == native_tx::Code::Ok) {
      switch (outcome.state) {
        case native_tx::ResultState::Active: return "ACTIVE";
        case native_tx::ResultState::Committed: return "COMMITTED";
        case native_tx::ResultState::Aborted: return "ABORTED";
        default: break;
      }
    }
    return "INVALID";
  }

  int finish(const bool rollback) override
  {
    if (!tx_) {
      return common::OB_SUCCESS;
    }
    const auto code = rollback ? lease_.get()->abort(**tx_) : lease_.commit(**tx_);
    int ret = local_transaction_error(code);
    if (code == native_tx::Code::Ok) {
      wake_native_waiters();
      tx_.reset();
    } else if (code == native_tx::Code::CommitUnknown) {
      wake_native_waiters();
    } else if (code == native_tx::Code::TimedOut) {
      wake_native_waiters();
      ret = common::OB_TRANS_ROLLBACKED;
    } else if (code == native_tx::Code::Finished) {
      const auto outcome = lease_.get()->outcome(**tx_);
      if (outcome.code == native_tx::Code::Ok) {
        if (outcome.state == native_tx::ResultState::Aborted) {
          ret = common::OB_TRANS_ROLLBACKED;
        } else if (outcome.state == native_tx::ResultState::Committed) {
          ret = common::OB_TRANS_COMMITED;
        }
      }
    }
    return ret;
  }

  int abort() override
  {
    const auto code = lease_.get()->abort(**tx_);
    if (code == native_tx::Code::Ok) {
      wake_native_waiters();
    }
    return local_transaction_error(code);
  }

  int savepoint(const common::ObString &name, const bool replace) override
  {
    return local_transaction_error(lease_.get()->savepoint_named(**tx_, savepoint_name(name), replace));
  }
  int has_pending_changes(const common::ObString &since, bool &has_changes) const override
  {
    return tx_ ? local_transaction_error(lease_.get()->has_pending_changes(**tx_, savepoint_name(since), has_changes))
               : common::OB_STATE_NOT_MATCH;
  }
  int rollback_to(const common::ObString &name) override
  {
    const auto code = lease_.get()->rollback_to_named(**tx_, savepoint_name(name));
    if (code == native_tx::Code::Ok) {
      wake_native_waiters();
    }
    return local_transaction_error(code);
  }
  int release_savepoint(const common::ObString &name) override
  {
    return local_transaction_error(lease_.get()->release_savepoint_named(**tx_, savepoint_name(name)));
  }

protected:
  void destroy_transaction()
  {
    if (tx_) {
      const int ret = this->finish(true);
      if (ret != common::OB_SUCCESS && ret != common::OB_TRANS_HAS_DECIDED && ret != common::OB_TRANS_COMMITED) {
        TRANS_LOG(WARN, "could not abort local transaction during session cleanup", K(ret));
      }
    }
  }

  void wake_native_waiters() const { notify_native_waiters(id()); }

  storage::TransactionEngineLease lease_;
  std::optional<::rust::Box<native_tx::TransactionHandle>> tx_;
  const uint32_t session_id_;

private:
  const bool explicit_;
};

class LocalPrimaryReadTransaction final : public LocalEngineTransaction<ILocalTransaction>
{
public:
  using LocalEngineTransaction::LocalEngineTransaction;

  ~LocalPrimaryReadTransaction() override { destroy_transaction(); }
  bool is_read_only() const override { return true; }
};

class LocalCommitNotification final : public native_tx::CommitNotification
{
public:
  LocalCommitNotification(uint64_t id, std::function<void(int)> callback)
    : transaction_id_(id), callback_(std::move(callback)) {}

  void complete(native_tx::Code code) noexcept override
  {
    auto complete_response = [id = transaction_id_, callback = std::move(callback_),
                              status = local_transaction_error(code)]() {
      notify_native_waiters(id);
      callback(status == common::OB_TRANS_TIMEOUT ? common::OB_TRANS_ROLLBACKED : status);
    };
    auto *service = share::server_service<storage::ObLSService>();
    if (service == nullptr || service->dispatch_commit_response(complete_response) != common::OB_SUCCESS) {
      complete_response();
    }
  }

private:
  uint64_t transaction_id_;
  std::function<void(int)> callback_;
};

class LocalTransaction final
  : public LocalEngineTransaction<ILocalWritableTransaction>, private ILocalStatementWriter
{
  using EngineTransaction = LocalEngineTransaction<ILocalWritableTransaction>;
public:
  using EngineTransaction::EngineTransaction;

  ~LocalTransaction() override { destroy_transaction(); }

  int read_snapshot(transaction::ObTxReadSnapshot &snapshot, int64_t deadline_us, LocalReadScope scope) override
  {
    if (statement_) {
      return scope == LocalReadScope::CURRENT_STATEMENT
          ? refresh_statement_read(snapshot) : common::OB_STATE_NOT_MATCH;
    }
    return EngineTransaction::read_snapshot(snapshot, deadline_us, scope);
  }

  int begin_write_statement(transaction::ObTxReadSnapshot &snapshot, ILocalStatementWriter *&writer,
                            const int64_t lock_timeout_us = -1,
                            const LocalWriteStatementScope scope = LocalWriteStatementScope::ROOT) override
  {
    writer = nullptr;
    if (scope == LocalWriteStatementScope::ROOT && !outer_statements_.empty()) {
      return common::OB_STATE_NOT_MATCH;
    }
    const int ret = scope == LocalWriteStatementScope::NESTED
        ? begin_nested_statement(snapshot, lock_timeout_us) : begin_statement(snapshot, lock_timeout_us);
    if (ret == common::OB_SUCCESS) {
      writer = this;
    }
    return ret;
  }

  int finish_write_statement(const bool rollback, const bool will_retry = false,
                             const LocalWriteStatementScope scope = LocalWriteStatementScope::ROOT) override
  {
    if (scope == LocalWriteStatementScope::NESTED) {
      return end_nested_statement(rollback);
    }
    return outer_statements_.empty() ? finish_active_statement(rollback, will_retry) : common::OB_STATE_NOT_MATCH;
  }

  int begin_statement(transaction::ObTxReadSnapshot &snapshot, const int64_t lock_timeout_us)
  {
    if (!tx_ || statement_) {
      return common::OB_ERR_UNEXPECTED;
    }
    auto statement = lease_.get()->begin_statement(**tx_);
    int ret = local_transaction_error(statement->status());
    if (ret == common::OB_SUCCESS) {
      statement_.emplace(std::move(statement));
      lock_timeout_us_ = lock_timeout_us;
      ret = set_local_read_view(lease_.get()->statement_snapshot(**statement_), snapshot);
      if (ret != common::OB_SUCCESS) {
        const int cleanup_ret = finish_active_statement(true, false);
        if (cleanup_ret != common::OB_SUCCESS && cleanup_ret != common::OB_TRANS_ROLLBACKED) {
          ret = cleanup_ret;
        }
      }
    }
    return ret;
  }

  int check_locking_read(const common::ObTabletID &tablet,
                         LocalScanBound lower, LocalScanBound upper, int64_t deadline) override
  {
    if (!tx_ || !statement_) {
      return common::OB_ERR_UNEXPECTED;
    }
    auto watch = lease_.get()->watch_locking_read(
        **tx_, **statement_, tablet.id(), local_bound_kind(lower), local_bound_bytes(lower),
        local_bound_kind(upper), local_bound_bytes(upper));
    return finish_lock_watch(std::move(watch), tablet, deadline);
  }

  int refresh_statement_read(transaction::ObTxReadSnapshot &snapshot) override
  {
    return tx_ && statement_
        ? set_local_read_view(lease_.get()->statement_current_snapshot(**tx_, **statement_), snapshot)
        : common::OB_ERR_UNEXPECTED;
  }

  int renew_read_committed_snapshot(transaction::ObTxReadSnapshot &snapshot) override
  {
    return tx_ && statement_ && !parallel_ && !statement_savepoint_
        ? set_local_read_view(lease_.get()->renew_statement_snapshot(**tx_, **statement_), snapshot)
        : common::OB_STATE_NOT_MATCH;
  }

  int begin_statement_savepoint() override
  {
    if (!tx_ || !statement_ || statement_savepoint_) {
      return common::OB_ERR_UNEXPECTED;
    }
    auto point = lease_.get()->savepoint(**tx_);
    const auto code = point->status();
    if (code == native_tx::Code::Ok) {
      statement_savepoint_.emplace(std::move(point));
    }
    return local_transaction_error(code);
  }

  int finish_statement_savepoint(const bool rollback) override
  {
    if (!tx_ || !statement_ || !statement_savepoint_) {
      return common::OB_ERR_UNEXPECTED;
    }
    auto code = native_tx::Code::Ok;
    if (rollback) {
      code = lease_.get()->rollback_to(**tx_, **statement_savepoint_);
      if (code == native_tx::Code::Ok) {
        wake_native_waiters();
      }
    }
    if (code == native_tx::Code::Ok) {
      code = lease_.get()->release_savepoint(**tx_, **statement_savepoint_);
    }
    if (code == native_tx::Code::Ok) {
      statement_savepoint_.reset();
    }
    return local_transaction_error(code);
  }

  int begin_nested_statement(transaction::ObTxReadSnapshot &snapshot, int64_t lock_timeout)
  {
    if (!statement_) {
      return common::OB_STATE_NOT_MATCH;
    }
    if (parallel_) {
      const int ret = local_transaction_error((*parallel_)->join());
      if (ret != common::OB_SUCCESS) {
        return ret;
      }
      parallel_.reset();
    }

    outer_statements_.push_back({std::move(*statement_), std::move(statement_savepoint_),
                                lock_timeout_us_, lock_wait_started_at_us_});
    statement_.reset();
    statement_savepoint_.reset();
    lock_wait_started_at_us_ = 0;
    const int ret = begin_statement(snapshot, lock_timeout);
    if (ret != common::OB_SUCCESS) {
      restore_outer_statement();
    }
    return ret;
  }

  int end_nested_statement(bool rollback)
  {
    if (outer_statements_.empty()) {
      return common::OB_STATE_NOT_MATCH;
    }
    const int ret = finish_active_statement(rollback, false);
    restore_outer_statement();
    return ret;
  }

  int begin_savepoint_scope() override
  {
    if (!tx_) {
      return common::OB_STATE_NOT_MATCH;
    }
    auto scope = lease_.get()->begin_savepoint_scope(**tx_);
    const auto code = scope->status();
    if (code == native_tx::Code::Ok) {
      savepoint_scopes_.push_back(std::move(scope));
    }
    return local_transaction_error(code);
  }

  int end_savepoint_scope() override
  {
    if (!tx_ || savepoint_scopes_.empty()) {
      return common::OB_SAVEPOINT_NOT_EXIST;
    }
    const auto code = lease_.get()->end_savepoint_scope(**tx_, *savepoint_scopes_.back());
    if (code == native_tx::Code::Ok || code == native_tx::Code::Finished) {
      savepoint_scopes_.pop_back();
    }
    return local_transaction_error(code);
  }

  int enable_parallel() override
  {
    if (!tx_ || !statement_ || parallel_) {
      return common::OB_ERR_UNEXPECTED;
    }
    auto scope = lease_.get()->enable_parallel(**tx_, **statement_);
    const int ret = local_transaction_error(scope->status());
    if (ret == common::OB_SUCCESS) {
      parallel_.emplace(std::move(scope));
    }
    return ret;
  }

  bool has_parallel_statement() const override { return parallel_.has_value(); }

  int register_parallel_launch(LocalLaunchKind kind, std::shared_ptr<ILocalParallelLaunch> &launch) override
  {
    if (!parallel_) {
      return common::OB_ERR_UNEXPECTED;
    }
    auto handle = (*parallel_)->register_launch(kind != LocalLaunchKind::READ);
    const int ret = local_transaction_error(handle->status());
    if (ret == common::OB_SUCCESS) {
      launch = std::make_shared<LocalParallelLaunch>(std::move(handle), kind, id());
    }
    return ret;
  }

  int finish_active_statement(const bool rollback, const bool will_retry)
  {
    const int ret = end_statement(rollback, will_retry);
    if (!tx_ || !statement_) {
      return ret;
    }
    // Retryable lock errors after a successful close no longer own a statement.
    // An open boundary needs a full abort before the transaction can continue.
    const int abort_ret = abort();
    TRANS_LOG_RET(WARN, ret, "aborting transaction after statement cleanup failed", K(abort_ret));
    if (abort_ret == common::OB_SUCCESS) {
      statement_savepoint_.reset();
      statement_.reset();
      lock_wait_started_at_us_ = 0;
      return common::OB_TRANS_ROLLBACKED;
    }
    // The engine keeps a failed abort retryable and rejects further commits.
    return abort_ret;
  }

  int end_statement(const bool rollback, const bool will_retry)
  {
    if (!tx_ || !statement_) {
      return common::OB_ERR_UNEXPECTED;
    }
    int wait_ret = common::OB_SUCCESS;
    auto code = native_tx::Code::Ok;
    if (parallel_) {
      auto watch = native_tx::finish_parallel_statement(std::move(*parallel_), rollback, will_retry);
      parallel_.reset();
      code = watch->status();
      if (code == native_tx::Code::Ok && watch->holder() != 0) {
        const common::ObTabletID tablet(watch->tablet());
        const int64_t now = common::ObTimeUtility::current_time();
        const int64_t remaining = watch->remaining_wait_us();
        const int64_t deadline = now + MIN(INT64_MAX - now, remaining);
        wait_ret = finish_lock_watch(std::move(watch), tablet, deadline);
        if (wait_ret == common::OB_TRY_LOCK_ROW_CONFLICT) {
          wait_ret = common::OB_SUCCESS;
        }
      } else if (code == native_tx::Code::TimedOut || code == native_tx::Code::Deadlock) {
        wait_ret = code == native_tx::Code::TimedOut ? common::OB_ERR_EXCLUSIVE_LOCK_CONFLICT
                                                     : common::OB_DEAD_LOCK;
        code = native_tx::Code::Ok;
      }
    } else {
      code = lease_.get()->end_statement(**tx_, **statement_, rollback);
    }
    if (rollback && code == native_tx::Code::Finished) {
      const auto outcome = lease_.get()->outcome(**tx_);
      if (outcome.code == native_tx::Code::Ok && outcome.state == native_tx::ResultState::Aborted) {
        code = native_tx::Code::Ok;
      }
    }
    if (code == native_tx::Code::Ok) {
      if (rollback) {
        wake_native_waiters();
      }
      statement_savepoint_.reset();
      statement_.reset();
      if (!will_retry || !rollback) {
        lock_wait_started_at_us_ = 0;
      }
    }
    return wait_ret == common::OB_SUCCESS ? local_transaction_error(code) : wait_ret;
  }

  int refresh_retry_snapshot() override
  {
    return tx_ && !is_explicit() && !statement_ && !statement_savepoint_
        ? local_transaction_error(lease_.get()->refresh_retry_snapshot(**tx_))
        : common::OB_STATE_NOT_MATCH;
  }

  int write_rows(LocalWriteMode mode, const common::ObTabletID &tablet_id, LocalWriteSchema schema,
                  const transaction::ObTxReadSnapshot &snapshot, const int64_t deadline_us,
                  const common::ObIArray<share::schema::ObColDesc> &columns,
                  const int64_t key_count, const blocksstable::ObDatumRow *rows,
                  const int64_t count, const blocksstable::ObDatumRow *old_rows,
                  int64_t lock_deadline_us, int64_t *duplicate_row, int64_t *applied_rows,
                  int64_t *affected_rows) override;

  int reserve_tablet_writes(const common::ObIArray<common::ObTabletID> &tablets) override
  {
    std::vector<uint64_t> ids;
    const int ret = collect_write_tablets(tablets, ids);
    return ret != common::OB_SUCCESS ? ret
        : local_transaction_error(lease_.get()->reserve_tablet_writes(**tx_, {ids.data(), ids.size()}));
  }

  int stage_write_schema(const common::ObIArray<common::ObTabletID> &tablets, int64_t version) override
  {
    if (version <= 0) {
      return common::OB_INVALID_ARGUMENT;
    }
    std::vector<uint64_t> ids;
    const int ret = collect_write_tablets(tablets, ids);
    return ret != common::OB_SUCCESS ? ret
        : local_transaction_error(lease_.get()->stage_write_schema(
            **tx_, {ids.data(), ids.size()}, static_cast<uint64_t>(version)));
  }

  int stage_write_reservation(const uint64_t owner,
                              const common::ObIArray<common::ObTabletID> &tablets) override
  {
    std::vector<uint64_t> ids;
    const int ret = tablets.empty() ? common::OB_SUCCESS : collect_write_tablets(tablets, ids);
    return ret != common::OB_SUCCESS ? ret
        : local_transaction_error(lease_.get()->stage_write_reservation(
            **tx_, owner, {ids.data(), ids.size()}));
  }

  int stage_snapshot_hold(const uint64_t id, const bool retain) override
  {
    return tx_ && id > 0
        ? local_transaction_error(lease_.get()->stage_snapshot_hold(**tx_, id, retain))
        : common::OB_INVALID_ARGUMENT;
  }

  int lock_schema(const transaction::tablelock::ObLockOBJType resource, const uint64_t object_id,
                  const bool exclusive, const int64_t timeout_us) override
  {
    using transaction::tablelock::ObLockOBJType;
    using native_tx::SchemaResourceKind;
    SchemaResourceKind kind;
    switch (resource) {
      case ObLockOBJType::OBJ_TYPE_RUNTIME: kind = SchemaResourceKind::Catalog; break;
      case ObLockOBJType::OBJ_TYPE_COMMON_OBJ: kind = SchemaResourceKind::ObjectId; break;
      default: return common::OB_NOT_SUPPORTED;
    }
    return tx_ ? local_transaction_error(lease_.get()->lock_schema(
                     **tx_, kind, object_id, exclusive, static_cast<uint64_t>(MAX(timeout_us, 0))))
               : common::OB_ERR_UNEXPECTED;
  }

  int lock_objects(const common::ObIArray<transaction::tablelock::ObLockID> &objects,
                   const transaction::tablelock::ObLockRequest &request,
                   const uint64_t intent_table) override
  {
    using namespace common;
    using namespace transaction::tablelock;
    using Kind = native_tx::ObjectLockKind;
    using Mode = native_tx::ObjectLockMode;
    int ret = OB_SUCCESS;
    Mode mode;
    switch (request.lock_mode_) {
      case ROW_SHARE: mode = Mode::RowShare; break;
      case ROW_EXCLUSIVE: mode = Mode::RowExclusive; break;
      case SHARE: mode = Mode::Share; break;
      case SHARE_ROW_EXCLUSIVE: mode = Mode::ShareRowExclusive; break;
      case EXCLUSIVE: mode = Mode::Exclusive; break;
      default: return OB_INVALID_ARGUMENT;
    }
    std::vector<native_tx::ObjectLockTarget> targets;
    targets.reserve(objects.count() + (intent_table != OB_INVALID_ID));
    if (intent_table != OB_INVALID_ID) {
      const auto intent = mode == Mode::RowShare || mode == Mode::Share
          ? Mode::RowShare : Mode::RowExclusive;
      targets.push_back({Kind::Table, intent_table, intent});
    }
    for (int64_t i = 0; i < objects.count(); ++i) {
      const auto &object = objects.at(i);
      Kind kind;
      switch (object.obj_type_) {
        case ObLockOBJType::OBJ_TYPE_TABLE: kind = Kind::Table; break;
        case ObLockOBJType::OBJ_TYPE_TABLET: kind = Kind::Tablet; break;
        case ObLockOBJType::OBJ_TYPE_ONLINE_DDL_TABLE: kind = Kind::OnlineDdlTable; break;
        case ObLockOBJType::OBJ_TYPE_ONLINE_DDL_TABLET: kind = Kind::OnlineDdlTablet; break;
        case ObLockOBJType::OBJ_TYPE_REFRESH_VECTOR_INDEX: kind = Kind::VectorRefresh; break;
        case ObLockOBJType::OBJ_TYPE_MYSQL_LOCK_FUNC: kind = Kind::Named; break;
        case ObLockOBJType::OBJ_TYPE_DBMS_LOCK: kind = Kind::Dbms; break;
        default: return OB_NOT_SUPPORTED;
      }
      targets.push_back({kind, object.obj_id_, mode});
    }
    if (!tx_ || targets.empty() || !request.owner_id_.is_valid()) {
      return OB_INVALID_ARGUMENT;
    }
    const bool durable = request.op_type_ == OUT_TRANS_LOCK || request.op_type_ == OUT_TRANS_UNLOCK;
    if (!durable && request.op_type_ != IN_TRANS_COMMON_LOCK) {
      return OB_NOT_SUPPORTED;
    }
    const bool acquire = request.op_type_ != OUT_TRANS_UNLOCK;
    auto priority = request.lock_priority_;
    if (!durable && priority == ObTableLockPriority::NORMAL
        && (mode == Mode::RowShare || mode == Mode::RowExclusive)) {
      priority = ObTableLockPriority::LOW;
    }
    ret = local_transaction_error(lease_.get()->lock_objects(
        **tx_, {targets.data(), targets.size()}, request.owner_id_.type(),
        request.owner_id_.id(), request.owner_id_.is_session_id_owner(), durable, acquire,
        static_cast<uint8_t>(priority), static_cast<uint64_t>(MAX(request.timeout_us_, 0))));
    if (ret == OB_TRY_LOCK_ROW_CONFLICT) {
      ret = request.is_from_sql_ ? OB_ERR_EXCLUSIVE_LOCK_CONFLICT : OB_EAGAIN;
    }
    return ret;
  }


  int register_suspended_parent(const int64_t parent_id) override
  {
    return local_transaction_error(lease_.get()->register_suspended_parent(**tx_, parent_id));
  }
  int stage_ddl_effect(const transaction::ObTxDataSourceType type,
                       const char *buf, const int64_t len) override
  {
    using transaction::ObTxDataSourceType;
    if (!tx_ || buf == nullptr || len <= 0) {
      return common::OB_INVALID_ARGUMENT;
    }
    native_tx::StorageEffectKind kind;
    switch (type) {
      case ObTxDataSourceType::CREATE_TABLET_NEW_MDS: {
        std::vector<uint8_t> fork_effect;
        bool native_storage = false;
        const int ret = storage::ObTabletCreateMdsHelper::prepare_create_effect(buf, len, fork_effect, native_storage);
        if (ret != common::OB_SUCCESS) {
          return ret;
        }
        if (!fork_effect.empty()) {
          return local_transaction_error(lease_.get()->stage_storage_effect(
              **tx_, native_tx::StorageEffectKind::CreateForkTablets,
              {fork_effect.data(), fork_effect.size()}));
        }
        kind = native_storage ? native_tx::StorageEffectKind::CreateNativeTablets
                              : native_tx::StorageEffectKind::CreateTablets;
        break;
      }
      case ObTxDataSourceType::DELETE_TABLET_NEW_MDS: {
        obcall::ObBatchRemoveTabletArg arg;
        int64_t pos = 0;
        int ret = arg.deserialize(buf, len, pos);
        if (ret != common::OB_SUCCESS) {
          return ret;
        }
        if (pos != len || !arg.is_valid()) {
          return common::OB_INVALID_ARGUMENT;
        }
        storage::ObLS *ls = nullptr;
        if (OB_FAIL(share::server_service<storage::ObLSService>()->get_ls(ls))) {
          return ret;
        }
        std::vector<uint64_t> ids;
        ids.reserve(arg.tablet_ids_.count());
        for (int64_t i = 0; i < arg.tablet_ids_.count(); ++i) {
          const auto &id = arg.tablet_ids_.at(i);
          if (!id.is_valid() || id.is_ls_inner_tablet()) {
            return common::OB_INVALID_ARGUMENT;
          }
          storage::ObTabletHandle tablet;
          if (OB_FAIL(ls->get_tablet_svr()->get_tablet(id, tablet, 0, storage::ObMDSGetTabletMode::READ_WITHOUT_CHECK))) {
            return ret;
          }
          const auto &status = tablet.get_obj()->get_tablet_meta().last_persisted_committed_tablet_status_;
          if (!tablet.get_obj()->get_tablet_addr().is_disked() || !status.create_commit_scn_.is_valid_and_not_min()
              || status.tablet_status_ != storage::ObTabletStatus::NORMAL) {
            return common::OB_STATE_NOT_MATCH;
          }
          ids.push_back(id.id());
        }
        return local_transaction_error(lease_.get()->stage_tablet_removal(
            **tx_, {ids.data(), ids.size()}));
      }
      case ObTxDataSourceType::TABLET_BINDING: {
        storage::ObTabletBindingMdsArg arg;
        const int ret = storage::ObTabletBindingMdsHelper::decode_binding_effect(buf, len, arg);
        if (ret != common::OB_SUCCESS) {
          return ret;
        }
        kind = native_tx::StorageEffectKind::TabletBinding;
        break;
      }
      case ObTxDataSourceType::SYNC_TRUNCATE_INFO: {
        std::vector<uint8_t> payload;
        const int ret = storage::ObTruncateInfoMdsHelper::prepare_truncate_effect(buf, len, payload);
        return ret != common::OB_SUCCESS ? ret : local_transaction_error(
            lease_.get()->stage_storage_effect(**tx_, native_tx::StorageEffectKind::TruncateIndex,
                                               {payload.data(), payload.size()}));
      }
      case ObTxDataSourceType::TABLET_FORK: {
        storage::ObTabletForkMdsArg arg;
        const int ret = storage::ObTabletForkMdsHelper::decode_fork_effect(buf, len, arg);
        if (ret != common::OB_SUCCESS) {
          return ret;
        }
        kind = native_tx::StorageEffectKind::ForkTabletMetadata;
        break;
      }
      case ObTxDataSourceType::DDL_COMPLETE_MDS: {
        storage::ObTabletDDLCompleteArg arg;
        const int ret = storage::ObTabletDDLCompleteMdsHelper::decode_complete_effect(buf, len, arg);
        if (ret != common::OB_SUCCESS) {
          return ret;
        }
        kind = native_tx::StorageEffectKind::CompleteTabletDdl;
        break;
      }
      case ObTxDataSourceType::DDL_TRANS:
        kind = native_tx::StorageEffectKind::DdlSignal;
        break;
      default:
        return common::OB_NOT_SUPPORTED;
    }
    return local_transaction_error(lease_.get()->stage_storage_effect(
        **tx_, kind, {reinterpret_cast<const uint8_t *>(buf), static_cast<size_t>(len)}));
  }

  LocalCommitResult submit_row_commit(std::function<void(int)> completed) override
  {
    if (!tx_ || statement_ || !outer_statements_.empty()) {
      return {common::OB_SUCCESS, false};
    }
    std::unique_ptr<native_tx::CommitNotification> notification(
        new (std::nothrow) LocalCommitNotification(id(), std::move(completed)));
    if (!notification) {
      return {common::OB_ALLOCATE_MEMORY_FAILED, false};
    }
    const auto result = lease_.get()->submit_row_commit(**tx_, std::move(notification));
    if (result.accepted) {
      tx_.reset();
    }
    const int status = result.code == native_tx::Code::TimedOut
        ? common::OB_TRANS_ROLLBACKED : local_transaction_error(result.code);
    return {status, result.accepted};
  }

  int finish(const bool rollback) override
  {
    if (tx_ && !rollback && statement_) {
      return common::OB_ERR_UNEXPECTED;
    }
    const int ret = EngineTransaction::finish(rollback);
    if (ret == common::OB_SUCCESS) {
      statement_.reset();
    }
    return ret;
  }

private:
  int collect_write_tablets(const common::ObIArray<common::ObTabletID> &tablets,
                            std::vector<uint64_t> &ids) const
  {
    if (!tx_) {
      return common::OB_ERR_UNEXPECTED;
    }
    ids.reserve(tablets.count());
    for (int64_t i = 0; i < tablets.count(); ++i) {
      if (!tablets.at(i).is_valid() || tablets.at(i).is_ls_inner_tablet()) {
        return common::OB_INVALID_ARGUMENT;
      }
      ids.push_back(tablets.at(i).id());
    }
    return common::OB_SUCCESS;
  }

  int finish_lock_watch(::rust::Box<native_tx::LockReleaseHandle> watch,
                        const common::ObTabletID &tablet, int64_t deadline_us)
  {
    const auto status = watch->status();
    if (status == native_tx::Code::Deadlock || status == native_tx::Code::TimedOut) {
      wake_native_waiters();
    }
    if (status == native_tx::Code::TimedOut) {
      return common::OB_ERR_EXCLUSIVE_LOCK_CONFLICT;
    }
    if (status != native_tx::Code::Ok) {
      return local_transaction_error(status);
    }
    if (watch->holder() == 0) {
      return common::OB_SUCCESS;
    }
    const int64_t now = common::ObTimeUtility::current_time();
    if (lock_wait_started_at_us_ == 0) {
      lock_wait_started_at_us_ = now;
    }
    // Preserve the first conflict's start time across retries.
    if (lock_timeout_us_ >= 0 && lock_timeout_us_ < deadline_us - lock_wait_started_at_us_) {
      deadline_us = lock_wait_started_at_us_ + lock_timeout_us_;
    }
    if (now >= deadline_us) {
      return common::OB_ERR_EXCLUSIVE_LOCK_CONFLICT;
    }
    if (session_id_ != 0 && memtable::ObLockWaitMgr::get_thread_node() != nullptr) {
      auto *manager = share::server_service<memtable::ObLockWaitMgr>();
      if (manager != nullptr) {
        manager->post_native_wait(std::move(watch), tablet, deadline_us, session_id_, id());
      }
    }
    return common::OB_TRY_LOCK_ROW_CONFLICT;
  }

  int write_status(native_tx::Code code, const storage::TransactionRowBatch &batch,
                   native_tx::WriteTarget target, int64_t deadline_us)
  {
    if (code == native_tx::Code::Conflict) {
      auto watch = batch.watch_write_blocker(*lease_.get(), **tx_, **statement_, target);
      const int ret = finish_lock_watch(std::move(watch), common::ObTabletID(target.tablet), deadline_us);
      return ret == common::OB_SUCCESS ? common::OB_TRY_LOCK_ROW_CONFLICT : ret;
    } else if (code == native_tx::Code::LocalAppendDisabled || code == native_tx::Code::Fenced) {
      wake_native_waiters();
    }
    return local_transaction_error(code);
  }

  struct StatementFrame
  {
    ::rust::Box<native_tx::StatementHandle> statement;
    std::optional<::rust::Box<native_tx::SavepointHandle>> savepoint;
    int64_t lock_timeout_us;
    int64_t lock_wait_started_at_us;
  };

  void restore_outer_statement()
  {
    auto &frame = outer_statements_.back();
    statement_.emplace(std::move(frame.statement));
    statement_savepoint_ = std::move(frame.savepoint);
    lock_timeout_us_ = frame.lock_timeout_us;
    lock_wait_started_at_us_ = frame.lock_wait_started_at_us;
    outer_statements_.pop_back();
  }

  int64_t lock_timeout_us_ = -1;
  int64_t lock_wait_started_at_us_ = 0;
  std::optional<::rust::Box<native_tx::StatementHandle>> statement_;
  std::vector<StatementFrame> outer_statements_;
  std::vector<::rust::Box<native_tx::SavepointScopeHandle>> savepoint_scopes_;
  std::optional<::rust::Box<native_tx::ParallelStatementHandle>> parallel_;
  std::optional<::rust::Box<native_tx::SavepointHandle>> statement_savepoint_;
};

static int write_local_rows(const LocalWriteMode mode, const common::ObTabletID &tablet_id,
                                  const LocalWriteSchema schema,
                                  const transaction::ObTxReadSnapshot &snapshot,
                                  const int64_t deadline_us,
                                  const common::ObIArray<share::schema::ObColDesc> &columns,
                                  const int64_t key_count,
                                  const blocksstable::ObDatumRow *rows, const int64_t count,
                                  const blocksstable::ObDatumRow *old_rows,
                                  const int64_t lock_deadline_us, int64_t *duplicate_row, int64_t *applied_rows,
                                  int64_t *affected_rows,
                                  auto &&write, auto &&lock, auto &&insert, auto &&status,
                                  auto &&insert_native)
{
  using namespace common;
  using namespace storage;
  using namespace blocksstable;
  if (applied_rows != nullptr) {
    *applied_rows = 0;
  }
  if (affected_rows != nullptr) {
    *affected_rows = 0;
  }
  if (rows == nullptr || count <= 0
      || key_count <= 0 || key_count > columns.count() || key_count > OB_INNER_MAX_ROWKEY_COLUMN_NUMBER) {
    return OB_INVALID_ARGUMENT;
  }
  int ret = OB_SUCCESS;
  const native_tablet::StoreHandle *native_store = nullptr;
  if (schema.creating_index && (mode != LocalWriteMode::INSERT || !schema.dml_table.is_storage_index_table())) {
    return OB_INVALID_ARGUMENT;
  } else if (mode == LocalWriteMode::INSERT && !schema.creating_index
      && OB_FAIL(native_row_store_for(tablet_id, native_store))) {
    return ret;
  }
  bool has_lob_key = false;
  TransactionRowBatch::InheritedKeys inherited_keys;
  for (int64_t i = 0; i < key_count; ++i) {
    const auto &column = columns.at(i);
    if (ob_is_text_tc(column.col_type_.get_type())) {
      has_lob_key = true;
      if (schema.index_lob_inrow_threshold >= 0 && schema.dml_table.is_data_table_rowkey(column.col_id_)) {
        inherited_keys.set(i);
      }
    }
    if (column.col_order_ != ObOrderType::ASC) {
      return OB_NOT_SUPPORTED;
    }
  }
  if (ObTimeUtility::current_time() >= deadline_us) {
    return OB_TIMEOUT;
  }
  const native_tx::WriteTarget target{tablet_id.id(),
      schema.version > 0 ? static_cast<uint64_t>(schema.version) : 0};
  auto batch_mode = native_tx::WriteKind::Update;
  switch (mode) {
    case LocalWriteMode::INSERT: batch_mode = native_tx::WriteKind::Insert; break;
    case LocalWriteMode::UPDATE: break;
    case LocalWriteMode::DELETE: batch_mode = native_tx::WriteKind::Delete; break;
    case LocalWriteMode::LOCK: batch_mode = native_tx::WriteKind::Lock; break;
  }
  if (mode == LocalWriteMode::UPDATE && schema.allow_update_patch
      && schema.updated_column_ids != nullptr && !schema.updated_column_ids->empty()) {
    batch_mode = native_tx::WriteKind::UpdatePatch;
  }
  ObSEArray<ObDatumRowkey, 16> keys;
  const bool owns_lobs = schema.dml_table.is_valid() && schema.index_lob_inrow_threshold < 0
      && !is_sys_table(schema.dml_table.get_table_id());
  std::unique_ptr<TransactionLobBatch> lobs;
  for (int64_t i = key_count; owns_lobs && mode != LocalWriteMode::LOCK && i < columns.count(); ++i) {
    if (TransactionLobBatch::writes_column(mode, schema, columns.at(i))) {
      lobs = std::make_unique<TransactionLobBatch>(tablet_id, schema, snapshot, deadline_us);
      break;
    }
  }
  TransactionRowBatch batch(columns, key_count, batch_mode, has_lob_key,
                            schema.index_lob_inrow_threshold, inherited_keys, owns_lobs);
  if (mode == LocalWriteMode::UPDATE && schema.updated_column_ids != nullptr) {
    ret = batch.prepare_update_columns(*schema.updated_column_ids);
  }
  auto flush_lobs = [&](int64_t applied) {
    if (!lobs) return OB_SUCCESS;
    lobs->keep_applied(applied);
    const auto target = lobs->target();
    if (lobs->erased().count() != 0) {
      const auto code = write(lobs->erased(), target, nullptr);
      const int result = status(code, lobs->erased(), target, deadline_us);
      if (result != OB_SUCCESS) return result;
    }
    if (lobs->added().count() != 0) {
      const native_tablet::StoreHandle *lob_store = nullptr;
      const int lookup = native_row_store_for(common::ObTabletID(target.tablet), lob_store);
      if (lookup != OB_SUCCESS) {
        return lookup;
      } else if (lob_store != nullptr) {
        const auto result = insert_native(*lob_store, lobs->added(), target);
        return result.status.storage == native_tablet::StorageCode::Transaction
            ? status(result.status.transaction, lobs->added(), target, deadline_us)
            : native_tablet_read_status(result.status);
      }
      // The tablet allocator assigned each new LOB ID exclusively to this batch.
      const native_tx::InsertProbe probe{target, 0, 0, 0};
      std::vector<uint8_t> absent(lobs->added().count(), 0);
      const auto result = insert(lobs->added(), probe, ::rust::Slice<const uint8_t>(absent.data(), absent.size()));
      return status(result.code, lobs->added(), target, deadline_us);
    }
    return OB_SUCCESS;
  };
  for (int64_t i = 0; OB_SUCC(ret) && i < count; ++i) {
    const ObDatumRow *old_row = old_rows == nullptr ? nullptr : &old_rows[i];
    const ObDatumRow *prepared = &rows[i];
    ObDatumRow replacement;
    if (lobs && OB_FAIL(lobs->prepare(i, mode, columns, key_count, old_row, prepared, replacement))) {
    } else if (OB_FAIL(batch.append(*prepared, old_row, deadline_us))) {
    } else if (mode == LocalWriteMode::INSERT && native_store == nullptr) {
      ObDatumRowkey key;
      if (OB_FAIL(key.assign(rows[i].storage_datums_, key_count))) {
      } else if (OB_FAIL(keys.push_back(key))) {
      }
    }
  }
  if (OB_FAIL(ret)) {
    return ret;
  } else if (mode != LocalWriteMode::INSERT) {
    const auto code = write(batch, target, affected_rows);
    const int64_t wait_deadline = lock_deadline_us < 0 ? deadline_us : MIN(deadline_us, lock_deadline_us);
    ret = status(code, batch, target, wait_deadline);
    return ret == OB_SUCCESS ? flush_lobs(count) : ret;
  }

  const auto finish_insert = [&](const native_tx::InsertResult result) {
    if (result.code == native_tx::Code::DuplicateKey && duplicate_row != nullptr) {
      *duplicate_row = static_cast<int64_t>(result.duplicate_row);
    }
    if (applied_rows != nullptr) {
      *applied_rows = static_cast<int64_t>(result.applied_rows);
    }
    const int write_ret = status(result.code, batch, target, deadline_us);
    const int aux_ret = result.applied_rows == 0 ? OB_SUCCESS : flush_lobs(result.applied_rows);
    return aux_ret != OB_SUCCESS ? aux_ret : write_ret;
  };
  if (schema.creating_index) {
    const native_tx::InsertProbe probe{target, 0, 0, 0};
    const std::vector<uint8_t> absent(count, 0);
    return finish_insert(insert(batch, probe, {absent.data(), absent.size()}));
  }
  if (native_store != nullptr) {
    const auto result = insert_native(*native_store, batch, target);
    return result.status.storage == native_tablet::StorageCode::Ok
            || result.status.storage == native_tablet::StorageCode::Transaction
        ? finish_insert({result.status.transaction, result.duplicate_row, result.applied_rows})
        : native_tablet_read_status(result.status);
  }

  auto *access = share::server_service<ObAccessService>();
  if (access == nullptr) {
    return OB_ERR_UNEXPECTED;
  }
  ObTabletTableIterator pinned;
  TabletPhysicalRead physical_read;
  native_tx::InsertProbe probe{target, 0, 0, 0};
  ObSEArray<uint8_t, 32> present;
  bool needs_unique_key_reservation = false;
  ret = access->probe_insert_base(tablet_id, snapshot, deadline_us, keys, columns,
      false /* unique_keys_reserved */, pinned, physical_read, probe.upper_version, probe.physical_after,
      probe.physical_through, present, needs_unique_key_reservation, schema.base_row_inserted);
  if (ret == OB_REPLICA_NOT_READABLE && needs_unique_key_reservation) {
    ret = status(lock(batch, target), batch, target, deadline_us);
    if (OB_SUCC(ret)) {
      // Repin the Tablet after taking the locks. A major may have become
      // readable since the first probe.
      ret = access->probe_insert_base(tablet_id, snapshot, deadline_us, keys, columns,
          true /* unique_keys_reserved */, pinned, physical_read, probe.upper_version, probe.physical_after,
          probe.physical_through, present, needs_unique_key_reservation);
    }
  }
  if (OB_FAIL(ret)) {
  } else if (present.count() != count) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ret = finish_insert(insert(batch, probe, {&present.at(0), static_cast<size_t>(present.count())}));
  }
  return ret;
}
int LocalTransaction::write_rows(const LocalWriteMode mode, const common::ObTabletID &tablet_id,
                                  const LocalWriteSchema schema,
                                  const transaction::ObTxReadSnapshot &snapshot,
                                  const int64_t deadline_us,
                                  const common::ObIArray<share::schema::ObColDesc> &columns,
                                  const int64_t key_count,
                                  const blocksstable::ObDatumRow *rows, const int64_t count,
                                  const blocksstable::ObDatumRow *old_rows,
                                  const int64_t lock_deadline_us, int64_t *duplicate_row, int64_t *applied_rows,
                                  int64_t *affected_rows)
{
  if (!tx_ || !statement_) {
    return common::OB_INVALID_ARGUMENT;
  }
  return write_local_rows(mode, tablet_id, schema, snapshot, deadline_us, columns,
      key_count, rows, count, old_rows, lock_deadline_us, duplicate_row, applied_rows, affected_rows,
      [&](const auto &batch, auto target, int64_t *affected) {
        return batch.write_statement(*lease_.get(), **tx_, **statement_, target, affected);
      },
      [&](const auto &batch, auto target) { return batch.lock_statement_keys(*lease_.get(), **tx_, **statement_, target); },
      [&](const auto &batch, auto probe, ::rust::Slice<const uint8_t> present) {
        return batch.insert_with_base(*lease_.get(), **tx_, **statement_, probe, present);
      },
      [&](auto code, const auto &batch, auto target, auto deadline) {
        return write_status(code, batch, target, deadline);
      },
      [&](const auto &store, const auto &batch, auto target) {
        return batch.insert_in_row_store(store, *lease_.get(), **tx_, **statement_, target);
      });
}

int LocalParallelWriter::write_rows(const LocalWriteMode mode, const common::ObTabletID &tablet_id,
                                  const LocalWriteSchema schema,
                                  const transaction::ObTxReadSnapshot &snapshot,
                                  const int64_t deadline_us,
                                  const common::ObIArray<share::schema::ObColDesc> &columns,
                                  const int64_t key_count,
                                  const blocksstable::ObDatumRow *rows, const int64_t count,
                                  const blocksstable::ObDatumRow *old_rows,
                                  const int64_t lock_deadline_us, int64_t *duplicate_row, int64_t *applied_rows,
                                  int64_t *affected_rows)
{
  if (!writer_) {
    return common::OB_STATE_NOT_MATCH;
  }
  return write_local_rows(mode, tablet_id, schema, snapshot, deadline_us, columns,
      key_count, rows, count, old_rows, lock_deadline_us, duplicate_row, applied_rows, affected_rows,
      [&](const auto &batch, auto target, int64_t *affected) {
        const int64_t wait_end = lock_deadline_us < 0 ? deadline_us : MIN(deadline_us, lock_deadline_us);
        const int64_t wait_us = mode == LocalWriteMode::LOCK
            ? MAX(0, wait_end - common::ObTimeUtility::current_time()) : -1;
        return batch.write_statement(**writer_, target, wait_us, affected);
      },
      [&](const auto &batch, auto target) { return batch.lock_statement_keys(**writer_, target); },
      [&](const auto &batch, auto probe, ::rust::Slice<const uint8_t> present) {
        return batch.insert_with_base(**writer_, probe, present);
      },
      [](auto code, const auto &, const auto &, auto) { return local_parallel_error(code); },
      [&](const auto &store, const auto &batch, auto target) {
        return batch.insert_in_row_store(store, **writer_, target);
      });
}

template <typename Tx>
int begin_engine_transaction(storage::ObLSService &service, const transaction::ObTxParam &param,
                             const bool explicit_start, const int64_t deadline_us, const uint32_t session_id,
                             std::unique_ptr<Tx> &tx)
{
  using namespace common;
  storage::TransactionEngineLease lease;
  int ret = service.lease_transaction_engine(lease, deadline_us);
  if (ret == OB_SUCCESS) {
    std::unique_ptr<Tx> local(new (std::nothrow) Tx(std::move(lease), explicit_start, session_id));
    if (!local) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_SUCCESS == (ret = local->begin(param))) {
      tx = std::move(local);
    }
  }
  return ret;
}

} // namespace

int take_local_dml_stats(std::vector<TabletDmlCounts> &stats)
{
  using namespace common;
  auto *service = share::server_service<storage::ObLSService>();
  storage::TransactionEngineLease lease;
  int ret = OB_SUCCESS;
  stats.clear();
  if (service == nullptr) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(service->lease_transaction_engine(lease, INT64_MAX))) {
  } else {
    const auto batch = lease.get()->take_dml_stats();
    if (OB_FAIL(local_transaction_error(batch.code))) {
    } else {
      for (const auto &stat : batch.counts) {
        if (ObTabletID(stat.tablet).is_user_tablet()) {
          stats.push_back({stat.tablet, stat.inserted, stat.updated, stat.deleted});
        }
      }
    }
  }
  return ret;
}

int restore_local_dml_stats(const std::vector<TabletDmlCounts> &stats)
{
  using namespace common;
  auto *service = share::server_service<storage::ObLSService>();
  storage::TransactionEngineLease lease;
  int ret = OB_SUCCESS;
  if (stats.empty()) {
  } else if (service == nullptr) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(service->lease_transaction_engine(lease, INT64_MAX))) {
  } else {
    std::vector<native_tx::TabletDmlCounts> pending;
    for (const auto &stat : stats) {
      if (stat.inserted_ > 0 || stat.updated_ > 0 || stat.deleted_ > 0) {
        pending.push_back({stat.tablet_id_, stat.inserted_, stat.updated_, stat.deleted_});
      }
    }
    ret = local_transaction_error(lease.get()->restore_dml_stats({pending.data(), pending.size()}));
  }
  return ret;
}

int collect_local_object_locks(common::ObIArray<transaction::tablelock::ObTableLockOp> &locks)
{
  using namespace common;
  using namespace transaction::tablelock;
  using Kind = native_tx::ObjectLockKind;
  using Mode = native_tx::ObjectLockMode;
  int ret = OB_SUCCESS;
  storage::TransactionEngineLease lease;
  auto *service = share::server_service<storage::ObLSService>();
  if (OB_ISNULL(service)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(service->lease_transaction_engine(lease, INT64_MAX))) {
  } else {
    const auto result = lease.get()->object_lock_activity();
    ret = local_transaction_error(result.code);
    for (size_t i = 0; OB_SUCC(ret) && i < result.locks.size(); ++i) {
      const auto &entry = result.locks[i];
      ObLockOBJType kind;
      ObTableLockMode mode;
      switch (entry.kind) {
        case Kind::Table: kind = ObLockOBJType::OBJ_TYPE_TABLE; break;
        case Kind::Tablet: kind = ObLockOBJType::OBJ_TYPE_TABLET; break;
        case Kind::OnlineDdlTable: kind = ObLockOBJType::OBJ_TYPE_ONLINE_DDL_TABLE; break;
        case Kind::OnlineDdlTablet: kind = ObLockOBJType::OBJ_TYPE_ONLINE_DDL_TABLET; break;
        case Kind::VectorRefresh: kind = ObLockOBJType::OBJ_TYPE_REFRESH_VECTOR_INDEX; break;
        case Kind::Named: kind = ObLockOBJType::OBJ_TYPE_MYSQL_LOCK_FUNC; break;
        case Kind::Dbms: kind = ObLockOBJType::OBJ_TYPE_DBMS_LOCK; break;
        default: return OB_ERR_UNEXPECTED;
      }
      switch (entry.mode) {
        case Mode::RowShare: mode = ROW_SHARE; break;
        case Mode::RowExclusive: mode = ROW_EXCLUSIVE; break;
        case Mode::Share: mode = SHARE; break;
        case Mode::ShareRowExclusive: mode = SHARE_ROW_EXCLUSIVE; break;
        case Mode::Exclusive: mode = EXCLUSIVE; break;
        default: return OB_ERR_UNEXPECTED;
      }
      ObLockID object;
      ObTableLockOwnerID owner;
      share::SCN version = share::SCN::min_scn();
      if (OB_FAIL(object.set(kind, entry.object_id))) {
      } else if (entry.durable && OB_FAIL(owner.convert_from_value(static_cast<ObLockOwnerType>(entry.owner_category),
                            static_cast<int64_t>(entry.owner_id)))) {
      } else if (entry.durable && OB_FAIL(version.convert_for_logservice(entry.version))) {
      } else {
        transaction::tablelock::ObTableLockOp lock(
            object, mode, owner, transaction::ObTransID(entry.transaction_id),
            entry.durable ? OUT_TRANS_LOCK : IN_TRANS_COMMON_LOCK, LOCK_OP_COMPLETE,
            transaction::ObTxSEQ::MIN_VAL(), entry.timestamp_us, -1);
        lock.commit_version_ = version;
        lock.commit_scn_ = version;
        ret = locks.push_back(lock);
      }
    }
  }
  return ret;
}

LocalRollbackResult rollback_local_transaction(std::unique_ptr<ILocalTransaction> &tx, const int64_t deadline_us)
{
  auto *service = share::server_service<storage::ObLSService>();
  if (tx == nullptr) {
    return {common::OB_SUCCESS, true};
  } else if (tx->is_read_only()) {
    auto read_only = std::move(tx);
    return {read_only->finish(true), true};
  } else if (service == nullptr) {
    return {common::OB_NOT_RUNNING, false};
  }
  return service->rollback_transaction(tx, deadline_us);
}

int begin_local_transaction(const transaction::ObTxParam &param, const bool explicit_start,
                            const int64_t deadline_us, const uint32_t session_id,
                            std::unique_ptr<ILocalTransaction> &tx)
{
  using namespace common;
  auto *service = share::server_service<storage::ObLSService>();
  if (service == nullptr) {
    return OB_NOT_INIT;
  }
  // A transaction admitted behind the write fence stays read-only across promotion.
  if (!share::server_is_write_enabled()) {
    using transaction::ObTxIsolationLevel;
    if (!param.is_valid()) {
      return OB_INVALID_ARGUMENT;
    } else if (param.isolation_ != ObTxIsolationLevel::RC && !transaction::is_RR_or_SERIAL_isolevel(param.isolation_)) {
      return OB_NOT_SUPPORTED;
    }
    std::optional<::rust::Box<native_tx::SnapshotHandle>> view;
    int ret = service->admit_transaction_read(view, deadline_us);
    if (OB_SUCC(ret)) {
      auto read = native_tx::begin_read_transaction(
          std::move(*view), transaction::is_RR_or_SERIAL_isolevel(param.isolation_), param.timeout_us_);
      if (OB_FAIL(local_transaction_error(read->status()))) {
      } else {
        tx.reset(new (std::nothrow) LocalReadTransaction(std::move(read), explicit_start));
        if (!tx) {
          ret = OB_ALLOCATE_MEMORY_FAILED;
        }
      }
    }
    return ret;
  }
  if (param.access_mode_ == transaction::ObTxAccessMode::RD_ONLY) {
    std::unique_ptr<LocalPrimaryReadTransaction> local;
    const int ret = begin_engine_transaction(*service, param, explicit_start, deadline_us, session_id, local);
    if (ret == OB_SUCCESS) {
      tx = std::move(local);
    }
    return ret;
  }
  std::unique_ptr<LocalTransaction> local;
  const int ret = begin_engine_transaction(*service, param, explicit_start, deadline_us, session_id, local);
  if (ret == OB_SUCCESS) {
    tx = std::move(local);
  }
  return ret;
}

int open_local_read(ILocalTransaction *tx, const int64_t deadline_us,
                    transaction::ObTxReadSnapshot &snapshot, LocalReadScope scope)
{
  using namespace common;
  if (tx != nullptr) {
    return tx->read_snapshot(snapshot, deadline_us, scope);
  }
  auto *service = share::server_service<storage::ObLSService>();
  if (service == nullptr) {
    return OB_NOT_INIT;
  }
  std::optional<::rust::Box<native_tx::SnapshotHandle>> view;
  const int ret = service->admit_transaction_read(view, deadline_us);
  return ret == OB_SUCCESS ? set_local_read_view(std::move(*view), snapshot) : ret;
}

int open_bounded_local_read(const int64_t deadline_us, const int64_t max_stale_us,
                            transaction::ObTxReadSnapshot &snapshot)
{
  auto *service = share::server_service<storage::ObLSService>();
  if (service == nullptr) {
    return common::OB_NOT_INIT;
  }
  std::optional<::rust::Box<native_tx::SnapshotHandle>> view;
  const int ret = service->admit_bounded_transaction_read(view, max_stale_us, deadline_us);
  return ret == common::OB_SUCCESS ? set_local_read_view(std::move(*view), snapshot) : ret;
}

int open_held_local_snapshot(const uint64_t id, const int64_t deadline_us,
                             transaction::ObTxReadSnapshot &snapshot)
{
  using namespace common;
  storage::TransactionEngineLease lease;
  int ret = OB_SUCCESS;
  auto *service = share::server_service<storage::ObLSService>();
  if (id == 0 || service == nullptr) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(service->lease_transaction_engine(lease, deadline_us))) {
  } else {
    ret = set_local_read_view(lease.get()->open_held_snapshot(id), snapshot);
  }
  return ret;
}

int open_retained_local_snapshot(const int64_t version, const int64_t deadline_us,
                                 transaction::ObTxReadSnapshot &snapshot)
{
  using namespace common;
  std::optional<::rust::Box<native_tx::SnapshotHandle>> admitted;
  auto *service = share::server_service<storage::ObLSService>();
  if (service == nullptr || version <= 0) {
    return OB_INVALID_ARGUMENT;
  }
  int ret = service->admit_transaction_read(admitted, deadline_us, true /* include_applied_wal */);
  if (OB_SUCC(ret)) {
    ret = set_local_read_view((*admitted)->committed_at(version), snapshot);
    if (OB_SNAPSHOT_NOT_YET_READABLE == ret) {
      LOG_USER_ERROR(OB_SNAPSHOT_NOT_YET_READABLE, version, (*admitted)->version());
    }
  }
  return ret;
}

int open_frozen_local_snapshot(const native_tx::FrozenTabletHandle &frozen,
                               const uint64_t version, transaction::ObTxReadSnapshot &snapshot)
{
  return set_local_read_view(frozen.committed_snapshot(version), snapshot);
}

int open_local_applied_snapshot(const SCN &minimum, const int64_t deadline_us,
                                transaction::ObTxReadSnapshot &snapshot)
{
  using namespace common;
  auto *service = share::server_service<storage::ObLSService>();
  if (!minimum.is_valid_and_not_min() || minimum.is_max()) {
    return OB_INVALID_ARGUMENT;
  } else if (service == nullptr) {
    return OB_NOT_INIT;
  }

  std::optional<::rust::Box<native_tx::SnapshotHandle>> view;
  storage::TransactionEngineLease lease;
  int ret = service->lease_transaction_engine(lease, deadline_us);
  if (ret == OB_EAGAIN) {
    ret = service->admit_transaction_read(view, deadline_us, true /* include_applied_wal */);
  } else if (OB_SUCC(ret)) {
    view.emplace(lease.get()->read_applied_wal());
    if (OB_SUCC(ret = local_transaction_error((*view)->status()))
        && (*view)->version() < minimum.get_val_for_tx()
        && OB_SUCC(ret = local_transaction_error(lease.get()->seal_freeze_boundary(minimum.get_val_for_tx())))) {
      while (OB_SUCC(ret) && (*view)->version() < minimum.get_val_for_tx()) {
        if (ObTimeUtility::current_time() >= deadline_us) {
          ret = OB_TIMEOUT;
        } else {
          view.emplace(lease.get()->read_applied_wal());
          ret = local_transaction_error((*view)->status());
          if (OB_SUCC(ret) && (*view)->version() < minimum.get_val_for_tx()) {
            ob_usleep(100);
          }
        }
      }
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(set_local_read_view(std::move(*view), snapshot))) {
    } else if (snapshot.version() < minimum) {
      snapshot.reset();
      ret = OB_SNAPSHOT_DISCARDED;
    }
  }
  return ret;
}

int local_current_scn(const int64_t deadline_us, SCN &version)
{
  using namespace common;
  int ret = OB_SUCCESS;
  auto *service = share::server_service<storage::ObLSService>();
  std::optional<::rust::Box<native_tx::SnapshotHandle>> snapshot;
  if (service == nullptr) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(service->admit_transaction_read(snapshot, deadline_us, true /* include_applied_wal */))) {
  } else if (OB_FAIL(local_transaction_error((*snapshot)->status()))) {
  } else {
    ret = version.convert_for_tx(static_cast<int64_t>((*snapshot)->version()));
  }
  return ret;
}

int seal_local_freeze_boundary(const uint64_t cutoff, const int64_t deadline_us)
{
  using namespace common;
  storage::TransactionEngineLease lease;
  int ret = OB_SUCCESS;
  auto *service = share::server_service<storage::ObLSService>();
  if (OB_ISNULL(service)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(service->lease_transaction_engine(lease, deadline_us))) {
  } else {
    ret = local_transaction_error(lease.get()->seal_freeze_boundary(cutoff));
  }
  return ret;
}

int advance_local_history_floor(const uint64_t floor, const int64_t deadline_us)
{
  auto *service = share::server_service<storage::ObLSService>();
  if (service == nullptr) {
    return common::OB_NOT_INIT;
  }
  storage::TransactionEngineLease lease;
  int ret = service->lease_transaction_engine(lease, deadline_us);
  if (ret == common::OB_SUCCESS) {
    ret = local_transaction_error(lease.get()->advance_history_floor(floor));
  }
  if (ret == common::OB_SUCCESS && common::ObTimeUtility::current_time() < deadline_us) {
    ret = STORAGE_META_SERVICE.compact_native_history(*lease.get());
  }
  return ret;
}

int iterate_local_observer_tx_stat(transaction::ObTxStatIterator &iter)
{
  int ret = common::OB_SUCCESS;
  storage::TransactionEngineLease lease;
  auto *service = share::server_service<storage::ObLSService>();
  if (OB_ISNULL(service)) {
    ret = common::OB_NOT_INIT;
  } else if (OB_FAIL(service->lease_transaction_engine(lease, INT64_MAX))) {
  } else {
    const auto activity = lease.get()->active_transactions();
    ret = local_transaction_error(activity.code);
    for (size_t i = 0; OB_SUCC(ret) && i < activity.transactions.size(); ++i) {
      const auto &entry = activity.transactions[i];
      transaction::ObTxStat stat;
      stat.tx_id_ = transaction::ObTransID(static_cast<int64_t>(entry.id));
      stat.session_id_ = entry.client_id;
      stat.has_write_state_ = entry.has_writes;
      stat.explicit_start_ = entry.explicit_start;
      stat.read_only_ = entry.read_only;
      stat.has_read_version_ = entry.has_read_version;
      stat.read_version_ = entry.read_version;
      stat.last_op_sn_ = static_cast<int64_t>(entry.sequence);
      ret = iter.push(stat);
    }
  }
  return ret;
}

} // namespace data_plane

namespace transaction::transaction_rs
{
void before_wal_mark_applied()
{
  DEBUG_SYNC(BEFORE_RUST_WAL_MARK_APPLIED);
}
} // namespace transaction::transaction_rs
} // namespace oceanbase
