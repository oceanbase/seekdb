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

#include "rust/sql_binding.h"

#include <algorithm>
#include <charconv>
#include <new>
#include "data_plane/access/ob_dml_table_plan.h"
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
#include "lib/allocator/page_arena.h"
#include "lib/time/ob_time_utility.h"
#include "query/engine/basic/ob_pushdown_filter.h"
#include "share/rc/ob_server_runtime.h"
#include "share/schema/ob_column_schema.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "share/schema/ob_table_schema.h"

namespace oceanbase::sql::binding
{
using namespace blocksstable;
using namespace common;
using namespace data_plane;
using namespace share::schema;
using namespace transaction;

struct NativeTransaction::State
{
  struct Statement
  {
    ObTxReadSnapshot snapshot;
    ObTxSEQ savepoint;
    bool touched_storage = false;
  };

  ObITransactionService *service = nullptr;
  ObTxDesc *descriptor = nullptr;
  ObTxParam options;
  int64_t deadline = 0;
  bool started = false;
  bool unusable = false;
  std::unique_ptr<Statement> statement;
};

struct NativeScanRow::State
{
  ObArenaAllocator arena{ObMemAttr("NativeSqlScan")};
  ObTableParam table_param{arena};
  storage::ObTableScanParam scan;
  ObStorageDatum key_value;
  ObSEArray<storage::DatumLookupKey, 1> keys;
  ObITabletScan *service = nullptr;
  ObNewRowIterator *iterator = nullptr;
  const ObDatumRow *row = nullptr;

  ~State()
  {
    if (nullptr != iterator) {
      service->revert_scan_iter(iterator);
    }
  }
};

namespace
{
struct RowSchema
{
  const ObTableSchema *table = nullptr;
  const ObColumnSchemaV2 *key = nullptr;
  const ObColumnSchemaV2 *payload = nullptr;
  ObSEArray<uint64_t, 2> columns;
};

int load_row_schema(
    ObSchemaGetterGuard &guard, uint64_t table_id, int64_t catalog_version,
    int64_t table_version, int64_t key_value, RowSchema &out)
{
  int ret = OB_SUCCESS;
  int64_t current_version = 0;
  uint64_t key_id = OB_INVALID_ID;
  if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(guard))) {
  } else if (OB_FAIL(guard.get_schema_version(current_version))) {
  } else if (current_version != catalog_version) {
    ret = OB_SCHEMA_EAGAIN;
  } else if (OB_FAIL(guard.get_table_schema(table_id, out.table))) {
  } else if (nullptr == out.table || out.table->get_schema_version() != table_version) {
    ret = OB_SCHEMA_EAGAIN;
  } else if (!out.table->is_user_table() || out.table->get_rowkey_column_num() != 1
      || out.table->get_column_count() != 2) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(out.table->get_rowkey_info().get_column_id(0, key_id))) {
  } else {
    out.key = out.table->get_column_schema(key_id);
    out.payload = out.table->get_column_schema_by_idx(0);
    if (out.payload == out.key) {
      out.payload = out.table->get_column_schema_by_idx(1);
    }
    if (nullptr == out.key || nullptr == out.payload) {
      ret = OB_ERR_UNEXPECTED;
    } else if ((out.key->get_data_type() != ObIntType && out.key->get_data_type() != ObInt32Type)
        || !out.key->is_user_visible_column() || out.key->is_autoincrement()
        || out.key->is_generated_column() || !out.payload->is_user_visible_column()
        || out.payload->is_generated_column() || out.payload->get_data_type() != ObVarcharType
        || out.payload->get_collation_type() != CS_TYPE_BINARY) {
      ret = OB_NOT_SUPPORTED;
    } else if (out.key->get_data_type() == ObInt32Type && (key_value < INT32_MIN || key_value > INT32_MAX)) {
      ret = OB_DATA_OUT_OF_RANGE;
    } else if (OB_FAIL(out.columns.push_back(key_id))) {
    } else if (OB_FAIL(out.columns.push_back(out.payload->get_column_id()))) {
    }
  }
  return ret;
}

const uint8_t EMPTY_PAYLOAD = 0;

