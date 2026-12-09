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

#ifndef OCEANBASE_DATA_PLANE_API_TRANSACTION_OB_TX_CONTROL_H_
#define OCEANBASE_DATA_PLANE_API_TRANSACTION_OB_TX_CONTROL_H_

#include <functional>
#include <memory>
#include <optional>
#include <stdint.h>
#include <string>
#include <string_view>
#include <vector>
#include "data_plane/access/ob_dml_table_plan.h"
#include "data_plane/transaction/ob_tx_options.h"
#include "data_plane/transaction/ob_tx_seq.h"
#include "lib/container/ob_iarray.h"

namespace oceanbase
{
namespace common
{
class ObAddr;
class ObObjMeta;
class ObTabletID;
class ObString;
}
namespace share
{
class SCN;
}
namespace share::schema
{
struct ObColDesc;
}
namespace blocksstable
{
struct ObDatumRow;
}
namespace storage
{
class TabletPhysicalRead;
}
namespace transaction
{
class ObTxReadSnapshot;
enum class ObTxDataSourceType : int64_t;
namespace tablelock
{
enum class ObLockOBJType : char;
struct ObLockID;
struct ObLockRequest;
struct ObTableLockOp;
}
}
namespace data_plane
{

struct LocalScanBound
{
  std::optional<std::string_view> key;
  bool inclusive = false;
};

struct LocalPointChange
{
  bool found = false;
  bool deleted = false;
  bool own_write = false;
  uint64_t version = 0;
  std::vector<uint8_t> value;
  bool is_delta = false;
  uint64_t base_version = 0;
  uint64_t base_sequence = 0;
};

struct LocalScanChange
{
  std::string_view key;
  std::string_view value;
  bool deleted = false;
  bool own_write = false;
  uint64_t version = 0;
  bool is_delta = false;
  uint64_t base_version = 0;
  uint64_t base_sequence = 0;
};

class ILocalScanPage
{
public:
  virtual ~ILocalScanPage() = default;
  virtual size_t size() const = 0;
  virtual LocalScanChange get(size_t index) const = 0;
};

class ILocalScanCursor
{
public:
  virtual ~ILocalScanCursor() = default;
  virtual int next_page(size_t limit, std::unique_ptr<ILocalScanPage> &page) = 0;
};

struct LocalPointKey
{
  size_t offset;
  size_t length;
};

struct LocalTabletCoverage
{
  uint64_t from_exclusive = 0;
  uint64_t through = 0;
  uint64_t replay_lsn = 0;
};

struct BoundedRowCount
{
  size_t rows = 0;
  bool complete = false;
};

enum class LocalScanScope { ALL, BASE, INCREMENTAL };

class ILocalRowSource
{
public:
  virtual ~ILocalRowSource() = default;
  virtual int read_point_changes(std::string_view bytes, const std::vector<LocalPointKey> &keys,
                                 std::vector<LocalPointChange> &changes) const = 0;
  virtual int scan_changes(LocalScanBound lower, LocalScanBound upper, bool reverse, size_t limit,
                           LocalScanScope scope, std::unique_ptr<ILocalScanPage> &page) const = 0;
  virtual int count_rows(size_t, size_t &) const { return common::OB_NOT_SUPPORTED; }
  virtual int count_range_rows(LocalScanBound, LocalScanBound, size_t, BoundedRowCount &) const
  { return common::OB_NOT_SUPPORTED; }
  virtual int open_block_sample(LocalScanBound, LocalScanBound, double, uint64_t, bool, LocalScanScope,
                                std::unique_ptr<ILocalScanCursor> &) const
  { return common::OB_NOT_SUPPORTED; }
};

class ILocalPhysicalRead : public ILocalRowSource
{
public:
  // Zero means invisible. INT64_MAX denotes a visible write of this transaction.
  virtual int resolve_pending_row(uint64_t id, uint64_t sequence, int64_t &visible_version) const = 0;
  virtual int check_no_resident_rows() const = 0;
  virtual int check_physical_scan(LocalScanBound lower = {}, LocalScanBound upper = {}) const = 0;
  virtual int count_uncovered_rows(LocalScanBound lower, LocalScanBound upper,
                                   size_t version_budget, BoundedRowCount &count) const = 0;
  virtual int estimate_resident_rows(size_t version_budget, std::optional<size_t> &rows) const = 0;
  virtual int count_uncovered_row_delta(size_t version_budget, int64_t &delta) const = 0;
};

class ILocalReadView
{
public:
  virtual ~ILocalReadView() = default;

private:
  friend class storage::TabletPhysicalRead;
  virtual int pin_native_rows(uint64_t tablet_id, std::shared_ptr<const ILocalRowSource> &read) const = 0;
  virtual int pin_physical(uint64_t tablet_id, const LocalTabletCoverage &coverage, bool allow_physical_only,
                           const common::ObIArray<share::schema::ObColDesc> *projection,
                           std::shared_ptr<const ILocalPhysicalRead> &read) const = 0;
};

enum class LocalWriteMode { INSERT, UPDATE, DELETE, LOCK };

struct LocalWriteSchema
{
  int64_t version;
  // Physical secondary indexes require inline LOB keys.
  int64_t index_lob_inrow_threshold;
  ObDmlTableView dml_table;
  const common::ObIArray<uint64_t> *updated_column_ids = nullptr;
  // Only ordinary data-table UPDATEs may request a sparse native patch. The
  // row encoder still falls back to FULL when the before projection is not
  // serializable.
  bool allow_update_patch = false;
  // A successful base insert established absence of this nonunique local index key.
  bool base_row_inserted = false;
  // Synchronous backfill into a new index staged by the current DDL transaction.
  bool creating_index = false;

