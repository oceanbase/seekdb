/*
 * Copyright (c) 2026 OceanBase.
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

#include <charconv>
#include <cstdlib>
#include <limits>
#include <new>
#include <optional>
#include <vector>
#include <algorithm>
#include "common/number/ob_number_v2.h"
#include "lib/string/ob_sql_string.h"
#include "share/ob_core_table_cells.h"
#include "share/ob_core_table_row.h"
#include "share/ob_freeze_info_proxy.h"
#include "share/ob_snapshot_table_proxy.h"
#include "data_plane/access/ob_dml_table_plan.h"
#include "data_plane/memtable/ob_write_flag.h"
#include "data_plane/access/ob_table_param.h"
#include "data_plane/access/ob_table_scan_access.h"
#include "data_plane/access/ob_table_scan_param.h"
#include "data_plane/access/ob_tablet_scan.h"
#include "data_plane/blocksstable/ob_datum_row.h"
#include "data_plane/blocksstable/ob_datum_row_iterator.h"
#include "data_plane/ob_i_dml_service.h"
#include "data_plane/ob_i_write_context_service.h"
#include "data_plane/transaction/ob_i_transaction_service.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "data_plane/transaction/ob_tx_desc_access.h"
#include "data_plane/transaction/ob_tx_read_snapshot.h"
#include "rust/config.h"
#include "rust/table_access.h"
#include "rust/transactions.h"
#include "storage/tx/ob_id_service.h"
#include "storage/tx/ob_trans_service.h"
#include "share/inner_table/ob_inner_table_schema.h"
#include "share/inner_table/ob_load_inner_table_schema.h"
#include "share/ob_i_lob_read_service.h"
#include "share/ob_lob_access_utils.h"
#include "share/ob_share_util.h"
#include "share/ob_schema_version_info.h"
#include "share/rc/ob_server_runtime.h"
#include "share/schema/ob_column_schema.h"
#include "share/schema/ob_table_schema.h"

namespace oceanbase::table_access
{
// A synchronous view of one loader request. The published schemas and source
// fields outlive the Rust transaction callback and all physical writes.
struct CatalogRowBatch
{
  const common::ObIArray<share::schema::ObTableSchema> &catalog;
  const share::schema::ObTableSchema &schema;
  const common::ObArrayWrap<share::BootstrapCatalogRow> &rows;
  const common::ObIArray<int64_t> &selection;
  int64_t rows_per_statement;
  const WriteField *supplemental = nullptr;
};
}

namespace oceanbase::share
{
using namespace common;
using namespace blocksstable;
using namespace data_plane;
using namespace schema;
using namespace storage;

namespace
{
// A synchronous borrow of one engine statement. Its owner manages the
// transaction, snapshot and statement savepoint.
struct CoreTableStatement
{
  transaction::ObTxDesc &tx;
  const transaction::ObTxReadSnapshot &snapshot;
  int64_t deadline;
};

class CoreTableRowWriter
{
public:
  CoreTableRowWriter(CoreTableStatement statement, const share::schema::ObTableSchema &schema,
      const common::ObIArray<uint64_t> &columns, common::ObIAllocator &arena, bool updating = false);
  int prepare(int64_t runtime_schema_version);
  int insert(blocksstable::ObDatumRow &row);
  int erase(blocksstable::ObDatumRow &row);
  int update(blocksstable::ObDatumRow &before, blocksstable::ObDatumRow &after,
      const common::ObIArray<uint64_t> &updated_columns);
  int put(blocksstable::ObDatumRow &row);
  int lock(blocksstable::ObDatumRow &key);

private:
  const CoreTableStatement statement_;
  const share::schema::ObTableSchema &schema_;
  const common::ObIArray<uint64_t> &columns_;
  common::ObIAllocator &arena_;
  ObIDmlService *dml_;
  ObDmlTablePlan plan_;
  ObWriteContext context_;
  concurrent_control::ObWriteFlag flags_;
  ObDmlExecution execution_;
};

CoreTableRowWriter::CoreTableRowWriter(CoreTableStatement statement,
    const share::schema::ObTableSchema &schema, const ObIArray<uint64_t> &columns, ObIAllocator &arena, bool updating)
    : statement_(statement), schema_(schema), columns_(columns), arena_(arena), dml_(nullptr), plan_(arena, updating)
{}

int CoreTableRowWriter::prepare(int64_t runtime_schema_version)
{
  int ret = OB_SUCCESS;
  auto *dml = share::server_service<ObIDmlService>();
  auto *writer = share::server_service<ObIWriteContextService>();
  ObDmlWriteSpec spec;
  spec.timeout_ = statement_.deadline;
  spec.schema_version_ = schema_.get_schema_version();
  if (dml_ != nullptr) {
    ret = OB_INIT_TWICE;
  } else if (dml == nullptr || writer == nullptr) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(plan_.build(&schema_, runtime_schema_version, columns_))) {
  } else if (OB_FAIL(writer->acquire_write_context(statement_.deadline, statement_.tx,
      statement_.snapshot, 0, flags_, context_))) {
  } else if (OB_FAIL(dml->prepare_execution(spec, plan_, statement_.snapshot, arena_, context_, flags_, execution_))) {
  } else {
    dml_ = dml;
  }
  return ret;
}

int single_row_result(int ret, int64_t affected)
{
  return ret == OB_SUCCESS && affected != 1 ? OB_ERR_UNEXPECTED : ret;
}

int CoreTableRowWriter::insert(ObDatumRow &row)
{
  if (dml_ == nullptr) {
    return OB_NOT_INIT;
  }
  row.row_flag_.set_flag(ObDmlFlag::DF_INSERT);
  ObSingleDatumRowIteratorWrapper rows(&row);
  int64_t affected = 0;
  const int ret = dml_->insert_rows(schema_.get_tablet_id(), statement_.tx, execution_, columns_, &rows, affected);
  return single_row_result(ret, affected);
}

int CoreTableRowWriter::erase(ObDatumRow &row)
{
  if (dml_ == nullptr) {
    return OB_NOT_INIT;
  }
  row.row_flag_.set_flag(ObDmlFlag::DF_DELETE);
  ObSingleDatumRowIteratorWrapper rows(&row);
  int64_t affected = 0;
  return dml_->delete_rows(schema_.get_tablet_id(), statement_.tx, execution_, columns_, &rows, affected);
}

int CoreTableRowWriter::put(ObDatumRow &row)
{
  if (dml_ == nullptr) {
    return OB_NOT_INIT;
  }
  row.row_flag_.set_flag(ObDmlFlag::DF_UPDATE);
  ObSingleDatumRowIteratorWrapper rows(&row);
  int64_t affected = 0;
  const int ret = dml_->put_rows(schema_.get_tablet_id(), statement_.tx, execution_, columns_, &rows, affected);
  return single_row_result(ret, affected);
}

int CoreTableRowWriter::update(ObDatumRow &before, ObDatumRow &after, const ObIArray<uint64_t> &updated_columns)
{
  if (dml_ == nullptr) {
    return OB_NOT_INIT;
  }
  after.row_flag_.set_flag(ObDmlFlag::DF_UPDATE);
  DatumRowUpdatePair rows(before, after);
  int64_t affected = 0;
  const int ret = dml_->update_rows(
      schema_.get_tablet_id(), statement_.tx, execution_, columns_, updated_columns, &rows, affected);
  return single_row_result(ret, affected);
}

int CoreTableRowWriter::lock(ObDatumRow &key)
{
  if (dml_ == nullptr) {
    return OB_NOT_INIT;
  }
  key.row_flag_.set_flag(ObDmlFlag::DF_LOCK);
  ObSingleDatumRowIteratorWrapper keys(&key);
  int64_t affected = 0;
  const int ret = dml_->lock_rows(schema_.get_tablet_id(), statement_.tx, execution_,
      statement_.deadline, ObRowLockMode::WRITE, &keys, affected);
  return single_row_result(ret, affected);
}

enum Field { TABLE_NAME, ROW_ID, COLUMN_NAME, CELL_VALUE, CREATED, MODIFIED, FIELD_COUNT };

struct StoredCoreCell
{
  int64_t value = 0;
  int64_t created = 0;
  bool present = false;
  bool null_created = false;
  bool null_value = false;
};

class PhysicalCoreTransaction
{
public:
  PhysicalCoreTransaction() = default;
  PhysicalCoreTransaction(const PhysicalCoreTransaction &) = delete;
  ~PhysicalCoreTransaction()
  {
    if (tx_ != nullptr) {
      finish(false);
    }
  }

  int start(bool read_only, int64_t deadline = 0)
  {
    int ret = OB_SUCCESS;
    service_ = query_transaction_service();
    if (read_only) {
      options_.access_mode_ = transaction::ObTxAccessMode::RD_ONLY;
    }
    if (service_ == nullptr) {
      ret = OB_NOT_INIT;
    } else if (deadline <= 0 && OB_FAIL(ObShareUtil::get_abs_timeout(config::internal_sql_execute_timeout(), deadline_))) {
    } else {
      if (deadline > 0) {
        deadline_ = deadline;
      }
      options_.timeout_us_ = deadline_ - ObTimeUtility::current_time();
      if (options_.timeout_us_ <= 0) {
        ret = OB_TIMEOUT;
      } else {
        ret = acquire_and_start(0);
      }
    }
    return ret;
  }

  int start_for_connection(uint32_t connection_id, int64_t timeout_us)
  {
    service_ = query_transaction_service();
    if (service_ == nullptr) {
      return OB_NOT_INIT;
    }
    const int64_t now = ObTimeUtility::current_time();
    if (timeout_us <= 0 || timeout_us > std::numeric_limits<int64_t>::max() - now) {
      return OB_INVALID_ARGUMENT;
    }
    deadline_ = now + timeout_us;
    options_.timeout_us_ = timeout_us;
    return acquire_and_start(connection_id);
  }

  int read_snapshot(transaction::ObTxReadSnapshot &snapshot, int64_t deadline)
  {
    prepare_tx_for_statement(*tx_);
    return service_->get_read_snapshot(*tx_, transaction::ObTxIsolationLevel::RC, deadline, snapshot);
  }

  int create_savepoint(transaction::ObTxSEQ &savepoint)
  {
    return service_->create_implicit_savepoint(*tx_, options_, savepoint, true);
  }

  int rollback_to_savepoint(const transaction::ObTxSEQ &savepoint)
  {
    return service_->rollback_to_implicit_savepoint(*tx_, savepoint, deadline_, true);
  }

  int finish(bool commit)
  {
    int ret = OB_SUCCESS;
    if (started_) {
      ret = commit ? service_->commit_tx(*tx_, deadline_) : service_->rollback_tx(*tx_, deadline_);
      if (ret != OB_SUCCESS) {
        LOG_WARN("finish core table transaction failed", KR(ret), K(commit));
      }
      started_ = false;
    }
    if (tx_ != nullptr) {
      const int released = service_->release_tx(*tx_);
      tx_ = nullptr;
      if (released != OB_SUCCESS) {
        LOG_WARN("release core table transaction failed", KR(released), KR(ret));
        if (ret == OB_SUCCESS) {
          ret = released;
        }
      }
    }
    return ret;
  }

  transaction::ObTxDesc &tx() { return *tx_; }
  int64_t deadline() const { return deadline_; }

private:
  int acquire_and_start(uint32_t connection_id)
  {
    int ret = service_->acquire_tx(tx_, connection_id);
    if (OB_SUCC(ret)) {
      ret = service_->start_tx(*tx_, options_);
      started_ = OB_SUCC(ret);
    }
    return ret;
  }

  ObITransactionService *service_ = nullptr;
  transaction::ObTxDesc *tx_ = nullptr;
  transaction::ObTxParam options_;
  int64_t deadline_ = 0;
  bool started_ = false;
};

template <typename Work>
int with_core_transaction(bool read_only, Work work)
{
  // The core helpers can take multiple snapshots within their transaction.
  const auto snapshot_pin = table_access::reserve_storage_snapshot();
  PhysicalCoreTransaction tx;
  int ret = tx.start(read_only);
  if (ret == OB_SUCCESS) {
    ret = work(tx.tx(), tx.deadline());
    const int finish = tx.finish(ret == OB_SUCCESS && !read_only);
    if (ret == OB_SUCCESS) {
      ret = finish;
    }
  }
  return ret;
}

ObString decimal_cell(int64_t value, char (&buffer)[32])
{
  const auto converted = std::to_chars(buffer, buffer + sizeof(buffer), value);
  return ObString(static_cast<int32_t>(converted.ptr - buffer), buffer);
}

enum class CatalogScanOrder { Forward, Reverse, Last };

int visit_catalog_rows(transaction::ObTxDesc &tx, const ObTableSchema &schema,
    int64_t physical_schema_version, int64_t runtime_schema_version,
    const ObNewRange &range, const ObIArray<uint64_t> &columns,
    const transaction::ObTxReadSnapshot &snapshot, ObIAllocator &arena, int64_t deadline,
    const std::function<int(const ObStorageDatum *)> &consume,
    CatalogScanOrder order = CatalogScanOrder::Forward, const bool *done = nullptr)
{
  int ret = OB_SUCCESS;
  auto *service = share::server_service<ObITabletScan>();
  ObTableParam table_param(arena);
  ObTableScanParam scan;
  scan.tablet_id_ = schema.get_tablet_id();
  scan.index_id_ = schema.get_table_id();
  if (order != CatalogScanOrder::Forward) {
    scan.scan_flag_.scan_order_ = ObQueryFlag::Reverse;
  }
  if (order == CatalogScanOrder::Last) {
    scan.limit_param_.limit_ = 1;
  }
  scan.schema_version_ = physical_schema_version;
  scan.runtime_schema_version_ = runtime_schema_version;
  scan.timeout_ = deadline;
  scan.allocator_ = &arena;
  scan.scan_allocator_ = &arena;
  scan.table_param_ = &table_param;
  scan.reserved_cell_count_ = columns.count();
  scan.tx_id_ = tx_desc_id(&tx);
  scan.tx_seq_base_ = tx_desc_seq_base(&tx);
  ObNewRowIterator *iterator = nullptr;
  if (OB_ISNULL(service)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(scan.column_ids_.assign(columns))) {
  } else if (OB_FAIL(scan.key_ranges_.push_back(range))) {
  } else if (OB_FAIL(table_param.convert(schema, columns))) {
  } else if (OB_FAIL(scan.snapshot_.assign(snapshot))) {
  } else if (OB_FAIL(service->table_scan(scan, iterator))) {
  }
  while (OB_SUCC(ret) && (done == nullptr || !*done)) {
    ObDatumRow *row = nullptr;
    if (OB_FAIL(table_scan_next_datum_row(iterator, row))) {
      if (ret == OB_ITER_END) {
        ret = OB_SUCCESS;
      }
      break;
    } else if (OB_ISNULL(row) || row->get_column_count() != columns.count()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      ret = consume(row->storage_datums_);
    }
  }
  if (nullptr != iterator) {
    const int reverted = service->revert_scan_iter(iterator);
    if (OB_SUCC(ret)) {
      ret = reverted;
    }
  }
  return ret;
}

int visit_core_cells(const ObString &table, int64_t row_id, transaction::ObTxDesc &tx,
    const ObTableSchema &schema, const transaction::ObTxReadSnapshot &snapshot,
    const ObIArray<uint64_t> &columns, ObIAllocator &arena, int64_t deadline,
    const std::function<int(const ObStorageDatum *)> &consume, const ObString *point_column = nullptr)
{
  ObNewRange range;
  ObObj start[3];
  ObObj end[3];
  start[0].set_varchar(table);
  start[0].set_collation_type(schema.get_column_schema(columns.at(TABLE_NAME))->get_collation_type());
  end[0] = start[0];
  for (int i = 1; i < 3; ++i) {
    start[i].set_min_value();
    end[i].set_max_value();
  }
  if (row_id > 0 || point_column != nullptr) {
    start[1].set_int(row_id);
    end[1].set_int(row_id);
    if (point_column != nullptr) {
      start[2].set_varchar(*point_column);
      start[2].set_collation_type(schema.get_column_schema(columns.at(COLUMN_NAME))->get_collation_type());
      end[2] = start[2];
    }
  }
  range.table_id_ = schema.get_table_id();
  range.start_key_.assign(start, 3);
  range.end_key_.assign(end, 3);
  range.border_flag_.set_inclusive_start();
  range.border_flag_.set_inclusive_end();
  return visit_catalog_rows(tx, schema, schema.get_schema_version(), OB_CORE_SCHEMA_VERSION,
      range, columns, snapshot, arena, deadline, consume);
}

int load_core_table_cells(const char *table, int64_t &row_id, const ObArrayWrap<CoreTableCell> &cells,
    ObIArray<StoredCoreCell> &stored, transaction::ObTxDesc &tx, const ObTableSchema &schema,
    const transaction::ObTxReadSnapshot &snapshot, const ObIArray<uint64_t> &columns,
    ObIAllocator &arena, int64_t deadline, bool schema_versions = false)
{
  return visit_core_cells(table, row_id, tx, schema, snapshot, columns, arena, deadline,
      [&](const ObStorageDatum *data) {
    int ret = OB_SUCCESS;
    const int64_t id = data[ROW_ID].get_int();
    if (id <= 0 || (row_id != 0 && row_id != id)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      row_id = id;
      for (int64_t i = 0; i < cells.count(); ++i) {
        if (data[COLUMN_NAME].get_string() == ObString::make_string(cells.at(i).name)) {
          const bool is_null = data[CELL_VALUE].is_null();
          const ObString value = is_null ? ObString() : data[CELL_VALUE].get_string();
          auto &entry = stored.at(i);
          if (entry.present || (value.empty() && !(schema_versions && is_null))) {
            ret = OB_INVALID_DATA;
          } else if (schema_versions && is_null) {
            entry.null_value = true;
          } else if (schema_versions) {
            ObSqlString text;
            if (OB_FAIL(text.assign(value))) {
            } else {
              char *end = nullptr;
              entry.value = std::strtoll(text.ptr(), &end, 0);
              if ('\0' != *end) {
                ret = OB_INVALID_DATA;
              }
            }
          } else {
            const auto parsed = std::from_chars(value.ptr(), value.ptr() + value.length(), entry.value);
            if (parsed.ec != std::errc{} || parsed.ptr != value.ptr() + value.length()) {
              ret = OB_INVALID_DATA;
            }
          }
          if (OB_SUCC(ret)) {
            entry.present = true;
            entry.null_created = data[CREATED].is_null();
            if (!entry.null_created) {
              entry.created = data[CREATED].get_int();
            }
          }
          break;
        }
      }
    }
    return ret;
  });
}

int get_projection(const ObTableSchema &schema, const char *const *names, int64_t count,
    ObIArray<uint64_t> &projection)
{
  int ret = OB_SUCCESS;
  for (int64_t i = 0; OB_SUCC(ret) && i < count; ++i) {
    const auto *column = schema.get_column_schema(names[i]);
    if (OB_ISNULL(column)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(projection.push_back(column->get_column_id()))) {
    }
  }
  return ret;
}

constexpr const char *CORE_COLUMNS[] = {
  "table_name", "row_id", "column_name", "column_value", "gmt_create", "gmt_modified"
};
static_assert(ARRAYSIZEOF(CORE_COLUMNS) == FIELD_COUNT);

int get_core_projection(ObTableSchema &schema, ObIArray<uint64_t> &projection)
{
  int ret = ObInnerTableSchema::all_core_table_schema(schema);
  if (FAILEDx(get_projection(schema, CORE_COLUMNS, FIELD_COUNT, projection))) {
  }
  return ret;
}

template <size_t Count>
int get_write_layout(const ObTableSchema &schema, const ObIArray<uint64_t> &projection,
    ObIArray<uint64_t> &columns, int64_t (&slot)[Count])
{
  int ret = OB_SUCCESS;
  ObSEArray<ObColDesc, Count> descriptors;
  // Scan output is caller-ordered. Writes into a complete row use physical order.
  if (OB_FAIL(schema.get_column_ids(descriptors))) {
    return ret;
  }
  if (descriptors.count() != static_cast<int64_t>(Count)) {
    return OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; i < descriptors.count(); ++i) {
    const uint64_t id = descriptors.at(i).col_id_;
    int64_t field = 0;
    while (field < static_cast<int64_t>(Count) && projection.at(field) != id) {
      ++field;
    }
    if (field == static_cast<int64_t>(Count)) {
      return OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(columns.push_back(id))) {
      return ret;
    }
    slot[field] = i;
  }
  return ret;
}

enum class CoreCellWrite { Seed, Replace, PublishBaseline };

int store_core_cells(transaction::ObTxDesc &tx, int64_t deadline, const char *table,
    int64_t row_id, const ObArrayWrap<CoreTableCell> &cells, CoreCellWrite mode)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator arena("CoreTableCells");
  ObTableSchema schema(&arena);
  ObSEArray<uint64_t, FIELD_COUNT> projection;
  ObSEArray<uint64_t, FIELD_COUNT> columns;
  ObSEArray<StoredCoreCell, 9> stored;
  int64_t slot[FIELD_COUNT]{};
  if (OB_FAIL(get_core_projection(schema, projection))) {
    return ret;
  }
  if (OB_FAIL(get_write_layout(schema, projection, columns, slot))) {
    return ret;
  }

  for (int64_t i = 0; i < cells.count(); ++i) {
    if (OB_FAIL(stored.push_back(StoredCoreCell()))) {
      return ret;
    }
  }
  transaction::ObTxReadSnapshot snapshot;
  CoreTableRowWriter writer({tx, snapshot, deadline}, schema, columns, arena);
  auto *transactions = query_transaction_service();
  int64_t id = row_id;
  prepare_tx_for_statement(tx);
  if (OB_ISNULL(transactions)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(transactions->get_read_snapshot(tx, transaction::ObTxIsolationLevel::RC, deadline, snapshot))) {
  } else if (OB_FAIL(load_core_table_cells(table, id, cells, stored, tx, schema, snapshot, projection, arena, deadline))) {
  } else if (OB_FAIL(writer.prepare(OB_CORE_SCHEMA_VERSION))) {
  } else {
    const int64_t now = ObTimeUtility::current_time();
    ObDatumRow row;
    if (OB_FAIL(row.init(arena, columns.count()))) {
      return ret;
    }
    if (id == 0) {
      id = 1;
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < cells.count(); ++i) {
      const auto &cell = cells.at(i);
      const auto &old = stored.at(i);
      const bool reset_baseline = mode == CoreCellWrite::PublishBaseline
          && cell.value == OB_INVALID_SCHEMA_VERSION;
      if (old.present && !reset_baseline
          && (old.value == cell.value || (mode == CoreCellWrite::PublishBaseline && old.value > cell.value))) {
        continue;
      } else if (old.present && mode == CoreCellWrite::Seed) {
        ret = OB_STATE_NOT_MATCH;
        LOG_WARN("core table seed differs from existing value", K(table), K(id), "name", cell.name, KR(ret));
      } else {
        char buffer[32];
        auto *data = row.storage_datums_;
        const ObString name = ObString::make_string(table);
        const ObString column = ObString::make_string(cell.name);
        const ObString value = decimal_cell(cell.value, buffer);
        data[slot[TABLE_NAME]].set_string(name);
        data[slot[ROW_ID]].set_int(id);
        data[slot[COLUMN_NAME]].set_string(column);
        data[slot[CELL_VALUE]].set_string(value);
        if (old.present && old.null_created) {
          data[slot[CREATED]].set_null();
        } else {
          data[slot[CREATED]].set_int(old.present ? old.created : now);
        }
        data[slot[MODIFIED]].set_int(now);
        ret = old.present ? writer.put(row) : writer.insert(row);
      }
    }
  }
  return ret;
}

int store_core_cells(const char *table, int64_t row_id, const ObArrayWrap<CoreTableCell> &cells, CoreCellWrite mode)
{
  return with_core_transaction(false, [&](transaction::ObTxDesc &tx, int64_t deadline) {
    return store_core_cells(tx, deadline, table, row_id, cells, mode);
  });
}
template <typename Fill>
int write_bootstrap_rows(transaction::ObTxDesc &tx, int64_t deadline,
    const ObTableSchema &schema, const ObIArray<uint64_t> &columns,
    int64_t row_count, const ObIArray<int64_t> &indexes, int64_t rows_per_statement, Fill fill)
{
  if (row_count <= 0 || indexes.empty() || rows_per_statement <= 0) {
    return OB_INVALID_ARGUMENT;
  }

  int ret = OB_SUCCESS;
  ObArenaAllocator arena("CatalogBoot");
  transaction::ObTxReadSnapshot snapshot;
  CoreTableRowWriter writer({tx, snapshot, deadline}, schema, columns, arena);
  ObDatumRow row;
  auto *transactions = query_transaction_service();
  prepare_tx_for_statement(tx);
  if (OB_ISNULL(transactions)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(transactions->get_read_snapshot(tx, transaction::ObTxIsolationLevel::RC, deadline, snapshot))) {
  } else if (OB_FAIL(writer.prepare(OB_CORE_SCHEMA_VERSION))) {
  } else if (OB_FAIL(row.init(arena, columns.count()))) {
  } else {
    int64_t now = 0;
    for (int64_t i = 0; OB_SUCC(ret) && i < indexes.count(); ++i) {
      const int64_t index = indexes.at(i);
      if (index < 0 || index >= row_count) {
        ret = OB_INVALID_ARGUMENT;
        break;
      }
      if (i % rows_per_statement == 0) {
        now = ObTimeUtility::current_time();
      }
      if (OB_FAIL(fill(index, now, row.storage_datums_))) {
      } else if (OB_FAIL(writer.insert(row))) {
      }
    }
  }
  if (OB_FAIL(ret)) {
    LOG_WARN("insert bootstrap catalog rows failed", KR(ret), "table_id", schema.get_table_id(),
        "row_count", indexes.count());
  }
  return ret;
}

template <size_t Count, typename Row, typename Fill>
int insert_bootstrap_rows(const ObTableSchema &schema, const char *const (&names)[Count],
    const ObArrayWrap<Row> &rows, const ObIArray<int64_t> &indexes, int64_t rows_per_statement, Fill fill)
{
  int ret = OB_SUCCESS;
  ObSEArray<uint64_t, Count> projection;
  ObSEArray<uint64_t, Count> columns;
  int64_t slot[Count]{};
  if (OB_ISNULL(rows.get_data())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(get_projection(schema, names, Count, projection))) {
  } else if (OB_FAIL(get_write_layout(schema, projection, columns, slot))) {
  } else {
    ret = with_core_transaction(false, [&](transaction::ObTxDesc &tx, int64_t deadline) {
      return write_bootstrap_rows(tx, deadline, schema, columns, rows.count(), indexes, rows_per_statement,
          [&](int64_t index, int64_t now, ObStorageDatum *data) {
        fill(rows.at(index), now, slot, data);
        return OB_SUCCESS;
      });
    });
  }
  return ret;
}

int encode_catalog_value(const ObColumnSchemaV2 &column, const ObObj &obj, int64_t now,
    ObIAllocator &arena, ObStorageDatum &datum)
{
  int ret = OB_SUCCESS;
  if (obj.is_null()) {
    datum.set_null();
  } else if (obj.is_ext() && obj.get_ext() == ObActionFlag::OP_DEFAULT_NOW_FLAG
      && column.get_data_type() == ObTimestampType) {
    datum.set_int(now);
  } else if ((obj.is_integer_type() && ob_is_integer_type(column.get_data_type()))
      || (obj.get_type() == column.get_data_type() && (obj.is_timestamp() || obj.is_number()))) {
    ret = datum.from_obj(obj);
  } else if (obj.is_string_type() && column.get_meta_type().is_string_type()) {
    ObString bytes = obj.get_string();
    if (!ob_is_text_tc(column.get_data_type())) {
      datum.set_string(bytes);
    } else if (obj.has_lob_header()) {
      datum.set_string(bytes);
      datum.set_has_lob_header();
    } else if (OB_FAIL(lob_helper::pack_to_disk_inrow_lob(arena, bytes, bytes))) {
    } else {
      datum.set_string(bytes);
      datum.set_has_lob_header();
    }
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}
} // namespace

int insert_core_table_bootstrap_rows(const ObArrayWrap<CoreTableBootstrapRow> &rows,
    const ObIArray<int64_t> &indexes, int64_t rows_per_statement)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator arena("CoreBootstrap");
  ObTableSchema schema(&arena);
  if (OB_FAIL(ObInnerTableSchema::all_core_table_schema(schema))) {
  } else {
    ret = insert_bootstrap_rows(schema, CORE_COLUMNS, rows, indexes, rows_per_statement,
        [](const CoreTableBootstrapRow &cell, int64_t now, const auto &slot, ObStorageDatum *data) {
      data[slot[TABLE_NAME]].set_string(cell.table_name);
      data[slot[ROW_ID]].set_int(cell.row_id);
      data[slot[COLUMN_NAME]].set_string(cell.column_name);
      if (nullptr == cell.value.ptr()) {
        data[slot[CELL_VALUE]].set_null();
      } else {
        data[slot[CELL_VALUE]].set_string(cell.value);
      }
      data[slot[CREATED]].set_int(now);
      data[slot[MODIFIED]].set_int(now);
    });
  }
  return ret;
}

namespace
{
int collect_physical_columns(const ObTableSchema &schema, rust::Vec<uint64_t> &out)
{
  ObSEArray<ObColDesc, 72> descriptors;
  const int ret = schema.get_column_ids(descriptors);
  if (ret != OB_SUCCESS) {
    return ret;
  }
  for (int64_t i = 0; i < descriptors.count(); ++i) {
    out.push_back(descriptors.at(i).col_id_);
  }
  return OB_SUCCESS;
}

int submit_catalog_rows(table_access::EngineStatement *statement, const table_access::CatalogRowBatch &batch)
{
  rust::Vec<uint64_t> columns;
  std::vector<table_access::IndexShape> indexes;
  const uint64_t table = batch.schema.get_table_id();
  int ret = collect_physical_columns(batch.schema, columns);
  for (int64_t i = 0; OB_SUCC(ret) && i < batch.catalog.count(); ++i) {
    const auto &schema = batch.catalog.at(i);
    if (schema.is_index_table() && schema.get_data_table_id() == table) {
      table_access::IndexShape shape{schema.get_table_id(), schema.get_index_type() == INDEX_TYPE_NORMAL_LOCAL, {}};
      ret = collect_physical_columns(schema, shape.columns);
      if (OB_SUCC(ret)) {
        indexes.push_back(std::move(shape));
      }
    }
  }
  if (OB_SUCC(ret)) {
    const rust::Slice<const uint64_t> fields(columns.data(), columns.size());
    const rust::Slice<const table_access::IndexShape> shapes(indexes.data(), indexes.size());
    ret = statement == nullptr
        ? table_access::load_catalog_rows(batch, table, fields, shapes)
        : table_access::load_catalog_rows_in(*statement, batch, table, fields, shapes);
  }
  return ret;
}

struct PhysicalRowProjection
{
  PhysicalRowProjection(CoreTableStatement statement, const ObTableSchema &schema, ObIAllocator &arena)
      : writer(statement, schema, columns, arena) {}
  ObSEArray<uint64_t, 16> columns;
  ObDatumRow row;
  CoreTableRowWriter writer;
};

int write_projected_batch(CoreTableStatement statement, const table_access::CatalogRowBatch &batch,
    rust::Slice<const table_access::WriteProjection> targets)
{
  const auto &schema = batch.schema;
  const auto &rows = batch.rows;
  if (targets.empty() || targets[0].table != schema.get_table_id() || batch.selection.empty()
      || batch.rows_per_statement <= 0) {
    return OB_INVALID_ARGUMENT;
  }
  int ret = OB_SUCCESS;
  ObSEArray<ObColDesc, 72> descriptors;
  ObSEArray<uint64_t, 72> columns;
  ObSEArray<const ObColumnSchemaV2 *, 72> definitions;
  ObSEArray<int64_t, 72> field_slots;
  if (OB_ISNULL(rows.get_data()) || rows.empty()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema.get_column_ids(descriptors))) {
  } else {
    const BootstrapCatalogRow &shape = rows.at(0);
    for (int64_t i = 0; OB_SUCC(ret) && i < descriptors.count(); ++i) {
      const uint64_t id = descriptors.at(i).col_id_;
      const auto *column = schema.get_column_schema(id);
      if (OB_ISNULL(column)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(columns.push_back(id))) {
      } else if (OB_FAIL(definitions.push_back(column))) {
      } else if (OB_FAIL(field_slots.push_back(-1))) {
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < shape.count; ++i) {
      const auto *column = schema.get_column_schema(shape.fields[i].name);
      int64_t slot = 0;
      while (nullptr != column && slot < columns.count() && columns.at(slot) != column->get_column_id()) {
        ++slot;
      }
      if (OB_ISNULL(column) || slot == columns.count() || field_slots.at(slot) != -1) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        field_slots.at(slot) = i;
      }
    }
    if (targets[0].slots.size() != static_cast<size_t>(columns.count())) {
      return OB_ERR_UNEXPECTED;
    }
    int64_t supplemental_slot = -1;
    if (batch.supplemental != nullptr) {
      const auto &field = *batch.supplemental;
      const auto *column = schema.get_column_schema(ObString(field.name.size(), field.name.data()));
      if (field.kind != table_access::CellKind::Integer || column == nullptr
          || !ob_is_integer_type(column->get_data_type()) || column->get_data_type() > ObIntType) {
        return OB_INVALID_ARGUMENT;
      }
      for (int64_t slot = 0; slot < columns.count(); ++slot) {
        if (columns.at(slot) == column->get_column_id() && field_slots.at(slot) < 0) {
          supplemental_slot = slot;
          break;
        }
      }
      if (supplemental_slot < 0) {
        return OB_INVALID_ARGUMENT;
      }
    }
    ObArenaAllocator arena("CatalogBoot");
    ObArenaAllocator values("CatalogField");
    using Slot = std::optional<PhysicalRowProjection>;
    std::unique_ptr<Slot[]> sinks(new (std::nothrow) Slot[targets.size()]);
    if (sinks == nullptr) {
      return OB_ALLOCATE_MEMORY_FAILED;
    }
    for (size_t i = 0; OB_SUCC(ret) && i < targets.size(); ++i) {
      const auto &target = targets[i];
      const ObTableSchema *physical = nullptr;
      for (int64_t t = 0; physical == nullptr && t < batch.catalog.count(); ++t) {
        if (batch.catalog.at(t).get_table_id() == target.table) {
          physical = &batch.catalog.at(t);
        }
      }
      if (physical == nullptr || target.slots.empty()) {
        return OB_ERR_UNEXPECTED;
      }
      auto &sink = sinks[i].emplace(statement, *physical, arena);
      for (const size_t slot : target.slots) {
        if (slot >= static_cast<size_t>(columns.count())) {
          return OB_ERR_UNEXPECTED;
        }
        const auto id = columns.at(slot);
        const auto *column = physical->get_column_schema(id);
        if (column == nullptr || column->get_meta_type() != definitions.at(slot)->get_meta_type()) {
          return OB_NOT_SUPPORTED;
        } else if (OB_FAIL(sink.columns.push_back(id))) {
          return ret;
        }
      }
      if (OB_FAIL(sink.row.init(arena, sink.columns.count()))) {
      } else if (OB_FAIL(sink.writer.prepare(OB_CORE_SCHEMA_VERSION))) {
      }
    }
    int64_t now = 0;
    for (int64_t r = 0; OB_SUCC(ret) && r < batch.selection.count(); ++r) {
      const auto ordinal = batch.selection.at(r);
      if (ordinal < 0 || ordinal >= rows.count()) {
        return OB_INVALID_ARGUMENT;
      }
      const auto &row = rows.at(ordinal);
      if (row.count != shape.count) {
        return OB_ERR_UNEXPECTED;
      }
      if (r % batch.rows_per_statement == 0) {
        now = ObTimeUtility::current_time();
      }
      values.reuse();
      auto *data = sinks[0]->row.storage_datums_;
      for (int64_t i = 0; OB_SUCC(ret) && i < definitions.count(); ++i) {
        const auto &column = *definitions.at(i);
        const int64_t field = field_slots.at(i);
        if (i == supplemental_slot) {
          data[i].set_int(batch.supplemental->integer);
        } else if (field >= 0 && row.fields[field].name != shape.fields[field].name) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          const ObObj &value = field < 0 ? column.get_cur_default_value() : row.fields[field].value;
          ret = encode_catalog_value(column, value, now, values, data[i]);
        }
      }
      for (size_t i = 0; OB_SUCC(ret) && i < targets.size(); ++i) {
        auto &sink = *sinks[i];
        if (i != 0) {
          const auto &slots = targets[i].slots;
          for (size_t j = 0; j < slots.size(); ++j) {
            sink.row.storage_datums_[j] = data[slots[j]];
          }
        }
        ret = sink.writer.insert(sink.row);
      }
    }
  }
  return ret;
}
} // namespace

int insert_bootstrap_catalog_rows(const ObIArray<ObTableSchema> &catalog, const ObTableSchema &schema,
    const ObArrayWrap<BootstrapCatalogRow> &rows, const ObIArray<int64_t> &indexes, int64_t rows_per_statement)
{
  return submit_catalog_rows(nullptr, {catalog, schema, rows, indexes, rows_per_statement});
}

int insert_generated_catalog_rows(const ObIArray<ObTableSchema> &catalog, const ObTableSchema &schema,
    const ObArrayWrap<BootstrapCatalogRow> &rows, const ObIArray<int64_t> &indexes, int64_t rows_per_statement,
    const table_access::WriteField *supplemental)
{
  return submit_catalog_rows(nullptr, {catalog, schema, rows, indexes, rows_per_statement, supplemental});
}

int insert_bootstrap_catalog_rows(transaction::ObTxDesc &tx, int64_t deadline,
    const ObIArray<ObTableSchema> &catalog, const ObTableSchema &schema,
    const ObArrayWrap<BootstrapCatalogRow> &rows, const ObIArray<int64_t> &indexes, int64_t rows_per_statement)
{
  return with_catalog_statement(tx, deadline, [&](table_access::EngineStatement &statement) {
    return submit_catalog_rows(&statement, {catalog, schema, rows, indexes, rows_per_statement});
  });
}

namespace
{
int scan_committed_catalog_rows(const ObTableSchema &schema, int64_t runtime_schema_version,
    const ObNewRange &range, const ObIArray<uint64_t> &columns,
    const std::function<int(const ObStorageDatum *)> &consume, const SCN *as_of = nullptr,
    bool last_key_only = false, const bool *done = nullptr)
{
  return with_core_transaction(true, [&](transaction::ObTxDesc &tx, int64_t deadline) {
    int ret = OB_SUCCESS;
    auto *transactions = query_transaction_service();
    ObArenaAllocator arena("CatalogScan");
    transaction::ObTxReadSnapshot snapshot;
    prepare_tx_for_statement(tx);
    if (OB_ISNULL(transactions)) {
      ret = OB_NOT_INIT;
    } else if (OB_FAIL(transactions->get_read_snapshot(tx, transaction::ObTxIsolationLevel::RC,
                   deadline, snapshot))) {
    } else if (as_of != nullptr && (!as_of->is_valid() || *as_of > snapshot.version())) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      if (as_of != nullptr) {
        snapshot.specify_snapshot_scn(*as_of);
      }
      ret = visit_catalog_rows(tx, schema, OB_CORE_SCHEMA_VERSION, runtime_schema_version,
          range, columns, snapshot, arena, deadline, consume,
          last_key_only ? CatalogScanOrder::Last : CatalogScanOrder::Forward, done);
    }
    return ret;
  });
}
} // namespace

int scan_catalog_rows(const ObTableSchema &schema, int64_t runtime_schema_version,
    const ObNewRange &range, const ObIArray<uint64_t> &columns,
    const std::function<int(const ObStorageDatum *)> &consume)
{
  return scan_committed_catalog_rows(schema, runtime_schema_version, range, columns, consume);
}

namespace
{
int scan_freeze_range(uint64_t lower, uint64_t upper, bool last_only, int64_t field_count,
    const std::function<int(const ObStorageDatum *)> &consume)
{
  static constexpr const char *FIELDS[] = {"frozen_scn", "schema_version", "data_version"};
  ObArenaAllocator arena("FreezeInfo");
  ObTableSchema schema(&arena);
  ObSEArray<uint64_t, ARRAYSIZEOF(FIELDS)> columns;
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObInnerTableSchema::all_freeze_info_schema(schema))) {
  } else if (OB_FAIL(get_projection(schema, FIELDS, field_count, columns))) {
  } else {
    ObObj first;
    ObObj last;
    first.set_uint64(lower);
    last.set_uint64(upper);
    ObNewRange range;
    range.table_id_ = schema.get_table_id();
    range.start_key_.assign(&first, 1);
    range.end_key_.assign(&last, 1);
    range.border_flag_.set_inclusive_start();
    range.border_flag_.set_inclusive_end();
    ret = scan_committed_catalog_rows(schema, OB_CORE_SCHEMA_VERSION, range, columns,
        [&](const ObStorageDatum *row) {
          for (int64_t i = 0; i < field_count; ++i) {
            if (row[i].is_ext()) {
              return OB_ERR_UNEXPECTED;
            }
            if (row[i].is_null()) {
              return OB_ERR_NULL_VALUE;
            }
          }
          return consume(row);
        }, nullptr, last_only);
  }
  return ret;
}

int decode_freeze_info(const ObStorageDatum *row, ObFreezeInfo &info)
{
  info.schema_version_ = row[1].get_int();
  info.data_version_ = row[2].get_int();
  return info.frozen_scn_.convert_for_inner_table_field(row[0].get_uint64());
}
} // namespace

int read_latest_freeze_info(ObFreezeInfo &info)
{
  ObFreezeInfo latest;
  bool found = false;
  int ret = scan_freeze_range(0, UINT64_MAX, true, 3, [&](const ObStorageDatum *row) {
    found = true;
    return decode_freeze_info(row, latest);
  });
  if (OB_SUCC(ret)) {
    if (!found) {
      ret = OB_ITER_END;
    } else if (!latest.is_valid()) {
      ret = OB_ENTRY_NOT_EXIST;
    } else {
      info = latest;
    }
  }
  return ret;
}

int read_freeze_info_since(const SCN &lower, ObIArray<ObFreezeInfo> &rows)
{
  return scan_freeze_range(lower.get_val_for_inner_table_field(), UINT64_MAX, false, 3,
      [&](const ObStorageDatum *row) {
        ObFreezeInfo info;
        int ret = decode_freeze_info(row, info);
        if (OB_SUCC(ret)) {
          ret = info.is_valid() ? rows.push_back(info) : OB_ERR_UNEXPECTED;
        }
        return ret;
      });
}

int read_frozen_scn_at_or_before(const SCN &upper, SCN &scn)
{
  if (!upper.is_valid() || upper < SCN::base_scn()) {
    return OB_INVALID_ARGUMENT;
  }
  SCN last;
  bool found = false;
  int ret = scan_freeze_range(0, upper.get_val_for_inner_table_field(), true, 1,
      [&](const ObStorageDatum *row) {
        found = true;
        return last.convert_for_inner_table_field(row[0].get_uint64());
      });
  if (OB_SUCC(ret)) {
    if (found) {
      scn = last;
    } else {
      ret = OB_ERR_NULL_VALUE;
    }
  }
  return ret;
}

namespace
{
enum SnapshotField { PIN_TYPE, PIN_SCN, PIN_TABLET, PIN_SCHEMA_VERSION, PIN_FIELD_COUNT };

int visit_acquired_snapshots(const std::function<int(const ObStorageDatum *)> &consume)
{
  static constexpr const char *FIELDS[PIN_FIELD_COUNT] = {
      "snapshot_type", "snapshot_scn", "tablet_id", "schema_version"};
  ObArenaAllocator arena("SnapshotPins");
  ObTableSchema schema(&arena);
  ObSEArray<uint64_t, PIN_FIELD_COUNT> columns;
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObInnerTableSchema::all_acquired_snapshot_schema(schema))) {
  } else if (OB_FAIL(get_projection(schema, FIELDS, PIN_FIELD_COUNT, columns))) {
  } else {
    ObNewRange range;
    range.table_id_ = schema.get_table_id();
    range.set_whole_range();
    ret = scan_committed_catalog_rows(schema, OB_CORE_SCHEMA_VERSION, range, columns, consume);
  }
  return ret;
}

int decode_snapshot_pin(const ObStorageDatum *row, ObSnapshotInfo &info)
{
  for (int i = 0; i < PIN_FIELD_COUNT; ++i) {
    if (row[i].is_ext()) {
      return OB_ERR_UNEXPECTED;
    }
    if (row[i].is_null()) {
      return OB_ERR_NULL_VALUE;
    }
  }
  const int64_t type = row[PIN_TYPE].get_int();
  SCN scn;
  int ret = scn.convert_for_inner_table_field(row[PIN_SCN].get_uint64());
  if (OB_SUCC(ret)) {
    ret = type < SNAPSHOT_FOR_MAJOR || type >= MAX_SNAPSHOT_TYPE ? OB_INVALID_ARGUMENT
        : info.init(row[PIN_TABLET].get_int(), static_cast<ObSnapShotType>(type), scn,
              row[PIN_SCHEMA_VERSION].get_int(), nullptr);
  }
  return ret;
}
} // namespace

int read_acquired_snapshots(ObIArray<ObSnapshotInfo> &snapshots)
{
  return visit_acquired_snapshots([&](const ObStorageDatum *row) {
    ObSnapshotInfo info;
    const int ret = decode_snapshot_pin(row, info);
    return ret == OB_SUCCESS ? snapshots.push_back(info) : ret;
  });
}

int read_latest_acquired_snapshot(ObSnapshotInfo &snapshot)
{
  // Creation time is the physical key. A later insert can pin an older SCN.
  std::optional<uint64_t> greatest;
  ObSnapshotInfo latest;
  int result = OB_ENTRY_NOT_EXIST;
  int ret = visit_acquired_snapshots([&](const ObStorageDatum *row) {
    if (row[PIN_SCN].is_ext()) {
      return OB_ERR_UNEXPECTED;
    }
    std::optional<uint64_t> key;
    if (!row[PIN_SCN].is_null()) {
      key = row[PIN_SCN].get_uint64();
    }
    if (result == OB_ENTRY_NOT_EXIST || key > greatest) {
      greatest = key;
      result = decode_snapshot_pin(row, latest);
    }
    return OB_SUCCESS;
  });
  if (OB_SUCC(ret)) {
    ret = result;
    if (OB_SUCC(ret)) {
      snapshot = latest;
    }
  }
  return ret;
}

int visit_system_variable_history(int64_t runtime_version, int64_t snapshot_timestamp,
    const std::function<int(const SystemVariableRevision &)> &consume, SystemVariableProjection projection)
{
  enum Field { NAME, VERSION, DELETED, TYPE, VALUE, FLAGS, MINIMUM, MAXIMUM, INFO, COUNT };
  static constexpr const char *FIELDS[COUNT] = {
      "name", "schema_version", "is_deleted", "data_type", "value", "flags", "min_val", "max_val", "info"};
  const bool full = projection == SystemVariableProjection::Definition;
  const int64_t field_count = full ? COUNT : VALUE + 1;
  int ret = OB_SUCCESS;
  ObArenaAllocator arena("SysVarHistory");
  ObTableSchema schema(&arena);
  ObSEArray<uint64_t, ARRAYSIZEOF(FIELDS)> columns;
  SCN as_of;
  if (snapshot_timestamp > 0 && OB_FAIL(as_of.convert_for_inner_table_field(snapshot_timestamp))) {
  } else if (OB_FAIL(ObInnerTableSchema::all_sys_variable_history_schema(schema))) {
  } else if (OB_FAIL(get_projection(schema, FIELDS, field_count, columns))) {
  } else {
    ObNewRange range;
    range.table_id_ = schema.get_table_id();
    range.set_whole_range();
    ret = scan_committed_catalog_rows(schema, runtime_version, range, columns,
        [&](const ObStorageDatum *row) -> int {
          for (int64_t i = 0; i < field_count; ++i) {
            if (row[i].is_ext()) {
              return OB_ERR_UNEXPECTED;
            }
          }
          if (row[NAME].is_null() || row[VERSION].is_null() || row[DELETED].is_null()) {
            return OB_ERR_UNEXPECTED;
          }
          auto string_at = [&](Field field) {
            return row[field].is_null() ? ObString() : row[field].get_string();
          };
          SystemVariableRevision revision{};
          revision.name = row[NAME].get_string();
          revision.version = row[VERSION].get_int();
          revision.deleted = row[DELETED].get_int() != 0;
          if (!revision.deleted) {
            revision.data_type = row[TYPE].is_null() ? -1 : row[TYPE].get_int();
            revision.has_value = !row[VALUE].is_null();
            revision.value = string_at(VALUE);
            if (full) {
              revision.flags = row[FLAGS].is_null() ? 0 : row[FLAGS].get_int();
              revision.minimum = string_at(MINIMUM);
              revision.maximum = string_at(MAXIMUM);
              revision.info = string_at(INFO);
            }
          }
          return consume(revision);
        }, snapshot_timestamp > 0 ? &as_of : nullptr);
  }
  return ret;
}

int read_ddl_log_version(int64_t &version, const SCN *as_of)
{
  int ret = OB_SUCCESS;
  int64_t last_key = 0;
  ObArenaAllocator arena("DdlLogVersion");
  ObTableSchema schema(&arena);
  ObNewRange range;
  ObSEArray<uint64_t, 1> columns;
  if (OB_FAIL(ObInnerTableSchema::all_ddl_operation_schema(schema))) {
  } else if (OB_FAIL(schema.get_rowkey_column_ids(columns))) {
  } else if (columns.count() != 1) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    range.table_id_ = schema.get_table_id();
    range.set_whole_range();
    ret = scan_committed_catalog_rows(schema, OB_CORE_SCHEMA_VERSION, range, columns,
        [&](const ObStorageDatum *row) {
          last_key = row[0].get_int();
          return OB_SUCCESS;
        }, as_of, true);
  }
  if (OB_SUCC(ret)) {
    version = last_key;
  }
  return ret;
}

static int scan_ddl_log_window(int64_t after, int64_t through, int64_t snapshot_timestamp,
    const char *const *fields, int64_t field_count,
    const std::function<int(const ObStorageDatum *)> &consume, const bool *done)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator arena("DdlLogWindow");
  ObTableSchema schema(&arena);
  ObSEArray<uint64_t, 8> columns;
  SCN as_of;
  if (after >= through) {
  } else if (snapshot_timestamp > 0 && OB_FAIL(as_of.convert_for_inner_table_field(snapshot_timestamp))) {
  } else if (OB_FAIL(ObInnerTableSchema::all_ddl_operation_schema(schema))) {
  } else if (OB_FAIL(get_projection(schema, fields, field_count, columns))) {
  } else {
    ObObj first;
    ObObj last;
    first.set_int(after);
    last.set_int(through);
    ObNewRange range;
    range.table_id_ = schema.get_table_id();
    range.start_key_.assign(&first, 1);
    range.end_key_.assign(&last, 1);
    range.border_flag_.unset_inclusive_start();
    range.border_flag_.set_inclusive_end();
    ret = scan_committed_catalog_rows(schema, OB_CORE_SCHEMA_VERSION, range, columns, consume,
        snapshot_timestamp > 0 ? &as_of : nullptr, false, done);
  }
  return ret;
}

int visit_ddl_operations(int64_t after, int64_t through, int64_t snapshot_timestamp,
    const std::function<int(const DdlLogRow &)> &consume)
{
  enum Field { TYPE, TABLE_ID, DATABASE_ID, COLUMN_ID, USER_ID, VERSION, DATABASE_NAME, TABLE_NAME, COUNT };
  static constexpr const char *fields[COUNT] = {
    "operation_type", "table_id", "database_id", "column_id", "user_id", "schema_version", "database_name", "table_name"
  };
  return scan_ddl_log_window(after, through, snapshot_timestamp, fields, COUNT,
      [&](const ObStorageDatum *row) {
        for (int i = 0; i < COUNT; ++i) {
          if (row[i].is_null()) {
            return OB_ERR_NULL_VALUE;
          } else if (row[i].is_ext()) {
            return OB_ERR_UNEXPECTED;
          }
        }
        return consume({row[TYPE].get_int(), static_cast<uint64_t>(row[TABLE_ID].get_int()),
            static_cast<uint64_t>(row[DATABASE_ID].get_int()), static_cast<uint64_t>(row[COLUMN_ID].get_int()),
            static_cast<uint64_t>(row[USER_ID].get_int()), row[VERSION].get_int(),
            row[DATABASE_NAME].get_string(), row[TABLE_NAME].get_string()});
      }, nullptr);
}

int find_ddl_table_change(int64_t after, int64_t through, int64_t snapshot_timestamp,
    const std::function<bool(int64_t, uint64_t)> &matches, bool &changed)
{
  static constexpr const char *fields[] = {"operation_type", "table_id"};
  bool found = false;
  const int ret = scan_ddl_log_window(after, through, snapshot_timestamp, fields, ARRAYSIZEOF(fields),
      [&](const ObStorageDatum *row) {
        if (row[0].is_ext() || row[1].is_ext()) {
          return OB_ERR_UNEXPECTED;
        }
        if (!row[0].is_null() && !row[1].is_null()) {
          found = matches(row[0].get_int(), static_cast<uint64_t>(row[1].get_int()));
        }
        return OB_SUCCESS;
      }, &found);
  if (OB_SUCCESS == ret) {
    changed = found;
  }
  return ret;
}

int read_core_table_snapshot(const std::function<int(const CoreTableScan &)> &read)
{
  return with_core_transaction(true, [&](transaction::ObTxDesc &tx, int64_t deadline) {
    return with_catalog_statement(tx, deadline, [&](table_access::EngineStatement &statement) {
      return read_core_table_snapshot(statement, read);
    });
  });
}

int read_core_table_snapshot(const table_access::EngineStatement &statement,
    const std::function<int(const CoreTableScan &)> &read)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator arena("CoreHistory");
  ObTableSchema schema(&arena);
  ObSEArray<uint64_t, 4> projection;
  if (OB_FAIL(ObInnerTableSchema::all_core_table_schema(schema))) {
  } else if (OB_FAIL(get_projection(schema, CORE_COLUMNS, CELL_VALUE + 1, projection))) {
  } else {
    ret = read([&](const char *table, const CoreRowVisitor &visit) {
      ObArenaAllocator bytes("CoreHistoryRow");
      ObArray<ObCoreTableCell> cells;
      int64_t row_id = OB_INVALID_INDEX;
      auto emit = [&]() {
        return cells.empty() ? OB_SUCCESS : visit(CoreTableRow(row_id, cells));
      };
      int status = visit_core_cells(table, 0, statement.descriptor(), schema, statement.snapshot(),
          projection, arena, statement.deadline_micros(), [&](const ObStorageDatum *data) {
        int ret = OB_SUCCESS;
        const int64_t id = data[ROW_ID].get_int();
        if (id < 0 || id < row_id) {
          return OB_INVALID_DATA;
        }
        if (id != row_id) {
          if (OB_FAIL(emit())) {
            return ret;
          }
          cells.reuse();
          bytes.reuse();
          row_id = id;
        }
        ObCoreTableCell cell;
        ObCoreTableCell stored;
        cell.name_ = data[COLUMN_NAME].get_string();
        if (!data[CELL_VALUE].is_null()) {
          cell.value_ = data[CELL_VALUE].get_string();
          if (cell.value_.empty()) {
            cell.value_ = ObString("");
          }
        }
        if (!cell.is_valid()) {
          ret = OB_INVALID_DATA;
        } else if (OB_FAIL(stored.deep_copy(bytes, cell))) {
        } else if (OB_FAIL(cells.push_back(stored))) {
        }
        return ret;
      });
      return status == OB_SUCCESS ? emit() : status;
    });
  }
  return ret;
}

int seed_core_table_cells(const char *table, const ObArrayWrap<CoreTableCell> &cells)
{
  return store_core_cells(table, 0, cells, CoreCellWrite::Seed);
}

int write_core_table_cells(const char *table, int64_t row_id, const ObArrayWrap<CoreTableCell> &cells)
{
  return row_id <= 0 ? OB_INVALID_ARGUMENT : store_core_cells(table, row_id, cells, CoreCellWrite::Replace);
}

int with_catalog_write_transaction(const std::function<int(transaction::ObTxDesc &, int64_t)> &write)
{
  return with_core_transaction(false, write);
}

int parse_snapshot_gc_scn(const ObString &value, SCN &scn)
{
  uint64_t raw = 0;
  const int ret = table_access::decode_watermark(
      {reinterpret_cast<const uint8_t *>(value.ptr()), static_cast<size_t>(value.length())}, raw);
  return ret == OB_SUCCESS ? scn.convert_for_inner_table_field(raw) : ret;
}

static int read_catalog_snapshot(transaction::ObTxDesc &tx, int64_t deadline, transaction::ObTxReadSnapshot &snapshot)
{
  auto *transactions = query_transaction_service();
  if (transactions == nullptr) {
    return OB_NOT_INIT;
  }
  prepare_tx_for_statement(tx);
  return transactions->get_read_snapshot(tx, transaction::ObTxIsolationLevel::RC, deadline, snapshot);
}

int with_catalog_statement(transaction::ObTxDesc &tx, int64_t deadline,
    const std::function<int(table_access::EngineStatement &)> &work)
{
  auto snapshot_pin = table_access::reserve_storage_snapshot();
  transaction::ObTxReadSnapshot snapshot;
  int ret = read_catalog_snapshot(tx, deadline, snapshot);
  if (ret == OB_SUCCESS) {
    if (snapshot.version().is_valid() && !snapshot.version().is_min() && !snapshot.version().is_max()) {
      snapshot_pin->set_snapshot(snapshot.version().get_val_for_tx());
    }
    bool touched_storage = false;
    table_access::EngineStatement statement(
        tx, snapshot, deadline, touched_storage, table_access::EngineStatement::Snapshot::ReadCommitted);
    ret = work(statement);
  }
  return ret;
}

int publish_runtime_schema_version(transaction::ObTxDesc &tx, int64_t deadline, int64_t version)
{
  if (version <= 0) {
    return OB_INVALID_ARGUMENT;
  }
  return with_catalog_statement(tx, deadline, [&](table_access::EngineStatement &statement) {
    return table_access::advance_integer_cell(statement, "__all_global_stat", 1, "normal_schema_version", version);
  });
}

static int read_catalog_cells(const char *table, int64_t row_id, ObArrayWrap<CoreTableCell> &cells,
    bool schema_versions)
{
  return with_core_transaction(true, [&](transaction::ObTxDesc &tx, int64_t deadline) {
    int ret = OB_SUCCESS;
    ObArenaAllocator arena("CoreTableCells");
    ObTableSchema schema(&arena);
    ObSEArray<uint64_t, FIELD_COUNT> projection;
    ObSEArray<StoredCoreCell, 9> stored;
    transaction::ObTxReadSnapshot snapshot;
    for (int64_t i = 0; i < cells.count(); ++i) {
      if (OB_FAIL(stored.push_back(StoredCoreCell()))) {
        return ret;
      }
    }
    prepare_tx_for_statement(tx);
    auto *transactions = query_transaction_service();
    if ((!schema_versions && row_id <= 0) || OB_ISNULL(transactions)) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(get_core_projection(schema, projection))) {
    } else if (OB_FAIL(transactions->get_read_snapshot(tx, transaction::ObTxIsolationLevel::RC, deadline, snapshot))) {
    } else if (OB_FAIL(load_core_table_cells(table, row_id, cells, stored, tx, schema,
                   snapshot, projection, arena, deadline, schema_versions))) {
    } else if (schema_versions && row_id == 0) {
      ret = OB_EMPTY_RESULT;
    } else {
      int64_t present = 0;
      for (const auto &entry : stored) {
        present += entry.present && !entry.null_value;
      }
      if (!schema_versions && present == 0) {
        ret = OB_ENTRY_NOT_EXIST;
      } else if (present != cells.count()) {
        ret = schema_versions ? OB_ERR_NULL_VALUE : OB_INVALID_DATA;
      } else {
        for (int64_t i = 0; i < cells.count(); ++i) {
          cells.at(i).value = stored.at(i).value;
        }
      }
    }
    return ret;
  });
}

int read_core_table_cells(const char *table, int64_t row_id, ObArrayWrap<CoreTableCell> &cells)
{
  return read_catalog_cells(table, row_id, cells, false);
}

int read_global_schema_versions(ObArrayWrap<CoreTableCell> &cells)
{
  return cells.empty() ? OB_INVALID_ARGUMENT : read_catalog_cells("__all_global_stat", 0, cells, true);
}

int read_baseline_schema_version(int64_t &version)
{
  CoreTableCell cell{"baseline_schema_version", 0};
  ObArrayWrap<CoreTableCell> cells(&cell, 1);
  const int ret = read_global_schema_versions(cells);
  if (OB_SUCCESS == ret) {
    version = cell.value;
  }
  return ret;
}

int advance_baseline_schema_version(int64_t version)
{
  const CoreTableCell cell{"baseline_schema_version", version};
  return version < OB_INVALID_SCHEMA_VERSION ? OB_INVALID_ARGUMENT
      : store_core_cells("__all_global_stat", 1, ObArrayWrap<CoreTableCell>(&cell, 1), CoreCellWrite::PublishBaseline);
}
} // namespace oceanbase::share

namespace oceanbase::table_access
{
using namespace blocksstable;
using namespace common;
using namespace data_plane;
using namespace share;
using namespace share::schema;

int32_t read_freeze_bounds(uint64_t &latest_frozen, uint64_t &latest_pin) noexcept
{
  ObSnapshotInfo pin;
  int ret = read_latest_acquired_snapshot(pin);
  if (ret == OB_ENTRY_NOT_EXIST) {
    latest_pin = 0;
  } else if (ret == OB_SUCCESS) {
    latest_pin = pin.snapshot_scn_.get_val_for_inner_table_field();
  } else {
    return ret;
  }

  ObFreezeInfo latest;
  ret = read_latest_freeze_info(latest);
  if (ret == OB_SUCCESS) {
    latest_frozen = latest.frozen_scn_.get_val_for_inner_table_field();
  }
  return ret;
}

int32_t read_freeze_schema_version(uint64_t scn, int64_t &version) noexcept
{
  SCN snapshot;
  const int ret = snapshot.convert_for_inner_table_field(scn);
  return ret == OB_SUCCESS ? read_ddl_log_version(version, &snapshot) : ret;
}

int32_t write_core_history_cells(rust::Slice<const CoreHistoryCell> cells, int64_t rows_per_statement) noexcept
{
  if (cells.empty() || rows_per_statement <= 0) {
    return OB_INVALID_ARGUMENT;
  }
  ObArenaAllocator arena("CoreHistCells");
  ObArrayWrap<CoreTableBootstrapRow> rows;
  ObArray<int64_t> indexes;
  int ret = rows.allocate_array(arena, cells.size());
  if (OB_SUCC(ret)) {
    ret = indexes.reserve(cells.size());
  }
  for (size_t i = 0; OB_SUCC(ret) && i < cells.size(); ++i) {
    const auto &cell = cells[i];
    const auto &bytes = cell.value.value;
    // Empty bytes have a non-null pointer in the storage row.
    const char *value = bytes.empty() ? "" : reinterpret_cast<const char *>(bytes.data());
    rows.at(i) = {ObString(cell.table.size(), cell.table.data()), cell.row,
        ObString(cell.column.size(), cell.column.data()),
        cell.value.present ? ObString(bytes.size(), value) : ObString()};
    ret = indexes.push_back(i);
  }
  return ret == OB_SUCCESS ? insert_core_table_bootstrap_rows(rows, indexes, rows_per_statement) : ret;
}

struct EngineTransaction::State
{
  PhysicalCoreTransaction owner;
  transaction::ObTxReadSnapshot snapshot;
  transaction::ObTxSEQ savepoint;
  bool touched_storage = false;
  std::optional<rust::Box<SnapshotPin>> snapshot_pin;
  std::optional<EngineStatement> statement;
};

EngineTransaction::EngineTransaction(std::unique_ptr<State> state) : state_(std::move(state)) {}
EngineTransaction::~EngineTransaction() = default;

int32_t prepare_next_transaction_id(bool &ready) noexcept
{
  int ret = OB_SUCCESS;
  ready = false;
  transaction::ObIDService *service = nullptr;
  if (OB_FAIL(transaction::ObIDService::get_id_service(
      transaction::ObIDService::TransIDService, service))) {
  } else if (OB_ISNULL(service)) {
    ret = OB_NOT_INIT;
  } else {
    ret = service->prepare_next_number(0);
    ready = OB_SUCCESS == ret;
    if (OB_EAGAIN == ret) {
      ret = OB_SUCCESS;
    }
  }
  return ret;
}

std::unique_ptr<EngineTransaction> begin_transaction(bool read_only, int64_t deadline, int32_t &code) noexcept
{
  auto state = std::make_unique<EngineTransaction::State>();
  code = state->owner.start(read_only, deadline);
  if (code != OB_SUCCESS) {
    return nullptr;
  }
  auto tx = std::unique_ptr<EngineTransaction>(new EngineTransaction(std::move(state)));
  code = tx->refresh_statement();
  return code == OB_SUCCESS ? std::move(tx) : nullptr;
}

std::unique_ptr<EngineTransaction> begin_connected_transaction(
    uint32_t connection_id, int64_t timeout_us, int32_t &code) noexcept
{
  auto state = std::unique_ptr<EngineTransaction::State>(new (std::nothrow) EngineTransaction::State);
  if (!state) {
    code = OB_ALLOCATE_MEMORY_FAILED;
    return nullptr;
  }
  auto tx = std::unique_ptr<EngineTransaction>(new (std::nothrow) EngineTransaction(std::move(state)));
  if (!tx) {
    code = OB_ALLOCATE_MEMORY_FAILED;
    return nullptr;
  }
  code = tx->state_->owner.start_for_connection(connection_id, timeout_us);
  return code == OB_SUCCESS ? std::move(tx) : nullptr;
}

EngineStatement &EngineTransaction::statement() noexcept { return *state_->statement; }

int32_t EngineTransaction::refresh_statement() noexcept
{
  return refresh_statement_before(0);
}

int32_t EngineTransaction::refresh_statement_before(int64_t deadline) noexcept
{
  auto &state = *state_;
  state.statement.reset();
  state.snapshot_pin.emplace(reserve_storage_snapshot());
  state.snapshot.reset();
  state.touched_storage = false;
  auto &owner = state.owner;
  const int64_t effective_deadline = deadline > 0 ? std::min(deadline, owner.deadline()) : owner.deadline();
  const int ret = owner.read_snapshot(state.snapshot, effective_deadline);
  if (ret == OB_SUCCESS) {
    const auto &version = state.snapshot.version();
    if (version.is_valid() && !version.is_min() && !version.is_max()) {
      (*state.snapshot_pin)->set_snapshot(version.get_val_for_tx());
    }
    state.statement.emplace(owner.tx(), state.snapshot, effective_deadline, state.touched_storage);
  } else {
    state.snapshot_pin.reset();
  }
  return ret;
}

int32_t EngineTransaction::start_savepoint_statement(int64_t deadline) noexcept
{
  auto &state = *state_;
  int ret = refresh_statement_before(deadline);
  if (OB_SUCC(ret)) {
    ret = state.snapshot.is_valid() ? state.owner.create_savepoint(state.savepoint) : OB_ERR_UNEXPECTED;
  }
  if (OB_FAIL(ret)) {
    state.statement.reset();
    state.snapshot_pin.reset();
  }
  return ret;
}

int32_t EngineTransaction::finish_savepoint_statement(bool succeeded) noexcept
{
  auto &state = *state_;
  const int ret = !succeeded && state.touched_storage ? state.owner.rollback_to_savepoint(state.savepoint) : OB_SUCCESS;
  state.statement.reset();
  state.snapshot_pin.reset();
  return ret;
}

transaction::ObTxDesc *EngineTransaction::descriptor() const noexcept { return &state_->owner.tx(); }

int32_t install_transaction(TransactionSlot &slot, rust::Box<WriteTransaction> owner) noexcept
{
  if (slot.has_value()) {
    return OB_INIT_TWICE;
  }
  slot.emplace(std::move(owner));
  return OB_SUCCESS;
}

int32_t EngineTransaction::finish(bool commit) noexcept
{
  state_->statement.reset();
  state_->snapshot_pin.reset();
  return state_->owner.finish(commit);
}

namespace
{
int read_table_definition(uint64_t table_id, ObTableSchema &schema)
{
  switch (table_id) {
#define PHYSICAL_CATALOG_TABLE(id, constructor) case id: return ObInnerTableSchema::constructor(schema);
#include "share/inner_table/ob_inner_table_schema_misc.ipp"
#undef PHYSICAL_CATALOG_TABLE
    default: return OB_INVALID_ARGUMENT;
  }
}
} // namespace

uint64_t first_mapped_tablet_id() noexcept
{
  return ObTabletID::MIN_USER_TABLET_ID;
}

int32_t EngineStatement::create_savepoint(int64_t &savepoint) noexcept
{
  auto *service = query_transaction_service();
  transaction::ObTxSEQ sequence;
  const int ret = service == nullptr ? OB_NOT_INIT : service->create_in_txn_implicit_savepoint(tx_, sequence);
  if (ret == OB_SUCCESS) {
    savepoint = sequence.cast_to_int();
  }
  return ret;
}

int32_t EngineStatement::rollback_to_savepoint(int64_t savepoint) noexcept
{
  if (!touched_storage_) {
    return OB_SUCCESS;
  }
  auto *service = query_transaction_service();
  return service == nullptr ? OB_NOT_INIT : service->rollback_to_implicit_savepoint(
      tx_, transaction::ObTxSEQ::cast_from_int(savepoint), deadline_, true);
}

int32_t EngineStatement::renew_snapshot_for_retry(bool &renewed) noexcept
{
  renewed = false;
  if (scope_ == Snapshot::Fixed || (deadline_ > 0 && deadline_ < ObTimeUtility::current_time())) {
    return OB_SUCCESS;
  }
  snapshot_.reset();
  const int ret = read_catalog_snapshot(tx_, deadline_, snapshot_);
  if (ret == OB_SUCCESS) {
    touched_storage_ = false;
    renewed = true;
  }
  return ret;
}

int32_t EngineStatement::insert_catalog_rows(const CatalogRowBatch &batch, rust::Slice<const WriteProjection> targets) noexcept
{
  touched_storage_ = true;
  return write_projected_batch({tx_, snapshot_, deadline_}, batch, targets);
}

int32_t EngineStatement::insert_catalog_fields(rust::Slice<const CatalogLayout> layouts,
    rust::Slice<const WriteField> fields) noexcept
{
  if (layouts.empty() || fields.empty()) {
    return OB_INVALID_ARGUMENT;
  }
  ObSEArray<ObTableSchema, 4> definitions;
  for (const auto &layout : layouts) {
    ObTableSchema definition;
    int ret = read_table_definition(layout.table, definition);
    if (ret != OB_SUCCESS) {
      return ret;
    }
    definition.set_schema_version(layout.version);
    ret = definitions.push_back(definition);
    if (ret != OB_SUCCESS) {
      return ret;
    }
  }

  ObArenaAllocator arena("CatalogTuple");
  ObSEArray<BootstrapCatalogField, 72> values;
  for (const auto &field : fields) {
    char *name = static_cast<char *>(arena.alloc(field.name.size() + 1));
    if (name == nullptr) {
      return OB_ALLOCATE_MEMORY_FAILED;
    }
    MEMCPY(name, field.name.data(), field.name.size());
    name[field.name.size()] = '\0';
    ObObj value;
    switch (field.kind) {
      case CellKind::Null: value.set_null(); break;
      case CellKind::Integer: value.set_int(field.integer); break;
      case CellKind::Unsigned: value.set_uint64(field.unsigned_value); break;
      case CellKind::Timestamp: value.set_timestamp(field.integer); break;
      case CellKind::Bytes:
        if (field.bytes.size() > INT32_MAX) {
          return OB_INVALID_ARGUMENT;
        }
        value.set_varchar(reinterpret_cast<const char *>(field.bytes.data()),
            static_cast<int32_t>(field.bytes.size()));
        break;
      default: return OB_NOT_SUPPORTED;
    }
    const int ret = values.push_back({name, value});
    if (ret != OB_SUCCESS) {
      return ret;
    }
  }
  const BootstrapCatalogRow row{values.get_data(), values.count()};
  const ObArrayWrap<BootstrapCatalogRow> rows(&row, 1);
  ObSEArray<int64_t, 1> selection;
  const int ret = selection.push_back(0);
  return ret == OB_SUCCESS
      ? submit_catalog_rows(this, {definitions, definitions.at(0), rows, selection, 1})
      : ret;
}

int32_t EngineStatement::erase_catalog_prefix(rust::Slice<const CatalogLayout> layouts, int64_t prefix) noexcept
{
  if (layouts.empty() || prefix <= 0) {
    return OB_INVALID_ARGUMENT;
  }
  ObArenaAllocator arena("CatalogErase");
  ObSEArray<ObTableSchema, 4> schemas;
  int ret = OB_SUCCESS;
  for (const auto &layout : layouts) {
    ObTableSchema schema(&arena);
    if (OB_FAIL(read_table_definition(layout.table, schema))) {
      return ret;
    }
    schema.set_schema_version(layout.version);
    if (OB_FAIL(schemas.push_back(schema))) {
      return ret;
    }
  }

  const auto &source = schemas.at(0);
  const auto *key = source.get_rowkey_info().get_column(0);
  const auto *key_column = key == nullptr ? nullptr : source.get_column_schema(key->column_id_);
  if (key_column == nullptr || key_column->get_data_type() != ObIntType) {
    return OB_INVALID_ARGUMENT;
  }
  const int64_t width = source.get_rowkey_column_num();
  ObSEArray<ObObj, 4> first;
  ObSEArray<ObObj, 4> last;
  if (OB_FAIL(first.prepare_allocate(width)) || OB_FAIL(last.prepare_allocate(width))) {
    return ret;
  }
  first.at(0).set_int(prefix);
  last.at(0) = first.at(0);
  for (int64_t i = 1; i < width; ++i) {
    first.at(i).set_min_value();
    last.at(i).set_max_value();
  }
  ObNewRange range;
  range.table_id_ = source.get_table_id();
  range.start_key_.assign(first.get_data(), width);
  range.end_key_.assign(last.get_data(), width);
  range.border_flag_.set_inclusive_start();
  range.border_flag_.set_inclusive_end();

  using Projection = std::optional<PhysicalRowProjection>;
  std::unique_ptr<Projection[]> projections(new (std::nothrow) Projection[layouts.size()]);
  if (projections == nullptr) {
    return OB_ALLOCATE_MEMORY_FAILED;
  }
  for (int64_t i = 0; i < schemas.count(); ++i) {
    const auto &schema = schemas.at(i);
    auto &projection = projections[i].emplace(CoreTableStatement{tx_, snapshot_, deadline_}, schema, arena);
    ObSEArray<ObColDesc, 16> descriptors;
    if (OB_FAIL(schema.get_column_ids(descriptors))) {
      return ret;
    }
    for (const auto &descriptor : descriptors) {
      if (OB_FAIL(projection.columns.push_back(descriptor.col_id_))) {
        return ret;
      }
    }
    if (OB_FAIL(projection.row.init(arena, projection.columns.count()))
        || OB_FAIL(projection.writer.prepare(OB_CORE_SCHEMA_VERSION))) {
      return ret;
    }
  }

  const auto &columns = projections[0]->columns;
  return visit_catalog_rows(tx_, source, OB_CORE_SCHEMA_VERSION, OB_CORE_SCHEMA_VERSION,
      range, columns, snapshot_, arena, deadline_, [&](const ObStorageDatum *row) {
    for (int64_t i = schemas.count() - 1; i >= 0; --i) {
      auto &projection = *projections[i];
      for (int64_t j = 0; j < projection.columns.count(); ++j) {
        const auto id = projection.columns.at(j);
        int64_t source_slot = 0;
        while (source_slot < columns.count() && columns.at(source_slot) != id) {
          ++source_slot;
        }
        if (source_slot == columns.count()) {
          return OB_ERR_UNEXPECTED;
        }
        projection.row.storage_datums_[j] = row[source_slot];
      }
      touched_storage_ = true;
      const int code = projection.writer.erase(projection.row);
      if (code != OB_SUCCESS) {
        return code;
      }
    }
    return OB_SUCCESS;
  });
}

int32_t EngineStatement::register_catalog_change() noexcept
{
  auto *transactions = share::server_service<transaction::ObTransService>();
  const char signal = '\0';
  const int ret = transactions == nullptr ? OB_NOT_INIT : transactions->register_mds_into_tx(
      tx_, transaction::ObTxDataSourceType::DDL_TRANS, &signal, sizeof(signal));
  if (ret == OB_SUCCESS) {
    touched_storage_ = true;
  }
  return ret;
}

static int encode_write_field(const ObColumnSchemaV2 &column, const WriteField &field,
    ObArenaAllocator &arena, ObStorageDatum &datum)
{
  const auto type = column.get_data_type();
  if (field.kind == CellKind::Null) {
    datum.set_null();
  } else if ((field.kind == CellKind::Integer && type == ObIntType)
      || (field.kind == CellKind::Timestamp && type == ObTimestampType)) {
    datum.set_int(field.integer);
  } else if (field.kind == CellKind::Unsigned && type == ObUInt64Type) {
    datum.set_uint(field.unsigned_value);
  } else if (field.kind == CellKind::DecimalInteger && type == ObNumberType) {
    common::number::ObNumber number;
    const int ret = number.from(field.integer, arena);
    if (ret != OB_SUCCESS) {
      return ret;
    }
    datum.set_number(number);
  } else if (field.kind == CellKind::Bytes && field.bytes.size() <= INT32_MAX
      && (type == ObVarcharType || ob_is_text_tc(type))) {
    const ObString bytes(static_cast<int32_t>(field.bytes.size()), reinterpret_cast<const char *>(field.bytes.data()));
    if (type == ObVarcharType) {
      datum.set_string(bytes);
    } else {
      ObString packed;
      const int ret = lob_helper::pack_to_disk_inrow_lob(arena, bytes, packed);
      if (ret != OB_SUCCESS) {
        return ret;
      }
      // The storage insert can externalize the payload for this column's layout.
      datum.set_string(packed);
      datum.set_has_lob_header();
    }
  } else {
    return OB_NOT_SUPPORTED;
  }
  return OB_SUCCESS;
}

int32_t EngineStatement::insert_tuple(uint64_t table_id, int64_t version,
    rust::Slice<const WriteField> fields) noexcept
{
  return write_tuple(table_id, version, fields, TupleWrite::Insert);
}

int32_t EngineStatement::delete_tuple(uint64_t table_id, int64_t version,
    rust::Slice<const WriteField> fields) noexcept
{
  return write_tuple(table_id, version, fields, TupleWrite::Delete);
}

int32_t EngineStatement::write_tuple(uint64_t table_id, int64_t version,
    rust::Slice<const WriteField> fields, TupleWrite operation) noexcept
{
  if (version <= 0 || fields.empty()) {
    return OB_INVALID_ARGUMENT;
  }
  ObArenaAllocator arena(operation == TupleWrite::Insert ? "CatalogInsert" : "CatalogDelete");
  ObTableSchema schema(&arena);
  ObSEArray<ObColDesc, 16> descriptors;
  ObSEArray<uint64_t, 16> columns;
  ObDatumRow row;
  CoreTableRowWriter writer({tx_, snapshot_, deadline_}, schema, columns, arena);
  int ret = read_table_definition(table_id, schema);
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(schema.get_column_ids(descriptors))) {
  } else if (fields.size() != static_cast<size_t>(descriptors.count())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(row.init(arena, descriptors.count()))) {
  } else {
    schema.set_schema_version(version);
    for (int64_t i = 0; OB_SUCC(ret) && i < descriptors.count(); ++i) {
      const auto id = descriptors.at(i).col_id_;
      const auto *column = schema.get_column_schema(id);
      if (OB_ISNULL(column)) {
        return OB_ERR_UNEXPECTED;
      }
      const auto name = column->get_column_name_str();
      const auto field = std::find_if(fields.begin(), fields.end(), [&](const WriteField &f) {
        return f.name.size() == static_cast<size_t>(name.length()) && 0 == MEMCMP(f.name.data(), name.ptr(), name.length());
      });
      if (field == fields.end()) {
        return OB_INVALID_ARGUMENT;
      }
      if (OB_FAIL(encode_write_field(*column, *field, arena, row.storage_datums_[i]))) {
      } else {
        ret = columns.push_back(id);
      }
    }
    if (OB_SUCC(ret)) {
      ret = writer.prepare(OB_CORE_SCHEMA_VERSION);
    }
    if (OB_SUCC(ret)) {
      touched_storage_ = true;
      ret = operation == TupleWrite::Insert ? writer.insert(row) : writer.erase(row);
    }
  }
  return ret;
}

int32_t EngineStatement::update_tuple(uint64_t table_id, int64_t version, rust::Slice<const WriteField> before,
    rust::Slice<const WriteField> after, rust::Slice<const ColumnName> changed) noexcept
{
  if (version <= 0 || before.empty() || before.size() != after.size() || changed.empty()) {
    return OB_INVALID_ARGUMENT;
  }
  ObArenaAllocator arena("CatalogUpdate");
  ObTableSchema schema(&arena);
  ObSEArray<ObColDesc, 16> descriptors;
  ObSEArray<uint64_t, 16> columns;
  ObSEArray<uint64_t, 8> changed_columns;
  ObDatumRow old_row;
  ObDatumRow new_row;
  CoreTableRowWriter writer({tx_, snapshot_, deadline_}, schema, columns, arena, true);
  int ret = read_table_definition(table_id, schema);
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(schema.get_column_ids(descriptors))) {
  } else if (before.size() != static_cast<size_t>(descriptors.count())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(old_row.init(arena, descriptors.count()))) {
  } else if (OB_FAIL(new_row.init(arena, descriptors.count()))) {
  } else {
    schema.set_schema_version(version);
    for (int64_t i = 0; OB_SUCC(ret) && i < descriptors.count(); ++i) {
      const uint64_t id = descriptors.at(i).col_id_;
      const auto *column = schema.get_column_schema(id);
      if (column == nullptr) {
        return OB_ERR_UNEXPECTED;
      }
      const auto name = column->get_column_name_str();
      const rust::Str field_name(name.ptr(), name.length());
      const auto old_value = std::find_if(before.begin(), before.end(), [&](const WriteField &field) {
        return field.name == field_name;
      });
      if (old_value == before.end()) {
        return OB_INVALID_ARGUMENT;
      }
      const auto &new_value = after[old_value - before.begin()];
      const bool update = std::any_of(changed.begin(), changed.end(), [&](const ColumnName &field) {
        return field.name == field_name;
      });
      if (new_value.name != field_name || (update && column->is_rowkey_column())) {
        return OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(encode_write_field(*column, *old_value, arena, old_row.storage_datums_[i]))) {
      } else if (OB_FAIL(encode_write_field(*column, new_value, arena, new_row.storage_datums_[i]))) {
      } else if (OB_FAIL(columns.push_back(id))) {
      } else if (update) {
        ret = changed_columns.push_back(id);
      }
    }
    if (OB_SUCC(ret) && static_cast<size_t>(changed_columns.count()) != changed.size()) {
      ret = OB_INVALID_ARGUMENT;
    }
    if (OB_SUCC(ret)) {
      ret = writer.prepare(OB_CORE_SCHEMA_VERSION);
    }
    if (OB_SUCC(ret)) {
      touched_storage_ = true;
      ret = writer.update(old_row, new_row, changed_columns);
    }
  }
  return ret;
}

int32_t EngineStatement::lock_integer_keys(uint64_t table_id, int64_t schema_version, size_t width,
    rust::Slice<const int64_t> keys) noexcept
{
  ObArenaAllocator arena("InnerTableLock");
  ObTableSchema schema(&arena);
  ObSEArray<uint64_t, 4> columns;
  ObDatumRow key;
  CoreTableRowWriter writer({tx_, snapshot_, deadline_}, schema, columns, arena);
  int ret = read_table_definition(table_id, schema);
  if (OB_SUCC(ret)) {
    schema.set_schema_version(schema_version);
    if (schema_version <= 0 || width == 0 || width != static_cast<size_t>(schema.get_rowkey_column_num()) || keys.size() % width != 0) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(schema.get_rowkey_column_ids(columns))) {
    } else {
      for (const auto column_id : columns) {
        const auto *column = schema.get_column_schema(column_id);
        if (column == nullptr || column->get_data_type() != ObIntType) {
          return OB_INVALID_ARGUMENT;
        }
      }
      if (OB_FAIL(key.init(arena, width))) {
      } else if (OB_FAIL(writer.prepare(OB_CORE_SCHEMA_VERSION))) {
      } else {
        for (size_t offset = 0; OB_SUCC(ret) && offset < keys.size(); offset += width) {
          for (size_t i = 0; i < width; ++i) {
            key.storage_datums_[i].set_int(keys[offset + i]);
          }
          touched_storage_ = true;
          ret = writer.lock(key);
        }
      }
    }
  }
  return ret;
}

int32_t visit_rows(const EngineStatement &statement, uint64_t table_id,
    rust::Slice<const ColumnName> fields, const ReadKey &key, RowVisitor &visitor) noexcept
{
  ObArenaAllocator arena("InnerTableRead");
  ObTableSchema schema(&arena);
  ObSEArray<uint64_t, 8> columns;
  ObSEArray<ReadCell, 8> cells;
  ObSEArray<ObObjType, 8> types;
  ObNewRange range;
  ObSEArray<ObObj, 3> first;
  ObSEArray<ObObj, 3> last;
  int ret = read_table_definition(table_id, schema);
  range.table_id_ = schema.get_table_id();
  range.set_whole_range();
  if (OB_SUCC(ret) && key.kind != KeyKind::WholeTable) {
    const auto *pk = schema.get_rowkey_info().get_column(0);
    const auto *column = pk == nullptr ? nullptr : schema.get_column_schema(pk->column_id_);
    const bool prefix = key.kind == KeyKind::IntegerPrefix || key.kind == KeyKind::BytesPrefix;
    const bool pair = key.kind == KeyKind::IntegerPair;
    const int64_t width = schema.get_rowkey_column_num();
    if (column == nullptr || width < 1 || (!prefix && width != (pair ? 2 : 1))) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(first.prepare_allocate(width)) || OB_FAIL(last.prepare_allocate(width))) {
    } else if ((key.kind == KeyKind::IntegerPrefix || pair || key.kind == KeyKind::Integer)
               && column->get_data_type() == ObIntType) {
      first.at(0).set_int(key.integer);
    } else if ((key.kind == KeyKind::Bytes || key.kind == KeyKind::BytesPrefix)
               && column->get_data_type() == ObVarcharType && key.bytes.size() <= INT32_MAX) {
      first.at(0).set_varchar(ObString(static_cast<int32_t>(key.bytes.size()), reinterpret_cast<const char *>(key.bytes.data())));
      first.at(0).set_collation_type(column->get_collation_type());
    } else {
      ret = OB_INVALID_ARGUMENT;
    }
    if (OB_SUCC(ret)) {
      last.at(0) = first.at(0);
      if (pair) {
        const auto *second_key = schema.get_rowkey_info().get_column(1);
        const auto *second = second_key == nullptr ? nullptr : schema.get_column_schema(second_key->column_id_);
        if (second == nullptr || second->get_data_type() != ObIntType) {
          return OB_INVALID_ARGUMENT;
        }
        first.at(1).set_int(key.second_integer);
        last.at(1) = first.at(1);
      } else {
        for (int64_t i = 1; i < width; ++i) {
          first.at(i).set_min_value();
          last.at(i).set_max_value();
        }
      }
      range.start_key_.assign(first.get_data(), width);
      range.end_key_.assign(last.get_data(), width);
      range.border_flag_.set_inclusive_start();
      range.border_flag_.set_inclusive_end();
    }
  }
  for (size_t i = 0; OB_SUCC(ret) && i < fields.size(); ++i) {
    const auto name = fields[i].name;
    if (name.size() > INT32_MAX) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      const auto *column = schema.get_column_schema(ObString(static_cast<int32_t>(name.size()), name.data()));
      if (column == nullptr) {
        ret = OB_INVALID_ARGUMENT;
      } else if (column->get_data_type() != ObIntType && column->get_data_type() != ObTinyIntType
                 && column->get_data_type() != ObUInt64Type && column->get_data_type() != ObVarcharType
                 && !ob_is_text_tc(column->get_data_type()) && column->get_data_type() != ObTimestampType) {
        ret = OB_NOT_SUPPORTED;
      } else if (OB_FAIL(columns.push_back(column->get_column_id()))) {
      } else if (OB_FAIL(types.push_back(column->get_data_type()))) {
      } else if (OB_FAIL(cells.push_back(ReadCell{}))) {
      } else if (column->get_data_type() == ObVarcharType || ob_is_text_tc(column->get_data_type())) {
        cells.at(i).collation = ObCharset::collation_name(column->get_collation_type());
      }
    }
  }
  if (OB_SUCC(ret)) {
    bool done = false;
    ObArenaAllocator payloads("CatalogPayload");
    ret = visit_catalog_rows(statement.descriptor(), schema, OB_CORE_SCHEMA_VERSION, OB_CORE_SCHEMA_VERSION,
        range, columns, statement.snapshot(), arena, statement.deadline_micros(), [&](const ObStorageDatum *row) {
      payloads.reuse();
      for (int64_t i = 0; i < cells.count(); ++i) {
        auto &cell = cells.at(i);
        // Each borrowed field is valid only during this synchronous visit.
        cell.bytes = {};
        if (row[i].is_ext()) {
          cell.kind = CellKind::Extended;
        } else if (row[i].is_null()) {
          cell.kind = CellKind::Null;
        } else if (types.at(i) == ObIntType) {
          cell.kind = CellKind::Integer;
          cell.integer = row[i].get_int();
        } else if (types.at(i) == ObTinyIntType) {
          cell.kind = CellKind::Integer;
          cell.integer = row[i].get_tinyint();
        } else if (types.at(i) == ObUInt64Type) {
          cell.kind = CellKind::Unsigned;
          cell.unsigned_value = row[i].get_uint();
        } else if (types.at(i) == ObTimestampType) {
          cell.kind = CellKind::Timestamp;
          cell.integer = row[i].get_timestamp();
        } else {
          cell.kind = CellKind::Bytes;
          auto value = row[i].get_string();
          if (ob_is_text_tc(types.at(i)) && (row[i].has_lob_header() || row[i].is_outrow())) {
            auto *lob = share::server_service<ObILobReadService>();
            if (lob == nullptr) {
              return OB_NOT_INIT;
            }
            const auto *column = schema.get_column_schema(columns.at(i));
            const ObLobReadOptions options(*lob, statement.deadline_micros());
            const int code = lob_helper::read_real_string_data(
                &payloads, types.at(i), column->get_collation_type(), true, value, &options);
            if (code != OB_SUCCESS) {
              return code;
            }
          }
          cell.bytes = {reinterpret_cast<const uint8_t *>(value.ptr()), static_cast<size_t>(value.length())};
        }
      }
      return visitor.accept({cells.get_data(), static_cast<size_t>(cells.count())}, done);
    }, key.descending ? CatalogScanOrder::Reverse : CatalogScanOrder::Forward, &done);
  }
  return ret;
}

struct EngineCell::State
{
  State(transaction::ObTxDesc &tx, const transaction::ObTxReadSnapshot &snapshot, int64_t deadline, bool &touched)
      : writer({tx, snapshot, deadline}, schema, columns, arena), touched_storage(touched) {}
  ObArenaAllocator arena{"CoreCellLock"};
  ObTableSchema schema{&arena};
  ObSEArray<uint64_t, FIELD_COUNT> columns;
  int64_t slots[FIELD_COUNT]{};
  ObDatumRow row;
  CoreTableRowWriter writer;
  bool &touched_storage;
  bool present = false;
};

EngineCell::EngineCell(std::unique_ptr<State> state) : state_(std::move(state)) {}
EngineCell::~EngineCell() = default;

std::unique_ptr<EngineCell> EngineStatement::lock_unique_cell(rust::Str table, rust::Str column, int32_t &ret) noexcept
{
  return open_cell(table, 0, column, Lookup::LockUnique, ret);
}

std::unique_ptr<EngineCell> EngineStatement::find_cell(
    rust::Str table, int64_t row_id, rust::Str column, int32_t &ret) noexcept
{
  if (row_id <= 0) {
    ret = OB_INVALID_ARGUMENT;
    return nullptr;
  }
  return open_cell(table, row_id, column, Lookup::Find, ret);
}

std::unique_ptr<EngineCell> EngineStatement::lock_cell(rust::Str table, int64_t row_id, rust::Str column, int32_t &ret) noexcept
{
  return open_cell(table, row_id, column, Lookup::Lock, ret);
}

std::unique_ptr<EngineCell> EngineStatement::open_cell(rust::Str table, int64_t row_id, rust::Str column, Lookup lookup, int32_t &ret) noexcept
{
  ret = OB_SUCCESS;
  if (table.size() > INT32_MAX || column.size() > INT32_MAX || table.empty() || column.empty()) {
    ret = OB_INVALID_ARGUMENT;
    return nullptr;
  }
  const ObString table_name(static_cast<int32_t>(table.size()), table.data());
  const ObString column_name(static_cast<int32_t>(column.size()), column.data());
  auto state = std::make_unique<EngineCell::State>(tx_, snapshot_, deadline_, touched_storage_);
  ObSEArray<uint64_t, FIELD_COUNT> projection;
  auto &s = *state;
  const bool lock_unique = lookup == Lookup::LockUnique;
  if (OB_FAIL(get_core_projection(s.schema, projection))) {
  } else if (OB_FAIL(get_write_layout(s.schema, projection, s.columns, s.slots))) {
  } else if (OB_FAIL(s.row.init(s.arena, FIELD_COUNT))) {
  } else {
    const auto collation = s.schema.get_column_schema(projection.at(COLUMN_NAME))->get_collation_type();
    ret = visit_core_cells(table_name, row_id, tx_, s.schema, snapshot_, projection, s.arena, deadline_,
        [&](const ObStorageDatum *fields) {
      const ObString name = fields[COLUMN_NAME].get_string();
      const bool matches = lock_unique
          ? ObCharset::strcmpsp(collation, name.ptr(), name.length(), column_name.ptr(), column_name.length(), false) == 0
          : name == column_name;
      if (!matches) {
        return OB_SUCCESS;
      }
      if (s.present) {
        return OB_ERR_UNEXPECTED;
      }
      s.present = true;
      for (int i = 0; i < FIELD_COUNT; ++i) {
        const int copied = s.row.storage_datums_[s.slots[i]].deep_copy(fields[i], s.arena);
        if (copied != OB_SUCCESS) {
          return copied;
        }
      }
      return OB_SUCCESS;
    }, lock_unique ? nullptr : &column_name);
  }
  if (ret != OB_SUCCESS) {
    return nullptr;
  }
  if (s.schema.get_rowkey_column_num() != 3 || s.slots[TABLE_NAME] != 0 || s.slots[ROW_ID] != 1 || s.slots[COLUMN_NAME] != 2) {
    ret = OB_ERR_UNEXPECTED;
  } else if (lookup != Lookup::Find && !s.present) {
    ret = OB_ITER_END;
  } else if (OB_FAIL(s.writer.prepare(OB_CORE_SCHEMA_VERSION))) {
  } else if (!s.present) {
    ObString table_copy;
    ObString column_copy;
    if (OB_FAIL(ob_write_string(s.arena, table_name, table_copy))) {
    } else if (OB_FAIL(ob_write_string(s.arena, column_name, column_copy))) {
    } else {
      s.row.storage_datums_[0].set_string(table_copy);
      s.row.storage_datums_[1].set_int(row_id);
      s.row.storage_datums_[2].set_string(column_copy);
    }
  }
  if (ret != OB_SUCCESS) {
    return nullptr;
  }
  auto cell = std::unique_ptr<EngineCell>(new EngineCell(std::move(state)));
  if (lookup != Lookup::Find) {
    ret = cell->lock_for_update();
  }
  return ret == OB_SUCCESS ? std::move(cell) : nullptr;
}

bool EngineCell::present() const noexcept { return state_->present; }

bool EngineCell::value_is_null() const noexcept
{
  return state_->row.storage_datums_[state_->slots[CELL_VALUE]].is_null();
}

rust::Slice<const uint8_t> EngineCell::value_bytes() const noexcept
{
  const auto value = state_->row.storage_datums_[state_->slots[CELL_VALUE]].get_string();
  return {reinterpret_cast<const uint8_t *>(value.ptr()), static_cast<size_t>(value.length())};
}

int32_t EngineCell::lock_for_update() noexcept
{
  auto &s = *state_;
  if (!s.present) {
    return OB_ITER_END;
  }
  ObDatumRow key;
  const int ret = key.init(s.arena, 3);
  if (ret != OB_SUCCESS) {
    return ret;
  }
  for (int i = 0; i < 3; ++i) {
    key.storage_datums_[i] = s.row.storage_datums_[i];
  }
  s.touched_storage = true;
  return s.writer.lock(key);
}

int32_t EngineCell::replace_bytes(rust::Slice<const uint8_t> value) noexcept
{
  if (value.size() > INT32_MAX) {
    return OB_INVALID_ARGUMENT;
  }
  auto &s = *state_;
  s.row.storage_datums_[s.slots[CELL_VALUE]].set_string(
      ObString(static_cast<int32_t>(value.size()), reinterpret_cast<const char *>(value.data())));
  const int64_t now = ObTimeUtility::current_time();
  s.row.storage_datums_[s.slots[MODIFIED]].set_int(now);
  s.touched_storage = true;
  if (s.present) {
    return s.writer.put(s.row);
  }
  s.row.storage_datums_[s.slots[CREATED]].set_int(now);
  return s.writer.insert(s.row);
}
} // namespace oceanbase::table_access