int configure_scan_column(const NativeStorageColumn &column, ObColumnParam &param)
{
  ObObjMeta type;
  switch (column.data_type) {
    case NativeColumnType::Signed32: type.set_int32(); break;
    case NativeColumnType::Signed64: type.set_int(); break;
    case NativeColumnType::Varbinary:
      type.set_varchar();
      type.set_collation_type(CS_TYPE_BINARY);
      type.set_collation_level(CS_LEVEL_IMPLICIT);
      break;
    default: return OB_INVALID_ARGUMENT;
  }
  if (column.id > UINT32_MAX || column.size > INT32_MAX) {
    return OB_INVALID_ARGUMENT;
  }
  ObAccuracy accuracy;
  if (column.data_type == NativeColumnType::Varbinary) {
    accuracy.set_length(column.size);
  } else {
    accuracy.set_scale(column.scale);
  }
  accuracy.set_precision(column.precision);
  param.set_column_id(column.id);
  param.set_meta_type(type);
  param.set_accuracy(accuracy);
  param.set_column_order(column.descending ? DESC : ASC);
  param.set_nullable_for_read(column.nullable_for_read);
  param.set_nullable_for_write(column.nullable_for_write);

  ObObj original;
  original.set_null();
  if (column.has_original_default) {
    const auto &bytes = column.original_default;
    const auto *data = reinterpret_cast<const char *>(bytes.empty() ? &EMPTY_PAYLOAD : bytes.data());
    if (column.data_type == NativeColumnType::Varbinary) {
      original.set_varchar(data, bytes.size());
      original.set_collation_type(CS_TYPE_BINARY);
    } else if (column.data_type == NativeColumnType::Signed32) {
      int32_t value = 0;
      const auto parsed = std::from_chars(data, data + bytes.size(), value);
      if (parsed.ec != std::errc{} || parsed.ptr != data + bytes.size()) {
        return OB_ERR_UNEXPECTED;
      }
      original.set_int32(value);
    } else {
      int64_t value = 0;
      const auto parsed = std::from_chars(data, data + bytes.size(), value);
      if (parsed.ec != std::errc{} || parsed.ptr != data + bytes.size()) {
        return OB_ERR_UNEXPECTED;
      }
      original.set_int(value);
    }
  }
  return param.set_orig_default_value(original);
}

class UpdateRows final : public ObDatumRowIterator
{
public:
  UpdateRows(ObDatumRow &before, ObDatumRow &after) : rows_{&before, &after} {}

  int get_next_row(ObDatumRow *&row) override
  {
    if (position_ == 2) {
      return OB_ITER_END;
    }
    row = rows_[position_++];
    return OB_SUCCESS;
  }

private:
  ObDatumRow *rows_[2];
  size_t position_ = 0;
};
} // namespace

NativeTransaction::NativeTransaction(std::unique_ptr<State> state) noexcept
    : state_(std::move(state))
{
}

NativeTransaction::~NativeTransaction()
{
  rollback();
}

std::unique_ptr<NativeTransaction> start_native_transaction(
    uint32_t connection_id, int64_t timeout_us, int32_t &code) noexcept
{
  auto state = std::unique_ptr<NativeTransaction::State>(new (std::nothrow) NativeTransaction::State);
  if (!state) {
    code = OB_ALLOCATE_MEMORY_FAILED;
    return nullptr;
  }
  auto transaction = std::unique_ptr<NativeTransaction>(new (std::nothrow) NativeTransaction(std::move(state)));
  if (!transaction) {
    code = OB_ALLOCATE_MEMORY_FAILED;
    return nullptr;
  }
  auto &tx = *transaction->state_;
  tx.service = query_transaction_service();
  const int64_t now = ObTimeUtility::current_time();
  if (nullptr == tx.service) {
    code = OB_NOT_INIT;
  } else if (timeout_us <= 0 || timeout_us > INT64_MAX - now) {
    code = OB_INVALID_ARGUMENT;
  } else {
    tx.deadline = now + timeout_us;
    tx.options.timeout_us_ = timeout_us;
    code = tx.service->acquire_tx(tx.descriptor, connection_id);
    if (OB_SUCCESS == code) {
      code = tx.service->start_tx(*tx.descriptor, tx.options);
      tx.started = OB_SUCCESS == code;
    }
  }
  return OB_SUCCESS == code ? std::move(transaction) : nullptr;
}