  template <typename Schema>
  static LocalWriteSchema from(const Schema &schema)
  {
    return {schema.get_schema_version(), schema.is_storage_index_table() ? schema.get_lob_inrow_threshold() : -1, {}, nullptr, false};
  }

  static LocalWriteSchema from(ObDmlTableView table)
  {
    return {table.get_schema_version(),
            table.is_storage_index_table() ? table.get_lob_inrow_threshold() : -1,
            table, nullptr, false};
  }
};

class ILocalStatementWriter
{
public:
  virtual ~ILocalStatementWriter() = default;
  // Lock requests can supply an absolute wait deadline. Zero tries once.
  // A negative value uses the statement deadline.
  // On a duplicate INSERT, duplicate_row receives the zero-based input row.
  // applied_rows receives the prefix applied in complete WAL records.
  // On DELETE, affected_rows receives the number of selected keys not already deleted.
  virtual int write_rows(LocalWriteMode mode, const common::ObTabletID &tablet_id, LocalWriteSchema schema,
                          const transaction::ObTxReadSnapshot &snapshot, int64_t deadline_us,
                          const common::ObIArray<share::schema::ObColDesc> &columns,
                          int64_t key_count, const blocksstable::ObDatumRow *rows, int64_t count,
                          const blocksstable::ObDatumRow *old_rows = nullptr,
                          int64_t lock_deadline_us = -1,
                          int64_t *duplicate_row = nullptr,
                          int64_t *applied_rows = nullptr,
                          int64_t *affected_rows = nullptr) = 0;
  virtual int check_locking_read(const common::ObTabletID &, LocalScanBound, LocalScanBound, int64_t)
  {
    return common::OB_NOT_SUPPORTED;
  }
  virtual int refresh_statement_read(transaction::ObTxReadSnapshot &snapshot) = 0;
  virtual int renew_read_committed_snapshot(transaction::ObTxReadSnapshot &)
  {
    return common::OB_NOT_SUPPORTED;
  }
  virtual int begin_statement_savepoint() = 0;
  virtual int finish_statement_savepoint(bool rollback) = 0;
};

class ILocalParallelWriter : public ILocalStatementWriter
{
public:
  virtual void finish(bool success) = 0;
};

enum class LocalLaunchKind { READ, WRITE, PARTITION_WRITE };

class ILocalParallelLaunch
{
public:
  virtual ~ILocalParallelLaunch() = default;
  // Read launches succeed without opening a writer.
  virtual int open_task_writer(std::unique_ptr<ILocalParallelWriter> &writer) = 0;
  virtual void finish(bool success) = 0;
};

// The session owns its native transaction from admission to completion.
enum class LocalReadScope { TRANSACTION, CURRENT_STATEMENT };
enum class LocalWriteStatementScope { ROOT, NESTED };

class ILocalWritableTransaction;

class ILocalTransaction
{
public:
  virtual ~ILocalTransaction() = default;
  virtual ILocalWritableTransaction *writable() { return nullptr; }
  virtual int update_idle_isolation(transaction::ObTxIsolationLevel isolation) = 0;
  virtual int read_snapshot(transaction::ObTxReadSnapshot &snapshot, int64_t deadline_us,
                            LocalReadScope scope) = 0;
  virtual bool is_explicit() const = 0;
  virtual int64_t id() const = 0;
  virtual const char *state_name() const = 0;
  virtual bool is_read_only() const = 0;
  virtual int finish(bool rollback) = 0;
  virtual int abort() = 0;
  virtual int savepoint(const common::ObString &name, bool replace = true) = 0;
  virtual int has_pending_changes(const common::ObString &since, bool &has_changes) const = 0;
  virtual int rollback_to(const common::ObString &name) = 0;
  virtual int release_savepoint(const common::ObString &name) = 0;
};

struct LocalCommitResult
{
  int status;
  bool accepted;
};

class ILocalWritableTransaction : public ILocalTransaction
{
public:
  ILocalWritableTransaction *writable() final { return this; }
  bool is_read_only() const final { return false; }
  virtual LocalCommitResult submit_row_commit(std::function<void(int)> completed) = 0;

