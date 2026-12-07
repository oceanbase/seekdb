// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#pragma once

#include <cstddef>
#include <cstdint>
#include <functional>
#include <memory>
#include <optional>
#include <utility>
#include "rust/cxx.h"

namespace oceanbase::transaction
{
class ObTxDesc;
class ObTxReadSnapshot;
}

namespace oceanbase::share {
class ObCSFetcher;
class ObSchemaStatusProxy;
}
namespace oceanbase::share::schema
{
class ObMultiVersionSchemaService;
class ObServerSchemaService;
class ObTableSchema;
}
namespace oceanbase::common { template<typename T> class ObIArray; }

namespace oceanbase::table_access
{

struct SchemaStatusValues;
struct StoredSchemaStatus;
struct CatalogIncrementalState;

// Available only during the synchronous callback while the persistence lock
// is held. Cache readers can still take the independent cache lock.
class SchemaStatusStorage
{
public:
  static int32_t with_lock(rust::Fn<int32_t(SchemaStatusStorage &)> work) noexcept;
  int32_t read(StoredSchemaStatus &row) const noexcept;
  int32_t write(const SchemaStatusValues &status) noexcept;
  SchemaStatusValues current() const noexcept;
  void publish(const SchemaStatusValues &status) noexcept;

private:
  explicit SchemaStatusStorage(share::ObSchemaStatusProxy &cache) noexcept : cache_(cache) {}
  share::ObSchemaStatusProxy &cache_;
};

int32_t with_schema_status_storage(rust::Fn<int32_t(SchemaStatusStorage &)> work) noexcept;

// Borrows the physical schema cache and optional bootstrap definitions while
// its caller holds the schema refresh mutex.
class CatalogRefreshStorage
{
public:
  bool needs_full_rebuild() const noexcept;
  int32_t read_target_version(int64_t &version) const noexcept;
  int64_t refreshed_version() const noexcept;
  int32_t apply_full() noexcept;
  int32_t begin_incremental(CatalogIncrementalState &state) const noexcept;
  int32_t check_refresh_running() const noexcept;
  int64_t refresh_clock_micros() const noexcept;
  int32_t read_catalog_versions(int64_t &core, int64_t &system) const noexcept;
  int32_t read_core_version(int64_t &core) const noexcept;
  int32_t read_system_changes(int64_t from, int64_t through, bool &changed) const noexcept;
  int32_t apply_core_version(int64_t version) noexcept;
  int32_t apply_system_version(int64_t version) noexcept;
  int32_t apply_catalog_delta(int64_t from, int64_t through) noexcept;
  int32_t read_cache_version(int64_t &version) const noexcept;
  void restore_cache_version(int64_t version) noexcept;
  void record_incremental_success(int64_t started_at) noexcept;
  int32_t publish_version(int64_t version) noexcept;

private:
  friend class share::schema::ObMultiVersionSchemaService;
  int32_t check_cache() const noexcept;
  CatalogRefreshStorage(share::schema::ObMultiVersionSchemaService &schema,
      common::ObIArray<share::schema::ObTableSchema> *definitions) noexcept
      : schema_(schema), definitions_(definitions) {}
  share::schema::ObMultiVersionSchemaService &schema_;
  common::ObIArray<share::schema::ObTableSchema> *definitions_;
};

enum class JournalReplayKind : uint8_t;
enum class TableKeyMutation : uint8_t;
struct TableReplayKey;

// Borrows one fetched DDL window and the engine keys for its schema cache.
class JournalReplayStorage
{
public:
  size_t len() const noexcept;
  int64_t operation_code(size_t index) const noexcept;
  int32_t prepare_keys() noexcept;
  int32_t collect_key(size_t index, JournalReplayKind kind, bool reverse) noexcept;
  int32_t collect_non_system_tables() noexcept;
  TableReplayKey replay_table_key(size_t index) const noexcept;
  int32_t cached_table_exists(uint64_t table_id, bool &exists) const noexcept;
  int32_t mutate_table_key(const TableReplayKey &key, TableKeyMutation action, bool replace) noexcept;

private:
  friend class share::schema::ObServerSchemaService;
  struct State;
  explicit JournalReplayStorage(State &state) noexcept : state_(state) {}
  State &state_;
};

// Holds the engine-owned staging objects for a single cache update.
class CatalogDeltaStorage
{
public:
  bool available() const noexcept;
  int32_t load_runtime_variables() noexcept;
  int32_t fetch_definitions() noexcept;
  int32_t apply_definitions() noexcept;
  int32_t apply_full_table_definitions() noexcept;
  int32_t verify_cache() noexcept;

private:
  friend class share::schema::ObServerSchemaService;
  struct State;
  explicit CatalogDeltaStorage(State &state) noexcept : state_(state) {}
  State &state_;
};

struct PartitionOwner;

// Supplies the layout data already owned by the engine during bootstrap.
class PreloadedCatalog
{
public:
  using Lookup = bool (*)(void *, uint64_t, PartitionOwner &, bool &) noexcept;