int32_t NativeTransaction::start_statement() noexcept
{
  auto &tx = *state_;
  if (!tx.started || tx.unusable || tx.statement) {
    return OB_STATE_NOT_MATCH;
  }
  auto statement = std::unique_ptr<State::Statement>(new (std::nothrow) State::Statement);
  if (!statement) {
    return OB_ALLOCATE_MEMORY_FAILED;
  }
  prepare_tx_for_statement(*tx.descriptor);
  int ret = tx.service->get_read_snapshot(*tx.descriptor, ObTxIsolationLevel::RC,
      tx.deadline, statement->snapshot);
  if (OB_SUCC(ret) && !statement->snapshot.is_valid()) {
    ret = OB_ERR_UNEXPECTED;
  }
  if (OB_SUCC(ret)) {
    ret = tx.service->create_implicit_savepoint(*tx.descriptor, tx.options, statement->savepoint, true);
  }
  if (OB_SUCC(ret)) {
    tx.statement = std::move(statement);
  }
  return ret;
}

int32_t NativeTransaction::finish_statement(bool succeeded) noexcept
{
  auto &tx = *state_;
  if (!tx.statement) {
    return OB_STATE_NOT_MATCH;
  }
  int ret = OB_SUCCESS;
  if (!succeeded && tx.statement->touched_storage) {
    ret = tx.service->rollback_to_implicit_savepoint(
        *tx.descriptor, tx.statement->savepoint, tx.deadline, true);
    tx.unusable = OB_SUCCESS != ret;
  }
  tx.statement.reset();
  return ret;
}

int32_t NativeTransaction::commit() noexcept
{
  auto &tx = *state_;
  if (!tx.started || tx.unusable || tx.statement) {
    return OB_STATE_NOT_MATCH;
  }
  return finish(true);
}

int32_t NativeTransaction::rollback() noexcept
{
  return finish(false);
}

int32_t NativeTransaction::finish(bool commit) noexcept
{
  auto &tx = *state_;
  tx.statement.reset();
  int ret = OB_SUCCESS;
  if (nullptr != tx.descriptor) {
    if (tx.started) {
      ret = commit ? tx.service->commit_tx(*tx.descriptor, tx.deadline)
                   : tx.service->rollback_tx(*tx.descriptor, tx.deadline);
    }
    const int released = tx.service->release_tx(*tx.descriptor);
    if (OB_SUCCESS == ret) {
      ret = released;
    }
    tx.descriptor = nullptr;
    tx.started = false;
  }
  return ret;
}

int32_t NativeTransaction::insert(uint64_t table_id, int64_t catalog_version,
    int64_t table_version, int64_t key, bool has_payload, rust::Slice<const uint8_t> payload) noexcept
{
  int64_t matched = 0;
  bool changed = false;
  return write_payload(table_id, catalog_version, table_version, key, has_payload, payload,
      false, matched, changed);
}

int32_t NativeTransaction::update(uint64_t table_id, int64_t catalog_version,
    int64_t table_version, int64_t key, bool has_payload, rust::Slice<const uint8_t> payload,
    int64_t &matched, bool &changed) noexcept
{
  return write_payload(table_id, catalog_version, table_version, key, has_payload, payload,
      true, matched, changed);
}

