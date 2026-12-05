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
#include "rust/table-access/include/engine.h"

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
#include "data_plane/transaction/ob_tx_desc_access.h"
#include "data_plane/transaction/ob_tx_read_snapshot.h"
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

  const auto set_default = [&](bool present, const rust::Vec<uint8_t> &bytes,
                               bool expression, bool current) -> int {
    ObObj value;
    value.set_null();
    if (present) {
      const auto *data = reinterpret_cast<const char *>(bytes.empty() ? &EMPTY_PAYLOAD : bytes.data());
      if (expression || column.data_type == NativeColumnType::Varbinary) {
        value.set_varchar(data, bytes.size());
        value.set_collation_type(expression ? CS_TYPE_UTF8MB4_BIN : CS_TYPE_BINARY);
      } else {
        int64_t number = 0;
        const auto parsed = std::from_chars(data, data + bytes.size(), number);
        if (parsed.ec != std::errc{} || parsed.ptr != data + bytes.size()) {
          return OB_ERR_UNEXPECTED;
        }
        if (column.data_type == NativeColumnType::Signed32) {
          if (number < INT32_MIN || number > INT32_MAX) {
            return OB_ERR_UNEXPECTED;
          }
          value.set_int32(static_cast<int32_t>(number));
        } else {
          value.set_int(number);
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

int init_row_projection(uint64_t table_id, const NativePointLayout &layout,
    ObIAllocator &arena, ObTableParam &table, ObIArray<uint64_t> &column_ids)
{
  ObSEArray<ObColumnParam *, 2> params;
  ObSEArray<ObColExtend, 2> extensions;
  int ret = OB_SUCCESS;
  for (const auto *column : {&layout.key, &layout.payload}) {
    ObColumnParam *param = nullptr;
    ObColExtend extension;
    extension.skip_index_attr_.set_column_attr(column->skip_index_attr);
    if (OB_FAIL(ObTableParam::alloc_column(arena, param))) {
      break;
    } else if (OB_FAIL(configure_scan_column(*column, *param))) {
      break;
    } else if (OB_FAIL(params.push_back(param))) {
      break;
    } else if (OB_FAIL(extensions.push_back(extension))) {
      break;
    } else if (OB_FAIL(column_ids.push_back(column->id))) {
      break;
    }
  }
  if (OB_SUCC(ret)) {
    ret = table.init_full_row_projection(table_id, 1, params, extensions);
  }
  return ret;
}

int check_bound_key(const NativePointLayout &layout, int64_t key)
{
  return layout.key.data_type == NativeColumnType::Signed32 && (key < INT32_MIN || key > INT32_MAX)
      ? OB_DATA_OUT_OF_RANGE : OB_SUCCESS;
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

class PointAccess
{
public:
  explicit PointAccess(table_access::EngineStatement &statement) : statement_(statement) {}

  int write(uint64_t table_id, int64_t catalog_version, int64_t table_version, uint64_t tablet_id,
      const NativePointLayout &layout, int64_t key, bool has_payload, rust::Slice<const uint8_t> payload,
      bool updating, int64_t &matched, bool &changed) noexcept;
  std::unique_ptr<NativeScanRow> get(uint64_t table_id, int64_t catalog_version,
      int64_t table_version, uint64_t tablet_id, const NativePointLayout &layout, int64_t key, int32_t &code) noexcept;

private:
  std::unique_ptr<NativeScanRow> scan_row(std::unique_ptr<NativeScanRow::State> state,
      uint64_t table_id, uint64_t tablet_id, int64_t catalog_version, int64_t table_version,
      int64_t key, int32_t &code) noexcept;

  table_access::EngineStatement &statement_;
};

int32_t insert_native_point(table_access::EngineStatement &statement, uint64_t table_id, int64_t catalog_version,
    int64_t table_version, uint64_t tablet_id, const NativePointLayout &layout,
    int64_t key, bool has_payload, rust::Slice<const uint8_t> payload) noexcept
{
  int64_t matched = 0;
  bool changed = false;
  return PointAccess(statement).write(table_id, catalog_version, table_version, tablet_id, layout, key, has_payload, payload,
      false, matched, changed);
}

int32_t update_native_point(table_access::EngineStatement &statement, uint64_t table_id, int64_t catalog_version,
    int64_t table_version, uint64_t tablet_id, const NativePointLayout &layout,
    int64_t key, bool has_payload, rust::Slice<const uint8_t> payload,
    int64_t &matched, bool &changed) noexcept
{
  return PointAccess(statement).write(table_id, catalog_version, table_version, tablet_id, layout, key, has_payload, payload,
      true, matched, changed);
}

int PointAccess::write(uint64_t table_id, int64_t catalog_version,
    int64_t table_version, uint64_t tablet_id, const NativePointLayout &layout,
    int64_t key, bool has_payload, rust::Slice<const uint8_t> payload,
    bool updating, int64_t &matched, bool &changed) noexcept
{
  matched = 0;
  changed = false;
  int ret = OB_SUCCESS;
  ObArenaAllocator arena(ObMemAttr("NativeSqlWrite"));
  ObTableParam projection(arena);
  ObSEArray<uint64_t, 2> columns;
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
  } else if (OB_FAIL(check_bound_key(layout, key))) {
  } else if (updating) {
    auto existing = get(table_id, catalog_version, table_version, tablet_id, layout, key, ret);
    if (!existing) {
      return ret;
    }
    if (OB_FAIL(before.init(arena, 2))) {
    } else if (OB_FAIL(before.deep_copy(*existing->state_->row, arena))) {
    } else if (OB_FAIL(updated_columns.push_back(layout.payload.id))) {
    } else {
      const auto previous = existing->payload();
      const bool had_payload = !existing->payload_is_null();
      changed = has_payload != had_payload
          || (has_payload && !std::equal(previous.begin(), previous.end(), payload.begin(), payload.end()));
    }
  }
  if (OB_FAIL(ret)) {
  } else if (!has_payload && !layout.payload.nullable_for_write) {
    ret = OB_BAD_NULL_ERROR;
  } else if (has_payload && payload.size() > static_cast<size_t>(layout.payload.size)) {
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
        UpdateRows rows(before, row);
        ret = dml->update_rows(ObTabletID(tablet_id), statement_.descriptor(),
            execution, columns, updated_columns, &rows, affected);
      } else {
        ObSingleDatumRowIteratorWrapper rows(&row);
        ret = dml->insert_rows(ObTabletID(tablet_id), statement_.descriptor(),
            execution, columns, &rows, affected);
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

std::unique_ptr<NativeScanRow> get_native_point(table_access::EngineStatement &statement, uint64_t table_id,
    int64_t catalog_version, int64_t table_version, uint64_t tablet_id, const NativePointLayout &layout,
    int64_t key, int32_t &code) noexcept
{
  return PointAccess(statement).get(table_id, catalog_version, table_version, tablet_id, layout, key, code);
}

std::unique_ptr<NativeScanRow> PointAccess::get(uint64_t table_id, int64_t catalog_version,
    int64_t table_version, uint64_t tablet_id, const NativePointLayout &layout,
    int64_t key, int32_t &code) noexcept
{
  code = check_bound_key(layout, key);
  if (OB_SUCCESS != code) {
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
  state->service = share::server_service<ObITabletScan>();
  if (nullptr == state->service) {
    ret = OB_NOT_INIT;
  } else {
    auto &scan = state->scan;
    scan.tablet_id_ = ObTabletID(tablet_id);
    scan.index_id_ = table_id;
    scan.is_get_ = true;
    scan.timeout_ = statement_.deadline_micros();
    scan.schema_version_ = table_version;
    scan.runtime_schema_version_ = catalog_version;
    scan.allocator_ = &state->arena;
    scan.scan_allocator_ = &state->arena;
    scan.table_param_ = &state->table_param;
    scan.reserved_cell_count_ = 2;
    scan.tx_id_ = tx_desc_id(&statement_.descriptor());
    scan.tx_seq_base_ = tx_desc_seq_base(&statement_.descriptor());
    state->key_value.set_int(key);
    const storage::DatumLookupKey lookup{&state->key_value, 1, 0};
    scan.datum_lookup_keys_ = &state->keys;
    if (OB_FAIL(state->keys.push_back(lookup))) {
    } else if (OB_FAIL(scan.snapshot_.assign(statement_.snapshot()))) {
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