  PreloadedCatalog(void *context, Lookup lookup) noexcept : context_(context), lookup_(lookup) {}
  bool table_layout(uint64_t id, PartitionOwner &partition, bool &partitioned) const noexcept
  {
    return lookup_(context_, id, partition, partitioned);
  }

private:
  void *context_;
  Lookup lookup_;
};

int32_t prepare_next_transaction_id(bool &ready) noexcept;
enum class VectorIndexFamily : uint8_t;
int32_t decode_vector_storage_mode(VectorIndexFamily family, rust::Slice<const uint8_t> parameters,
    bool &asynchronous) noexcept;
struct ChangeStreamCatalogState;

class ChangeStreamCatalog
{
public:
  int32_t runtime_version(int64_t &version) const noexcept;
  int32_t current_state(ChangeStreamCatalogState &state) const noexcept;
  void publish_error(int32_t status) noexcept;
  int32_t drain_idle(int64_t version) noexcept;
  void activate(int64_t version) noexcept;
  void publish_active(int64_t version) noexcept;

private:
  friend class share::ObCSFetcher;
  explicit ChangeStreamCatalog(share::ObCSFetcher &fetcher) noexcept : fetcher_(fetcher) {}
  share::ObCSFetcher &fetcher_;
};

struct CoreHistoryCell;
int32_t write_core_history_cells(rust::Slice<const CoreHistoryCell> cells, int64_t rows_per_statement) noexcept;
struct CatalogRowBatch;
struct CatalogLayout;
struct WriteProjection;
struct ColumnName;
struct WriteField;
struct ObjectLockOwner;
struct ObjectLockKey;
struct ReadKey;
struct PhysicalIndexCell;
struct RowVisitor;
struct WriteTransaction;
using TransactionSlot = std::optional<rust::Box<WriteTransaction>>;
int32_t install_transaction(TransactionSlot &slot, rust::Box<WriteTransaction> owner) noexcept;
uint64_t first_mapped_tablet_id() noexcept;

// Supplies keys from the pinned ordered node for a single synchronous seek.
// A returned slice may refer to decoder scratch until the next probe.
class IndexProbe
{
public:
  using Reader = int32_t (*)(void *, int64_t, int64_t, PhysicalIndexCell &) noexcept;