int32_t NativeTransaction::write_payload(uint64_t table_id, int64_t catalog_version,
    int64_t table_version, int64_t key, bool has_payload, rust::Slice<const uint8_t> payload,
    bool updating, int64_t &matched, bool &changed) noexcept
{
  auto &tx = *state_;
  matched = 0;
  changed = false;
  if (!tx.statement || tx.unusable) {
    return OB_STATE_NOT_MATCH;
  }
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard guard;
  RowSchema schema;
  ObArenaAllocator arena(ObMemAttr("NativeSqlWrite"));
  ObDmlTablePlan plan(arena);
  ObWriteContext write_context;
  ObDmlExecution execution;
  ObDatumRow row;
  ObDatumRow before;
  ObSEArray<uint64_t, 1> updated_columns;
  concurrent_control::ObWriteFlag write_flag;
  auto *write_service = share::server_service<ObIWriteContextService>();
  auto *dml = share::server_service<ObIDmlService>();
  if (nullptr == write_service || nullptr == dml) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(load_row_schema(guard, table_id, catalog_version, table_version, key, schema))) {
  } else if (updating) {
    auto scan_state = std::unique_ptr<NativeScanRow::State>(new (std::nothrow) NativeScanRow::State);
    if (!scan_state) {
      return OB_ALLOCATE_MEMORY_FAILED;
    }
    if (OB_FAIL(scan_state->scan.column_ids_.assign(schema.columns))) {
      return ret;
    }
    if (OB_FAIL(scan_state->table_param.convert(*schema.table, schema.columns, ObStoragePushdownFlag()))) {
      return ret;
    }
    auto existing = scan_row(std::move(scan_state), table_id, schema.table->get_tablet_id().id(),
        catalog_version, table_version, key, ret);
    if (!existing) {
      return ret;
    }
    if (OB_FAIL(before.init(arena, schema.columns.count()))) {
    } else if (OB_FAIL(before.deep_copy(*existing->state_->row, arena))) {
    } else if (OB_FAIL(updated_columns.push_back(schema.payload->get_column_id()))) {
    } else {
      const auto previous = existing->payload();
      const bool had_payload = !existing->payload_is_null();
      changed = has_payload != had_payload
          || (has_payload && !std::equal(previous.begin(), previous.end(), payload.begin(), payload.end()));
    }
  }
  if (OB_FAIL(ret)) {
  } else if (!has_payload && !schema.payload->is_nullable()) {
    ret = OB_BAD_NULL_ERROR;
  } else if (has_payload && payload.size() > static_cast<size_t>(schema.payload->get_data_length())) {
    ret = OB_ERR_DATA_TOO_LONG;
  } else if (OB_FAIL(plan.build(schema.table, catalog_version, schema.columns))) {
  } else if (OB_FAIL(row.init(arena, 2))) {
  } else if (OB_FAIL(write_service->acquire_write_context(tx.deadline, *tx.descriptor,
          tx.statement->snapshot, 0, write_flag, write_context))) {
  } else {
    ObDmlWriteSpec spec;
    spec.timeout_ = tx.deadline;
    spec.schema_version_ = table_version;
    if (OB_FAIL(dml->prepare_execution(spec, plan, tx.statement->snapshot, arena,
            write_context, write_flag, execution))) {
    } else {
      row.row_flag_.set_flag(updating ? ObDmlFlag::DF_UPDATE : ObDmlFlag::DF_INSERT);
      row.storage_datums_[0].set_int(key);
      if (!has_payload) {
        row.storage_datums_[1].set_null();
      } else {
        const auto *data = payload.empty() ? &EMPTY_PAYLOAD : payload.data();
        row.storage_datums_[1].set_string(reinterpret_cast<const char *>(data), payload.size());
      }
      int64_t affected = 0;
      tx.statement->touched_storage = true;
      if (updating) {
        UpdateRows rows(before, row);
        ret = dml->update_rows(schema.table->get_tablet_id(), *tx.descriptor,
            execution, schema.columns, updated_columns, &rows, affected);
      } else {
        ObSingleDatumRowIteratorWrapper rows(&row);
        ret = dml->insert_rows(schema.table->get_tablet_id(), *tx.descriptor,
            execution, schema.columns, &rows, affected);
      }
      if (OB_SUCC(ret) && affected != 1) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_SUCC(ret)) {
        matched = 1;
        changed = !updating || changed;
      }
    }
  }
  return ret;
}

NativeScanRow::NativeScanRow(std::unique_ptr<State> state) noexcept
    : state_(std::move(state))
{
}

NativeScanRow::~NativeScanRow() = default;

int64_t NativeScanRow::key() const noexcept
{
  return state_->row->storage_datums_[0].get_int();
}

bool NativeScanRow::payload_is_null() const noexcept
{
  return state_->row->storage_datums_[1].is_null();
}

rust::Slice<const uint8_t> NativeScanRow::payload() const noexcept
{
  if (payload_is_null()) {
    return {&EMPTY_PAYLOAD, 0};
  }
  const ObString data = state_->row->storage_datums_[1].get_string();
  const auto *bytes = data.empty() ? &EMPTY_PAYLOAD : reinterpret_cast<const uint8_t *>(data.ptr());
  return {bytes, static_cast<size_t>(data.length())};
}

