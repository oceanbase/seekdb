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

#include "rust/native_sql.h"
#include "rust/catalog/table-access/include/engine.h"

#include <charconv>
#include <cstring>
#include <new>
#include "common/timezone/ob_time_convert.h"
#include "data_plane/access/ob_dml_table_plan.h"
#include "data_plane/access/ob_table_param.h"
#include "data_plane/access/ob_table_scan_access.h"
#include "data_plane/access/ob_table_scan_param.h"
#include "data_plane/access/ob_tablet_scan.h"
#include "data_plane/blocksstable/ob_datum_row.h"
#include "data_plane/blocksstable/ob_datum_row_iterator.h"
#include "data_plane/ob_i_dml_service.h"
#include "data_plane/ob_i_write_context_service.h"
#include "data_plane/transaction/ob_tx_desc_access.h"
#include "data_plane/transaction/ob_tx_read_snapshot.h"
#include "data_plane/transaction/ob_tx_options.h"
#include "data_plane/tablelock/ob_table_lock.h"
#include "lib/time/ob_time_utility.h"
#include "lib/allocator/page_arena.h"
#include "share/rc/ob_server_runtime.h"

namespace oceanbase::sql::binding
{
using namespace blocksstable;
using namespace common;
using namespace data_plane;
using namespace share::schema;
using namespace transaction;

struct NativeScanRow::State
{
  ObArenaAllocator arena{ObMemAttr("NativeSqlScan")};
  ObTableParam table_param{arena};
  storage::ObTableScanParam scan;
  ObStorageDatum key_value;
  ObSEArray<storage::DatumLookupKey, 1> keys;
  ObObj primary_bounds[2];
  ObStorageDatum range_start[2];
  ObStorageDatum range_end[2];
  storage::DatumScanRange datum_range;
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

int native_storage_meta(NativeColumnType kind, ObObjMeta &type) noexcept
{
  switch (kind) {
    case NativeColumnType::Signed8: type.set_tinyint(); break;
    case NativeColumnType::Signed16: type.set_smallint(); break;
    case NativeColumnType::Signed24: type.set_mediumint(); break;
    case NativeColumnType::Signed32: type.set_int32(); break;
    case NativeColumnType::Signed64: type.set_int(); break;
    case NativeColumnType::Timestamp: type.set_timestamp(); break;
    case NativeColumnType::MysqlDateTime: type.set_mysql_datetime(); break;
    case NativeColumnType::Varbinary:
      type.set_varchar();
      type.set_collation_type(CS_TYPE_BINARY);
      type.set_collation_level(CS_LEVEL_IMPLICIT);
      break;
    case NativeColumnType::Utf8mb4GeneralCi:
    case NativeColumnType::Utf8mb4CharGeneralCi:
      if (kind == NativeColumnType::Utf8mb4CharGeneralCi) {
        type.set_char();
      } else {
        type.set_varchar();
      }
      type.set_collation_type(CS_TYPE_UTF8MB4_GENERAL_CI);
      type.set_collation_level(CS_LEVEL_IMPLICIT);
      break;
    default: return OB_INVALID_ARGUMENT;
  }
  return OB_SUCCESS;
}

int32_t mysql_datetime_epoch(int64_t storage, int64_t &epoch) noexcept
{
  return ObTimeConverter::mdatetime_to_datetime(ObMySQLDateTime(storage), epoch, ObDateSqlMode());
}

static int encode_native_integer(NativeColumnType kind, int64_t value, ObObj &out)
{
  switch (kind) {
    case NativeColumnType::Signed8:
      if (value < INT8_MIN || value > INT8_MAX) { return OB_DATA_OUT_OF_RANGE; }
      out.set_tinyint(static_cast<int8_t>(value));
      break;
    case NativeColumnType::Signed16:
      if (value < INT16_MIN || value > INT16_MAX) { return OB_DATA_OUT_OF_RANGE; }
      out.set_smallint(static_cast<int16_t>(value));
      break;
    case NativeColumnType::Signed24:
      if (value < -(1 << 23) || value >= (1 << 23)) { return OB_DATA_OUT_OF_RANGE; }
      out.set_mediumint(static_cast<int32_t>(value));
      break;
    case NativeColumnType::Signed32:
      if (value < INT32_MIN || value > INT32_MAX) { return OB_DATA_OUT_OF_RANGE; }
      out.set_int32(static_cast<int32_t>(value));
      break;
    case NativeColumnType::Signed64: out.set_int(value); break;
    default: return OB_INVALID_ARGUMENT;
  }
  return OB_SUCCESS;
}

namespace
{
const uint8_t EMPTY_PAYLOAD = 0;

int configure_scan_column(const NativeStorageColumn &column, ObColumnParam &param)
{
  ObObjMeta type;
  const int type_ret = native_storage_meta(column.data_type, type);
  if (type_ret != OB_SUCCESS) {
    return type_ret;
  }
  const bool string_column = ob_is_string_type(type.get_type());
  if (column.id > UINT32_MAX || column.size > INT32_MAX) {
    return OB_INVALID_ARGUMENT;
  }
  ObAccuracy accuracy;
  if (string_column) {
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

  const auto set_default = [&](bool present, const rust::Vec<uint8_t> &bytes,
                               bool expression, bool current) -> int {
    ObObj value;
    value.set_null();
    if (present) {
      const auto *data = reinterpret_cast<const char *>(bytes.empty() ? &EMPTY_PAYLOAD : bytes.data());
      if (expression || string_column) {
        value.set_varchar(data, bytes.size());
        value.set_collation_type(expression ? CS_TYPE_UTF8MB4_BIN : type.get_collation_type());
      } else {
        int64_t number = 0;
        const auto parsed = std::from_chars(data, data + bytes.size(), number);
        if (parsed.ec != std::errc{} || parsed.ptr != data + bytes.size()) {
          return OB_ERR_UNEXPECTED;
        }
        if (encode_native_integer(column.data_type, number, value) != OB_SUCCESS) {
          return OB_ERR_UNEXPECTED;
        }
      }
    }
    return current ? param.set_cur_default_value(value) : param.set_orig_default_value(value);
  };
  int ret = set_default(column.has_original_default, column.original_default, false, false);
  if (OB_SUCC(ret)) {
    ret = set_default(column.has_current_default, column.current_default,
        column.current_default_is_expression, true);
  }
  return ret;
}

int init_row_projection(uint64_t table_id, const NativeRowLayout &layout,
    ObIAllocator &arena, ObTableParam &table, ObIArray<uint64_t> &column_ids)
{
  ObSEArray<ObColumnParam *, 2> params;
  ObSEArray<ObColExtend, 2> extensions;
  int ret = OB_SUCCESS;
  if (layout.key_columns == 0 || layout.key_columns > layout.columns.size()) {
    return OB_INVALID_ARGUMENT;
  }
  for (const auto &column : layout.columns) {
    ObColumnParam *param = nullptr;
    ObColExtend extension;
    extension.skip_index_attr_.set_column_attr(column.skip_index_attr);
    if (OB_FAIL(ObTableParam::alloc_column(arena, param))) {
      break;
    } else if (OB_FAIL(configure_scan_column(column, *param))) {
      break;
    } else if (OB_FAIL(params.push_back(param))) {
      break;
    } else if (OB_FAIL(extensions.push_back(extension))) {
      break;
    } else if (OB_FAIL(column_ids.push_back(column.id))) {
      break;
    }
  }
  if (OB_SUCC(ret)) {
    ret = table.init_full_row_projection(table_id, layout.key_columns, params, extensions);
  }
  return ret;
}

int check_bound_key(const NativeRowLayout &layout, int64_t key)
{
  if (layout.columns.size() != 2 || layout.key_columns != 1) {
    return OB_INVALID_ARGUMENT;
  }
  return layout.columns[0].data_type == NativeColumnType::Signed32 && (key < INT32_MIN || key > INT32_MAX)
      ? OB_DATA_OUT_OF_RANGE : OB_SUCCESS;
}

int add_primary_range(storage::ObTableScanParam &scan, ObObj *bounds,
    uint64_t table, NativeColumnType type, int64_t first, int64_t last)
{
  ObNewRange range;
  range.table_id_ = table;
  range.border_flag_.set_inclusive_start();
  range.border_flag_.set_inclusive_end();
  int ret = OB_SUCCESS;
  if (first == INT64_MIN) {
    range.start_key_.set_min_row();
  } else {
    ret = encode_native_integer(type, first, bounds[0]);
    range.start_key_.assign(bounds, 1);
  }
  if (last == INT64_MAX) {
    range.end_key_.set_max_row();
  } else if (OB_SUCC(ret)) {
    ret = encode_native_integer(type, last, bounds[1]);
    range.end_key_.assign(bounds + 1, 1);
  }
  return OB_SUCC(ret) ? scan.key_ranges_.push_back(range) : ret;
}

int start_snapshot_scan(const ObTxReadSnapshot &snapshot, const ObTransID &tx, int64_t seq, int64_t deadline, uint64_t table_id, uint64_t tablet_id,
    int64_t catalog_version, int64_t table_version, ObIAllocator &arena, const ObTableParam &table_param,
    storage::ObTableScanParam &scan, ObITabletScan *&service, ObNewRowIterator *&iterator)
{
  service = share::server_service<ObITabletScan>();
  if (nullptr == service) {
    return OB_NOT_INIT;
  }
  scan.tablet_id_ = ObTabletID(tablet_id);
  scan.index_id_ = table_id;
  scan.timeout_ = deadline;
  scan.schema_version_ = table_version;
  scan.runtime_schema_version_ = catalog_version;
  scan.allocator_ = &arena;
  scan.scan_allocator_ = &arena;
  scan.table_param_ = &table_param;
  scan.reserved_cell_count_ = scan.column_ids_.count();
  scan.tx_id_ = tx;
  scan.tx_seq_base_ = seq;
  const int ret = scan.snapshot_.assign(snapshot);
  return OB_SUCCESS == ret ? service->table_scan(scan, iterator) : ret;
}

int start_scan(table_access::EngineStatement &statement, uint64_t table_id, uint64_t tablet_id,
    int64_t catalog_version, int64_t table_version, ObIAllocator &arena, const ObTableParam &table_param,
    storage::ObTableScanParam &scan, ObITabletScan *&service, ObNewRowIterator *&iterator)
{
  return start_snapshot_scan(statement.snapshot(), tx_desc_id(&statement.descriptor()),
      tx_desc_seq_base(&statement.descriptor()), statement.deadline_micros(), table_id, tablet_id,
      catalog_version, table_version, arena, table_param, scan, service, iterator);
}

int encode_bound_cell(const NativeBoundCell &cell, ObIAllocator &arena, ObStorageDatum &key)
{
  switch (cell.kind) {
    case NativeBoundCellKind::Signed:
      key.set_int(cell.integer);
      break;
    case NativeBoundCellKind::Minimum:
      key.set_min();
      break;
    case NativeBoundCellKind::Maximum:
      key.set_max();
      break;
    case NativeBoundCellKind::Bytes: {
      if (cell.bytes.size() > INT32_MAX) {
        return OB_INVALID_ARGUMENT;
      }
      const char *bytes = reinterpret_cast<const char *>(&EMPTY_PAYLOAD);
      if (!cell.bytes.empty()) {
        auto *buffer = static_cast<char *>(arena.alloc(cell.bytes.size()));
        if (nullptr == buffer) {
          return OB_ALLOCATE_MEMORY_FAILED;
        }
        std::memcpy(buffer, cell.bytes.data(), cell.bytes.size());
        bytes = buffer;
      }
      key.set_string(bytes, cell.bytes.size());
      break;
    }
    default:
      return OB_INVALID_ARGUMENT;
  }
  return OB_SUCCESS;
}

} // namespace

class PointAccess
{
public:
  explicit PointAccess(table_access::EngineStatement &statement) : statement_(statement) {}