  virtual int enable_parallel() = 0;
  virtual bool has_parallel_statement() const = 0;
  virtual int register_parallel_launch(LocalLaunchKind, std::shared_ptr<ILocalParallelLaunch> &) = 0;
  virtual int begin_savepoint_scope() = 0;
  virtual int end_savepoint_scope() = 0;
  virtual int register_suspended_parent(int64_t parent_id) = 0;
  // The returned writer belongs to the admitted statement, through its close.
  virtual int begin_write_statement(transaction::ObTxReadSnapshot &snapshot,
                                    ILocalStatementWriter *&writer, int64_t lock_timeout_us = -1,
                                    LocalWriteStatementScope scope = LocalWriteStatementScope::ROOT) = 0;
  virtual int finish_write_statement(bool rollback, bool will_retry = false,
                                     LocalWriteStatementScope scope = LocalWriteStatementScope::ROOT) = 0;
  virtual int refresh_retry_snapshot() = 0;
  virtual int reserve_tablet_writes(const common::ObIArray<common::ObTabletID> &tablets) = 0;
  virtual int stage_write_schema(const common::ObIArray<common::ObTabletID> &tablets,
                                 int64_t version) = 0;
  virtual int stage_write_reservation(uint64_t owner, const common::ObIArray<common::ObTabletID> &tablets) = 0;
  virtual int stage_snapshot_hold(uint64_t id, bool retain) = 0;
  virtual int lock_schema(transaction::tablelock::ObLockOBJType resource, uint64_t object_id,
                          bool exclusive, int64_t timeout_us) = 0;
  virtual int lock_objects(const common::ObIArray<transaction::tablelock::ObLockID> &objects,
                           const transaction::tablelock::ObLockRequest &request, uint64_t intent_table) = 0;
  virtual int stage_ddl_effect(transaction::ObTxDataSourceType type, const char *buf, int64_t len) = 0;
};

struct TabletDmlCounts
{
  uint64_t tablet_id_;
  uint64_t inserted_;
  uint64_t updated_;
  uint64_t deleted_;
};

int take_local_dml_stats(std::vector<TabletDmlCounts> &stats);
int restore_local_dml_stats(const std::vector<TabletDmlCounts> &stats);

int collect_local_object_locks(common::ObIArray<transaction::tablelock::ObTableLockOp> &locks);
bool supports_local_transaction_key_type(const common::ObObjMeta &meta);

int begin_local_transaction(const transaction::ObTxParam &param, bool explicit_start,
                            int64_t deadline_us, uint32_t session_id,
                            std::unique_ptr<ILocalTransaction> &tx);
struct LocalRollbackResult
{
  int status;
  bool accepted;
};

// On rejection the caller keeps the transaction and can retry. Once
// accepted, a wait timeout leaves completion with the transaction service.
LocalRollbackResult rollback_local_transaction(std::unique_ptr<ILocalTransaction> &tx, int64_t deadline_us);


// Opens a standalone read view or reads from the existing transaction at the
// requested scope.
int open_local_read(ILocalTransaction *tx, int64_t deadline_us,
                    transaction::ObTxReadSnapshot &snapshot,
                    LocalReadScope scope = LocalReadScope::TRANSACTION);

int open_bounded_local_read(int64_t deadline_us, int64_t max_stale_us,
                            transaction::ObTxReadSnapshot &snapshot);
int open_held_local_snapshot(uint64_t id, int64_t deadline_us, transaction::ObTxReadSnapshot &snapshot);
int open_retained_local_snapshot(int64_t version, int64_t deadline_us,
                                 transaction::ObTxReadSnapshot &snapshot);
// Pins the actual applied WAL snapshot at or above minimum.
int open_local_applied_snapshot(const share::SCN &minimum, int64_t deadline_us,
                                transaction::ObTxReadSnapshot &snapshot);
int local_current_scn(int64_t deadline_us, share::SCN &version);
int seal_local_freeze_boundary(uint64_t cutoff, int64_t deadline_us);
int advance_local_history_floor(uint64_t floor, int64_t deadline_us);

} // namespace data_plane
} // namespace oceanbase

#endif // OCEANBASE_DATA_PLANE_API_TRANSACTION_OB_TX_CONTROL_H_