std::unique_ptr<NativeScanRow> NativeTransaction::get(uint64_t table_id, int64_t catalog_version,
    int64_t table_version, uint64_t tablet_id, const NativePointLayout &layout,
    int64_t key, int32_t &code) noexcept
{
  const auto &tx = *state_;
  if (!tx.statement || tx.unusable) {
    code = OB_STATE_NOT_MATCH;
    return nullptr;
  }
  if (layout.key.data_type == NativeColumnType::Signed32 && (key < INT32_MIN || key > INT32_MAX)) {
    code = OB_DATA_OUT_OF_RANGE;
    return nullptr;
  }
  NativeCatalogStamp stamp{};
  code = native_catalog_stamp(stamp);
  if (OB_SUCCESS != code) {
    return nullptr;
  }
  if (stamp.version != catalog_version) {
    code = OB_SCHEMA_EAGAIN;
    return nullptr;
  }

  auto state = std::unique_ptr<NativeScanRow::State>(new (std::nothrow) NativeScanRow::State);
  if (!state) {
    code = OB_ALLOCATE_MEMORY_FAILED;
    return nullptr;
  }
  ObSEArray<ObColumnParam *, 2> params;
  ObSEArray<ObColExtend, 2> extensions;
  int ret = OB_SUCCESS;
  for (const auto *column : {&layout.key, &layout.payload}) {
    ObColumnParam *param = nullptr;
    ObColExtend extension;
    extension.skip_index_attr_.set_column_attr(column->skip_index_attr);
    if (OB_FAIL(ObTableParam::alloc_column(state->arena, param))) {
      break;
    } else if (OB_FAIL(configure_scan_column(*column, *param))) {
      break;
    } else if (OB_FAIL(params.push_back(param))) {
      break;
    } else if (OB_FAIL(extensions.push_back(extension))) {
      break;
    } else if (OB_FAIL(state->scan.column_ids_.push_back(column->id))) {
      break;
    }
  }
  if (OB_FAIL(ret)) {
    code = ret;
    return nullptr;
  }
  if (OB_FAIL(state->table_param.init_full_row_projection(table_id, 1, params, extensions))) {
    code = ret;
    return nullptr;
  }
  return scan_row(std::move(state), table_id, tablet_id, catalog_version, table_version, key, code);
}

std::unique_ptr<NativeScanRow> NativeTransaction::scan_row(std::unique_ptr<NativeScanRow::State> state,
    uint64_t table_id, uint64_t tablet_id, int64_t catalog_version, int64_t table_version,
    int64_t key, int32_t &code) noexcept
{
  const auto &tx = *state_;
  int ret = OB_SUCCESS;
  ObDatumRow *row = nullptr;
  state->service = share::server_service<ObITabletScan>();
  if (nullptr == state->service) {
    ret = OB_NOT_INIT;
  } else {
    auto &scan = state->scan;
    scan.tablet_id_ = ObTabletID(tablet_id);
    scan.index_id_ = table_id;
    scan.is_get_ = true;
    scan.timeout_ = tx.deadline;
    scan.schema_version_ = table_version;
    scan.runtime_schema_version_ = catalog_version;
    scan.allocator_ = &state->arena;
    scan.scan_allocator_ = &state->arena;
    scan.table_param_ = &state->table_param;
    scan.reserved_cell_count_ = 2;
    scan.tx_id_ = tx_desc_id(tx.descriptor);
    scan.tx_seq_base_ = tx_desc_seq_base(tx.descriptor);
    state->key_value.set_int(key);
    const storage::DatumLookupKey lookup{&state->key_value, 1, 0};
    scan.datum_lookup_keys_ = &state->keys;
    if (OB_FAIL(state->keys.push_back(lookup))) {
    } else if (OB_FAIL(scan.snapshot_.assign(tx.statement->snapshot))) {
    } else if (OB_FAIL(state->service->table_scan(scan, state->iterator))) {
    } else if (OB_FAIL(table_scan_next_datum_row(state->iterator, row))) {
    } else if (nullptr == row || row->get_column_count() != scan.column_ids_.count()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      state->row = row;
    }
  }
  std::unique_ptr<NativeScanRow> result;
  if (OB_ITER_END == ret) {
    ret = OB_SUCCESS;
  } else if (OB_SUCC(ret)) {
    result.reset(new (std::nothrow) NativeScanRow(std::move(state)));
    if (!result) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
  }
  code = ret;
  return result;
}
} // namespace oceanbase::sql::binding