  int write(uint64_t table_id, int64_t catalog_version, int64_t table_version, uint64_t tablet_id,
      const NativeRowLayout &layout, int64_t key, bool has_payload, rust::Slice<const uint8_t> payload,
      std::unique_ptr<NativeScanRow> existing) noexcept;
  std::unique_ptr<NativeScanRow> get(uint64_t table_id, int64_t catalog_version,
      int64_t table_version, uint64_t tablet_id, const NativeRowLayout &layout, int64_t key, int32_t &code) noexcept;

private:
  std::unique_ptr<NativeScanRow> scan_row(std::unique_ptr<NativeScanRow::State> state,
      uint64_t table_id, uint64_t tablet_id, int64_t catalog_version, int64_t table_version,
      int64_t key, int32_t &code) noexcept;

  table_access::EngineStatement &statement_;
};

int32_t insert_native_point(table_access::EngineStatement &statement, uint64_t table_id, int64_t catalog_version,
    int64_t table_version, uint64_t tablet_id, const NativeRowLayout &layout,
    int64_t key, bool has_payload, rust::Slice<const uint8_t> payload) noexcept
{
  return PointAccess(statement).write(table_id, catalog_version, table_version, tablet_id, layout, key, has_payload, payload,
      nullptr);
}

int32_t update_native_point(table_access::EngineStatement &statement, uint64_t table_id, int64_t catalog_version,
    int64_t table_version, uint64_t tablet_id, const NativeRowLayout &layout,
    int64_t key, bool has_payload, rust::Slice<const uint8_t> payload, std::unique_ptr<NativeScanRow> before) noexcept
{
  if (!before) {
    return OB_INVALID_ARGUMENT;
  }
  return PointAccess(statement).write(table_id, catalog_version, table_version, tablet_id, layout, key, has_payload, payload,
      std::move(before));
}

int PointAccess::write(uint64_t table_id, int64_t catalog_version,
    int64_t table_version, uint64_t tablet_id, const NativeRowLayout &layout,
    int64_t key, bool has_payload, rust::Slice<const uint8_t> payload,
    std::unique_ptr<NativeScanRow> existing) noexcept
{
  const bool updating = existing != nullptr;
  int ret = OB_SUCCESS;
  ObArenaAllocator arena(ObMemAttr("NativeSqlWrite"));
  ObTableParam projection(arena);
  ObSEArray<uint64_t, 2> columns;
  ObDmlTablePlan plan(arena, updating);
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
  } else if (OB_FAIL(check_bound_key(layout, key))) {
  } else if (updating) {
    if (OB_FAIL(before.init(arena, 2))) {
    } else if (OB_FAIL(before.deep_copy(*existing->state_->row, arena))) {
    } else if (OB_FAIL(updated_columns.push_back(layout.columns[1].id))) {
    }
  }
  // Keep only the copied before-image when opening the write context.
  existing.reset();
  if (OB_FAIL(ret)) {
  } else if (!has_payload && !layout.columns[1].nullable_for_write) {
    ret = OB_BAD_NULL_ERROR;
  } else if (has_payload && payload.size() > static_cast<size_t>(layout.columns[1].size)) {
    ret = OB_ERR_DATA_TOO_LONG;
  } else if (OB_FAIL(init_row_projection(table_id, layout, arena, projection, columns))) {
  } else if (OB_FAIL(plan.build_bound_table(table_id, table_version, catalog_version,
      projection.get_read_info(), columns))) {
  } else if (OB_FAIL(row.init(arena, 2))) {
  } else if (OB_FAIL(write_service->acquire_write_context(statement_.deadline_micros(), statement_.descriptor(),
          statement_.snapshot(), 0, write_flag, write_context))) {
  } else {
    ObDmlWriteSpec spec;
    spec.timeout_ = statement_.deadline_micros();
    spec.schema_version_ = table_version;
    if (OB_FAIL(dml->prepare_execution(spec, plan, statement_.snapshot(), arena,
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
      statement_.mark_storage_written();
      if (updating) {
        DatumRowUpdatePair rows(before, row);
        ret = dml->update_rows(ObTabletID(tablet_id), statement_.descriptor(),
            execution, columns, updated_columns, &rows, affected);
      } else {
        ObSingleDatumRowIteratorWrapper rows(&row);
        ret = dml->insert_rows(ObTabletID(tablet_id), statement_.descriptor(),
            execution, columns, &rows, affected);
      }
      if (OB_SUCC(ret) && affected != 1) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }
  return ret;
}

NativeScanRow::NativeScanRow(std::unique_ptr<State> state) noexcept
    : state_(std::move(state))
{
}

struct ScanSnapshot::State
{
  ObTxReadSnapshot snapshot;
  ObTransID tx;
  int64_t seq;
  int64_t deadline;
};

ScanSnapshot::ScanSnapshot(std::unique_ptr<State> state) noexcept : state_(std::move(state)) {}
ScanSnapshot::~ScanSnapshot() = default;

std::unique_ptr<ScanSnapshot> capture_scan_snapshot(
    const table_access::EngineStatement &statement, int32_t &code) noexcept
{
  auto state = std::unique_ptr<ScanSnapshot::State>(new (std::nothrow) ScanSnapshot::State);
  if (!state) {
    code = OB_ALLOCATE_MEMORY_FAILED;
    return nullptr;
  }
  code = state->snapshot.assign(statement.snapshot());
  if (code != OB_SUCCESS) {
    return nullptr;
  }
  state->tx = tx_desc_id(&statement.descriptor());
  state->seq = tx_desc_seq_base(&statement.descriptor());
  state->deadline = statement.deadline_micros();
  auto result = std::unique_ptr<ScanSnapshot>(new (std::nothrow) ScanSnapshot(std::move(state)));
  code = result ? OB_SUCCESS : OB_ALLOCATE_MEMORY_FAILED;
  return result;
}

std::unique_ptr<NativeScanRow> ScanSnapshot::open_partition(uint64_t table, uint64_t tablet,
    int64_t catalog_version, int64_t version, const NativeRowLayout &layout,
    int64_t first, int64_t last, int32_t &code) const noexcept
{
  int64_t current = 0;
  code = physical_schema_version(current);
  if (code != OB_SUCCESS) {
    return nullptr;
  } else if (current != catalog_version) {
    code = OB_SCHEMA_EAGAIN;
    return nullptr;
  } else if (layout.key_columns != 1 || first > last) {
    code = OB_INVALID_ARGUMENT;
    return nullptr;
  }
  auto cursor = std::unique_ptr<NativeScanRow::State>(new (std::nothrow) NativeScanRow::State);
  if (!cursor) {
    code = OB_ALLOCATE_MEMORY_FAILED;
    return nullptr;
  }
  code = init_row_projection(table, layout, cursor->arena, cursor->table_param, cursor->scan.column_ids_);
  if (code != OB_SUCCESS) {
    return nullptr;
  }
  code = add_primary_range(cursor->scan, cursor->primary_bounds, table, layout.columns[0].data_type, first, last);
  if (code != OB_SUCCESS) {
    return nullptr;
  }
  code = start_snapshot_scan(state_->snapshot, state_->tx, state_->seq, state_->deadline, table, tablet,
      catalog_version, version, cursor->arena, cursor->table_param, cursor->scan, cursor->service, cursor->iterator);
  if (code != OB_SUCCESS) {
    return nullptr;
  }
  auto result = std::unique_ptr<NativeScanRow>(new (std::nothrow) NativeScanRow(std::move(cursor)));
  code = result ? OB_SUCCESS : OB_ALLOCATE_MEMORY_FAILED;
  return result;
}

NativeScanRow::~NativeScanRow() = default;

NativePointCell NativeScanRow::cell(size_t column) const noexcept
{
  const rust::Slice<const uint8_t> empty{&EMPTY_PAYLOAD, 0};
  if (state_->row == nullptr || column >= static_cast<size_t>(state_->row->get_column_count())) {
    return {NativePointCellKind::Invalid, empty};
  }
  const auto &datum = state_->row->storage_datums_[column];
  if (datum.is_null()) {
    return {NativePointCellKind::Null, empty};
  }
  if (datum.is_ext() || datum.is_outrow() || datum.has_lob_header()
      || (datum.len_ != 0 && datum.ptr_ == nullptr)) {
    return {NativePointCellKind::Invalid, empty};
  }
  const auto *bytes = datum.len_ == 0 ? &EMPTY_PAYLOAD : reinterpret_cast<const uint8_t *>(datum.ptr_);
  return {NativePointCellKind::Bytes, {bytes, datum.len_}};
}

int32_t NativeScanRow::advance(bool &found) noexcept
{
  ObDatumRow *row = nullptr;
  found = false;
  state_->row = nullptr;
  const int ret = table_scan_next_datum_row(state_->iterator, row);
  if (ret == OB_ITER_END) {
    return OB_SUCCESS;
  } else if (ret != OB_SUCCESS) {
    return ret;
  } else if (row == nullptr || row->get_column_count() != state_->scan.column_ids_.count()) {
    return OB_ERR_UNEXPECTED;
  }
  state_->row = row;
  found = true;
  return OB_SUCCESS;
}

std::unique_ptr<NativeScanRow> scan_native_rows(table_access::EngineStatement &statement,
    const NativeScanRequest &request, const NativeRowLayout &layout, int32_t &code) noexcept
{
  int64_t current_version = 0;
  code = physical_schema_version(current_version);
  if (code != OB_SUCCESS) {
    return nullptr;
  } else if (current_version != request.catalog_version) {
    code = OB_SCHEMA_EAGAIN;
    return nullptr;
  }
  auto state = std::unique_ptr<NativeScanRow::State>(new (std::nothrow) NativeScanRow::State);
  if (!state) {
    code = OB_ALLOCATE_MEMORY_FAILED;
    return nullptr;
  }
  int ret = OB_SUCCESS;
  auto &scan = state->scan;
  if (OB_FAIL(init_row_projection(request.table_id, layout, state->arena, state->table_param, scan.column_ids_))) {
  } else if (request.kind == NativeScanKind::IntegerPoint) {
    const auto type = layout.columns[0].data_type;
    ObObjMeta meta;
    if (layout.key_columns != 1 || native_storage_meta(type, meta) != OB_SUCCESS || !meta.is_integer_type()) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      scan.is_get_ = true;
      state->key_value.set_int(request.integer);
      ret = state->keys.push_back({&state->key_value, 1, 0});
      scan.datum_lookup_keys_ = &state->keys;
    }
  } else if (request.kind == NativeScanKind::Range) {
    if (request.start.size() != layout.key_columns || request.end.size() != layout.key_columns) {
      ret = OB_INVALID_ARGUMENT;
    } else if (layout.key_columns == 1) {
      const auto &lower = request.start[0];
      const auto &upper = request.end[0];
      if (lower.kind != NativeBoundCellKind::Signed || upper.kind != NativeBoundCellKind::Signed
          || lower.integer > upper.integer) {
        ret = OB_INVALID_ARGUMENT;
      } else {
        ret = add_primary_range(scan, state->primary_bounds, request.table_id,
            layout.columns[0].data_type, lower.integer, upper.integer);
      }
    } else if (layout.key_columns != ARRAYSIZEOF(state->range_start)) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      for (uint32_t i = 0; OB_SUCC(ret) && i < layout.key_columns; ++i) {
        if (OB_FAIL(encode_bound_cell(request.start[i], state->arena, state->range_start[i]))) {
        } else if (OB_FAIL(encode_bound_cell(request.end[i], state->arena, state->range_end[i]))) {
        }
      }
      if (OB_SUCC(ret)) {
        const auto kind = layout.columns[0].data_type;
        const auto order = kind == NativeColumnType::Varbinary ? LocalIndexOrder::Binary
            : (kind == NativeColumnType::Utf8mb4GeneralCi || kind == NativeColumnType::Utf8mb4CharGeneralCi)
                ? LocalIndexOrder::Utf8mb4GeneralCi : LocalIndexOrder::Signed;
        state->datum_range = {state->range_start, state->range_end, layout.key_columns, order};
        scan.datum_scan_range_ = &state->datum_range;
      }
    }
  }
  if (OB_SUCC(ret)) {
    ret = start_scan(statement, request.table_id, request.tablet_id, request.catalog_version,
        request.table_version, state->arena, state->table_param, scan, state->service, state->iterator);
  }
  std::unique_ptr<NativeScanRow> cursor;
  if (OB_SUCC(ret)) {
    cursor.reset(new (std::nothrow) NativeScanRow(std::move(state)));
    if (!cursor) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
  }
  code = ret;
  return cursor;
}

int32_t lock_native_index_base(table_access::EngineStatement &statement, uint64_t id) noexcept
{
  const int64_t remaining = statement.deadline_micros() - ObTimeUtility::current_time();
  if (remaining <= 0) {
    return OB_TIMEOUT;
  }
  ObTxParam options;
  options.access_mode_ = ObTxAccessMode::RW;
  options.isolation_ = ObTxIsolationLevel::RC;
  options.timeout_us_ = remaining;
  options.lock_timeout_us_ = remaining;
  statement.mark_storage_written();
  return lock_table(statement.descriptor(), options, id, tablelock::EXCLUSIVE, remaining);
}

int32_t write_native_row(table_access::EngineStatement &statement, const NativeRowWrite &request,
    const NativeRowLayout &layout) noexcept
{
  const auto mutation = request.mutation;
  const bool insert = mutation == NativeMutation::Insert;
  const bool update = mutation == NativeMutation::Update;
  const bool erase = mutation == NativeMutation::Delete;
  const size_t count = layout.columns.size();
  if ((!insert && !update && !erase) || request.before.size() != (insert ? 0 : count)
      || request.after.size() != (erase ? 0 : count)
      || (request.creating_index && (!request.local_index || !insert))
      || (update ? request.updated_columns.empty() : !request.updated_columns.empty())) {
    return OB_INVALID_ARGUMENT;
  }
  auto *write_service = share::server_service<ObIWriteContextService>();
  auto *dml = share::server_service<ObIDmlService>();
  if (write_service == nullptr || dml == nullptr) {
    return OB_NOT_INIT;
  }
  int ret = OB_SUCCESS;
  ObArenaAllocator arena(ObMemAttr("NativeRowWrite"));
  ObTableParam projection(arena);
  ObSEArray<uint64_t, 8> columns;
  ObSEArray<uint64_t, 8> updated_columns;
  ObDmlTablePlan plan(arena, update);
  ObWriteContext write_context;
  ObDmlExecution execution;
  ObDatumRow before;
  ObDatumRow after;
  const auto materialize = [&](rust::Slice<const NativeWriteCell> cells, ObDatumRow &row) {
    int code = row.init(arena, cells.size());
    for (size_t i = 0; code == OB_SUCCESS && i < cells.size(); ++i) {
      auto &datum = row.storage_datums_[i];
      const auto &cell = cells[i];
      switch (cell.kind) {
        case NativeWriteCellKind::Null: datum.set_null(); break;
        case NativeWriteCellKind::Signed: datum.set_int(cell.integer); break;
        case NativeWriteCellKind::MysqlDateTime: {
          ObMySQLDateTime datetime;
          code = ObTimeConverter::datetime_to_mdatetime(cell.integer, datetime);
          if (code == OB_SUCCESS) {
            datum.set_int(datetime.datetime_);
          }
          break;
        }
        case NativeWriteCellKind::Bytes: {
          const auto *data = cell.bytes.empty() ? &EMPTY_PAYLOAD : cell.bytes.data();
          datum.set_string(reinterpret_cast<const char *>(data), cell.bytes.size());
          break;
        }
        default: code = OB_INVALID_ARGUMENT; break;
      }
    }
    return code;
  };
  for (const auto id : request.updated_columns) {
    if (OB_FAIL(updated_columns.push_back(id))) {
      return ret;
    }
  }
  concurrent_control::ObWriteFlag write_flag;
  if ((!insert && OB_FAIL(materialize(request.before, before)))
      || (!erase && OB_FAIL(materialize(request.after, after)))) {
  } else if (OB_FAIL(init_row_projection(request.table_id, layout, arena, projection, columns))) {
  } else if (OB_FAIL(plan.build_bound_table(request.table_id, request.table_version, request.catalog_version,
      projection.get_read_info(), columns, request.local_index))) {
  } else if (OB_FAIL(write_service->acquire_write_context(statement.deadline_micros(), statement.descriptor(),
      statement.snapshot(), 0, write_flag, write_context))) {
  } else {
    ObDmlWriteSpec spec;
    spec.timeout_ = statement.deadline_micros();
    spec.schema_version_ = request.table_version;
    spec.creating_local_index_ = request.creating_index;
    if (OB_FAIL(dml->prepare_execution(spec, plan, statement.snapshot(), arena, write_context, write_flag, execution))) {
    } else {
      int64_t affected = 0;
      const ObTabletID tablet(request.tablet_id);
      statement.mark_storage_written();
      if (update) {
        after.row_flag_.set_flag(ObDmlFlag::DF_UPDATE);
        DatumRowUpdatePair rows(before, after);
        ret = dml->update_rows(tablet, statement.descriptor(), execution, columns, updated_columns, &rows, affected);
      } else if (insert) {
        after.row_flag_.set_flag(ObDmlFlag::DF_INSERT);
        ObSingleDatumRowIteratorWrapper rows(&after);
        ret = dml->insert_rows(tablet, statement.descriptor(), execution, columns, &rows, affected);
      } else {
        before.row_flag_.set_flag(ObDmlFlag::DF_DELETE);
        ObSingleDatumRowIteratorWrapper rows(&before);
        ret = dml->delete_rows(tablet, statement.descriptor(), execution, columns, &rows, affected);
      }
      if (OB_SUCC(ret) && affected != 1) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }
  return ret;
}

std::unique_ptr<NativeScanRow> get_native_point(table_access::EngineStatement &statement, uint64_t table_id,
    int64_t catalog_version, int64_t table_version, uint64_t tablet_id, const NativeRowLayout &layout,
    int64_t key, int32_t &code) noexcept
{
  return PointAccess(statement).get(table_id, catalog_version, table_version, tablet_id, layout, key, code);
}

std::unique_ptr<NativeScanRow> PointAccess::get(uint64_t table_id, int64_t catalog_version,
    int64_t table_version, uint64_t tablet_id, const NativeRowLayout &layout,
    int64_t key, int32_t &code) noexcept
{
  code = check_bound_key(layout, key);
  if (OB_SUCCESS != code) {
    return nullptr;
  }
  int64_t current_version = 0;
  code = physical_schema_version(current_version);
  if (OB_SUCCESS != code) {
    return nullptr;
  }
  if (current_version != catalog_version) {
    code = OB_SCHEMA_EAGAIN;
    return nullptr;
  }

  auto state = std::unique_ptr<NativeScanRow::State>(new (std::nothrow) NativeScanRow::State);
  if (!state) {
    code = OB_ALLOCATE_MEMORY_FAILED;
    return nullptr;
  }
  code = init_row_projection(table_id, layout, state->arena, state->table_param, state->scan.column_ids_);
  if (OB_SUCCESS != code) {
    return nullptr;
  }
  return scan_row(std::move(state), table_id, tablet_id, catalog_version, table_version, key, code);
}

std::unique_ptr<NativeScanRow> PointAccess::scan_row(std::unique_ptr<NativeScanRow::State> state,
    uint64_t table_id, uint64_t tablet_id, int64_t catalog_version, int64_t table_version,
    int64_t key, int32_t &code) noexcept
{
  int ret = OB_SUCCESS;
  ObDatumRow *row = nullptr;
  auto &scan = state->scan;
  scan.is_get_ = true;
  state->key_value.set_int(key);
  const storage::DatumLookupKey lookup{&state->key_value, 1, 0};
  scan.datum_lookup_keys_ = &state->keys;
  if (OB_FAIL(state->keys.push_back(lookup))) {
  } else if (OB_FAIL(start_scan(statement_, table_id, tablet_id, catalog_version, table_version,
      state->arena, state->table_param, scan, state->service, state->iterator))) {
  } else if (OB_FAIL(table_scan_next_datum_row(state->iterator, row))) {
  } else if (nullptr == row || row->get_column_count() != scan.column_ids_.count()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    state->row = row;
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
