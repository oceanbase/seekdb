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

#include "rust/native_sql.h"
#include "data_plane/access/ob_table_param.h"
#include "data_plane/access/ob_table_scan_access.h"
#include "data_plane/access/ob_table_scan_param.h"
#include "data_plane/access/ob_tablet_scan.h"
#include "data_plane/blocksstable/ob_datum_row.h"
#include "share/rc/ob_server_runtime.h"
#include "share/schema/ob_multi_version_schema_service.h"

namespace oceanbase::sql::binding::retrieval
{
using namespace common;
using namespace data_plane;
using namespace share::schema;

inline int read_base_schema(uint64_t id, int64_t version, int64_t catalog_version,
    ObSchemaGetterGuard &guard, const ObTableSchema *&base)
{
  int ret = OB_SUCCESS;
  int64_t current = 0;
  if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(guard))) {
  } else if (OB_FAIL(guard.get_schema_version(current))) {
  } else if (current != catalog_version) {
    ret = OB_SCHEMA_EAGAIN;
  } else if (OB_FAIL(guard.get_table_schema(id, base))) {
  } else if (base == nullptr || base->get_schema_version() != version) {
    ret = OB_SCHEMA_EAGAIN;
  }
  return ret;
}

struct PhysicalScan
{
  explicit PhysicalScan(ObIAllocator &arena) : table(arena) {}
  ~PhysicalScan()
  {
    if (rows != nullptr) {
      service->revert_scan_iter(rows);
    }
  }
  ObITabletScan *service = share::server_service<ObITabletScan>();
  ObTableParam table;
  storage::ObTableScanParam scan;
  ObNewRowIterator *rows = nullptr;
};


inline int set_scan_context(PhysicalScan &state, const ObTableSchema &schema,
    const storage::ObTableScanParam &statement, ObIAllocator &arena)
{
  if (state.service == nullptr) {
    return OB_NOT_INIT;
  }
  auto &scan = state.scan;
  scan.tablet_id_ = schema.get_tablet_id();
  scan.index_id_ = schema.get_table_id();
  scan.schema_version_ = schema.get_schema_version();
  scan.runtime_schema_version_ = statement.runtime_schema_version_;
  scan.table_param_ = &state.table;
  scan.timeout_ = statement.timeout_;
  scan.tx_id_ = statement.tx_id_;
  scan.tx_seq_base_ = statement.tx_seq_base_;
  scan.allocator_ = &arena;
  scan.scan_allocator_ = &arena;
  scan.reserved_cell_count_ = scan.column_ids_.count();
  return scan.snapshot_.assign(statement.snapshot_);
}

inline int open_or_rescan(PhysicalScan &state)
{
  int ret = OB_SUCCESS;
  if (state.rows == nullptr) {
    ret = state.service->table_scan(state.scan, state.rows);
  } else if (OB_FAIL(state.service->reuse_scan_iter(false, state.rows))) {
  } else {
    ret = state.service->table_rescan(state.scan, state.rows);
  }
  return ret;
}

class HeapLookup
{
public:
  explicit HeapLookup(ObIAllocator &arena) : scan_(arena), arena_(arena) {}

  int init(const ObTableSchema &base, uint64_t projection, const storage::ObTableScanParam &statement)
  {
    int ret = OB_SUCCESS;
    auto &scan = scan_.scan;
    const auto *column = base.get_column_schema(projection);
    if (column == nullptr || !column->is_user_visible_column() || column->is_generated_column()
        || !ob_is_int_tc(column->get_meta_type().get_type())) {
      ret = OB_NOT_SUPPORTED;
    } else if (OB_FAIL(scan.column_ids_.push_back(projection))) {
    } else if (OB_FAIL(scan_.table.convert(base, scan.column_ids_))) {
    } else if (OB_FAIL(keys_.push_back({&key_, 1, 0}))) {
    } else if (OB_FAIL(set_scan_context(scan_, base, statement, arena_))) {
    } else {
      scan.is_get_ = true;
      scan.datum_lookup_keys_ = &keys_;
    }
    return ret;
  }

  int get(uint64_t hidden_key, NativeIntegerRow &out, bool &found)
  {
    int ret = OB_SUCCESS;
    blocksstable::ObDatumRow *row = nullptr;
    key_.set_uint(hidden_key);
    found = false;
    if (OB_FAIL(open_or_rescan(scan_))) {
    } else if (OB_FAIL(table_scan_next_datum_row(scan_.rows, row))) {
      if (ret == OB_ITER_END) {
        ret = OB_SUCCESS;
      }
    } else if (row == nullptr || row->get_column_count() != 1) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const auto &value = row->storage_datums_[0];
      out = NativeIntegerRow{value.is_null() ? 0 : value.get_int(), value.is_null()};
      found = true;
    }
    return ret;
  }

private:
  ObSEArray<storage::DatumLookupKey, 1> keys_;
  blocksstable::ObStorageDatum key_;
  PhysicalScan scan_;
  ObIAllocator &arena_;
};
} // namespace oceanbase::sql::binding::retrieval