  IndexProbe(void *context, Reader reader) noexcept : context_(context), reader_(reader) {}
  int32_t read_index_cell(int64_t position, int64_t slot, PhysicalIndexCell &out) const noexcept
  {
    return reader_(context_, position, slot, out);
  }

private:
  void *context_;
  Reader reader_;
};

class EngineCell
{
public:
  ~EngineCell();
  bool present() const noexcept;
  bool value_is_null() const noexcept;
  rust::Slice<const uint8_t> value_bytes() const noexcept;
  int32_t lock_for_update() noexcept;
  int32_t replace_bytes(rust::Slice<const uint8_t> value) noexcept;

private:
  friend class EngineStatement;
  struct State;
  explicit EngineCell(std::unique_ptr<State> state);
  std::unique_ptr<State> state_;
};

class EngineStatement
{
public:
  enum class Snapshot { Fixed, ReadCommitted };
  EngineStatement(transaction::ObTxDesc &tx, transaction::ObTxReadSnapshot &snapshot,
      int64_t deadline, bool &touched_storage, Snapshot scope = Snapshot::Fixed)
      : tx_(tx), snapshot_(snapshot), deadline_(deadline), touched_storage_(touched_storage), scope_(scope) {}
  transaction::ObTxDesc &descriptor() const noexcept { return tx_; }
  const transaction::ObTxReadSnapshot &snapshot() const noexcept { return snapshot_; }
  int64_t deadline_micros() const noexcept { return deadline_; }
  void mark_storage_written() noexcept { touched_storage_ = true; }
  int32_t create_savepoint(int64_t &savepoint) noexcept;
  int32_t rollback_to_savepoint(int64_t savepoint) noexcept;
  int32_t renew_snapshot_for_retry(bool &renewed) noexcept;
  int32_t register_catalog_change() noexcept;
  int32_t insert_catalog_rows(const CatalogRowBatch &batch, rust::Slice<const WriteProjection> targets) noexcept;
  int32_t insert_catalog_fields(rust::Slice<const CatalogLayout> layouts,
      rust::Slice<const WriteField> fields) noexcept;
  int32_t insert_tuple(uint64_t table, int64_t version, rust::Slice<const WriteField> fields) noexcept;
  int32_t delete_tuple(uint64_t table, int64_t version, rust::Slice<const WriteField> fields) noexcept;
  int32_t update_tuple(uint64_t table, int64_t version, rust::Slice<const WriteField> before,
      rust::Slice<const WriteField> after, rust::Slice<const ColumnName> changed) noexcept;
  int32_t lock_integer_keys(uint64_t table_id, int64_t schema_version, size_t width, rust::Slice<const int64_t> keys) noexcept;
  int32_t lock_runtime_ddl(int64_t timeout_us) noexcept;
  int32_t unlock_catalog_object(const ObjectLockOwner &owner, const ObjectLockKey &key) noexcept;
  std::unique_ptr<EngineCell> lock_unique_cell(rust::Str table, rust::Str column, int32_t &code) noexcept;

  std::unique_ptr<EngineCell> find_cell(
      rust::Str table, int64_t row_id, rust::Str column, int32_t &code) noexcept;
  std::unique_ptr<EngineCell> lock_cell(rust::Str table, int64_t row_id, rust::Str column, int32_t &code) noexcept;

private:
  enum class TupleWrite { Insert, Delete };
  int32_t write_tuple(uint64_t table, int64_t version, rust::Slice<const WriteField> fields, TupleWrite operation) noexcept;
  enum class Lookup { Find, Lock, LockUnique };
  std::unique_ptr<EngineCell> open_cell(rust::Str table, int64_t row_id, rust::Str column, Lookup lookup, int32_t &code) noexcept;
  transaction::ObTxDesc &tx_;
  transaction::ObTxReadSnapshot &snapshot_;
  int64_t deadline_;
  bool &touched_storage_;
  Snapshot scope_;
};

int32_t visit_rows(const EngineStatement &statement, uint64_t table_id,
    rust::Slice<const ColumnName> fields, const ReadKey &key, RowVisitor &visitor) noexcept;

class EngineTransaction
{
public:
  ~EngineTransaction();
  EngineStatement &statement() noexcept;
  int32_t refresh_statement() noexcept;
  int32_t start_savepoint_statement() noexcept;
  int32_t finish_savepoint_statement(bool succeeded) noexcept;
  transaction::ObTxDesc *descriptor() const noexcept;
  int32_t finish(bool commit) noexcept;

private:
  friend std::unique_ptr<EngineTransaction> begin_transaction(bool read_only, int64_t deadline, int32_t &code) noexcept;
  friend std::unique_ptr<EngineTransaction> begin_connected_transaction(
      uint32_t connection_id, int64_t timeout_us, int32_t &code) noexcept;
  struct State;
  explicit EngineTransaction(std::unique_ptr<State> state);
  std::unique_ptr<State> state_;
};

std::unique_ptr<EngineTransaction> begin_transaction(bool read_only, int64_t deadline, int32_t &code) noexcept;
std::unique_ptr<EngineTransaction> begin_connected_transaction(
    uint32_t connection_id, int64_t timeout_us, int32_t &code) noexcept;

int32_t read_freeze_bounds(uint64_t &latest_frozen, uint64_t &latest_pin) noexcept;
int32_t read_freeze_schema_version(uint64_t scn, int64_t &version) noexcept;

class TimestampSource
{
public:
  explicit TimestampSource(std::function<int(uint64_t &)> next) : next_(std::move(next)) {}
  int32_t next_timestamp(uint64_t &value) noexcept { return next_(value); }

private:
  std::function<int(uint64_t &)> next_;
};
} // namespace oceanbase::table_access
