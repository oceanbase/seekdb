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
#include "data_plane/access/ob_table_param.h"
#include "data_plane/access/ob_table_scan_access.h"
#include "data_plane/access/ob_table_scan_param.h"
#include "data_plane/access/ob_tablet_scan.h"
#include "data_plane/blocksstable/ob_datum_row.h"
#include "data_plane/transaction/ob_tx_desc_access.h"
#include "observer/vector_index/ob_plugin_vector_index_service.h"
#include "observer/vector_index/ob_plugin_vector_index_utils.h"
#include "share/ob_i_lob_read_service.h"
#include "share/ob_lob_access_utils.h"
#include "share/rc/ob_server_runtime.h"
#include "share/schema/ob_multi_version_schema_service.h"

namespace oceanbase::sql::binding
{
namespace
{
using namespace common;
using namespace data_plane;
using namespace share;
using namespace share::schema;
using namespace transaction;

struct AnnIndexSchema
{
  const ObTableSchema *base = nullptr;
  const ObTableSchema *delta = nullptr;
  const ObTableSchema *bitmap = nullptr;
  const ObTableSchema *snapshot = nullptr;
  uint64_t column = 0;
  int64_t dimension = 0;
  int64_t ef_search = 0;
  ObString name;
};

int ann_base_schema(uint64_t id, int64_t version, int64_t catalog_version,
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

int resolve_ann_index(ObSchemaGetterGuard &guard, const ObTableSchema &base, uint64_t id, AnnIndexSchema &index)
{
  int ret = OB_SUCCESS;
  ObDocIDType vid_type;
  ObSEArray<uint64_t, 1> columns;
  ObString prefix;
  ObVectorIndexParam param;
  uint64_t bitmap_id = OB_INVALID_ID;
  uint64_t snapshot_id = OB_INVALID_ID;
  if (OB_FAIL(guard.get_table_schema(id, index.delta))) {
  } else if (index.delta == nullptr || !index.delta->is_vec_delta_buffer_type()
      || index.delta->get_data_table_id() != base.get_table_id()
      || index.delta->get_index_status() != INDEX_STATUS_AVAILABLE
      || base.is_partitioned_table() || !base.get_tablet_id().is_valid()) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(ObVectorIndexUtil::determine_vid_type(base, vid_type))) {
  } else if (vid_type != ObDocIDType::HIDDEN_INC_PK) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(ObVectorIndexUtil::parser_params_from_string(
      index.delta->get_index_params(), ObVectorIndexType::VIT_HNSW_INDEX, param))) {
  } else if (param.type_ != VIAT_HNSW || param.dist_algorithm_ != VIDA_L2
      || param.lib_ != VIAL_VSAG || !param.sync_mode_async_ || param.extra_info_actual_size_ != 0) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(ObVectorIndexUtil::get_vector_index_column_id(base, *index.delta, columns))) {
  } else if (columns.count() != 1) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(ObVectorIndexUtil::get_vector_index_column_dim(*index.delta, base, index.dimension))) {
  } else if (index.dimension <= 0 || index.dimension > UINT16_MAX) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(ObPluginVectorIndexUtils::get_vector_index_prefix(*index.delta, prefix))) {
  } else if (OB_FAIL(ObVectorIndexUtil::get_vector_index_tid_with_index_prefix(&guard,
      base, INDEX_TYPE_VEC_INDEX_ID_LOCAL, columns.at(0), prefix, bitmap_id))) {
  } else if (OB_FAIL(ObVectorIndexUtil::get_vector_index_tid_with_index_prefix(&guard,
      base, INDEX_TYPE_VEC_INDEX_SNAPSHOT_DATA_LOCAL, columns.at(0), prefix, snapshot_id))) {
  } else if (OB_FAIL(guard.get_table_schema(bitmap_id, index.bitmap))) {
  } else if (OB_FAIL(guard.get_table_schema(snapshot_id, index.snapshot))) {
  } else if (index.bitmap == nullptr || index.snapshot == nullptr
      || index.bitmap->get_index_status() != INDEX_STATUS_AVAILABLE
      || index.snapshot->get_index_status() != INDEX_STATUS_AVAILABLE
      || !index.delta->get_tablet_id().is_valid() || !index.bitmap->get_tablet_id().is_valid()
      || !index.snapshot->get_tablet_id().is_valid()) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(ObTableSchema::get_index_name(prefix, index.name))) {
  } else {
    index.base = &base;
    index.column = columns.at(0);
    index.ef_search = param.ef_search_;
  }
  return ret;
}

struct AnnScan
{
  explicit AnnScan(ObIAllocator &arena) : table(arena) {}
  ~AnnScan()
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

int bind_ann_table(ObPluginVectorIndexAdaptor &adapter, ObVectorIndexRecordType role,
    const ObTableSchema &schema)
{
  const int ret = adapter.set_table_id(role, schema.get_table_id());
  return ret == OB_SUCCESS ? adapter.set_tablet_id(role, schema.get_tablet_id()) : ret;
}

int read_ann_vectors(ObPluginVectorIndexAdaptor &adapter, const ObTableScanParam &statement_scan,
    ObIAllocator &arena, ObVectorQueryAdaptorResultContext &context)
{
  int ret = OB_SUCCESS;
  AnnScan bitmap(arena);
  const SCN scn = statement_scan.snapshot_.core_.version_;
  if (bitmap.service == nullptr) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(ObPluginVectorIndexUtils::read_local_tablet(&adapter, scn,
      INDEX_TYPE_VEC_INDEX_ID_LOCAL, arena, arena, bitmap.scan, bitmap.table, bitmap.rows,
      nullptr, false, false, nullptr, &statement_scan))) {
  } else if (OB_FAIL(adapter.check_index_id_table_readnext_status(&context, bitmap.rows, scn, true))) {
  } else if (context.get_status() == PVQ_COM_DATA) {
    ret = ObPluginVectorIndexUtils::read_vector_info(&adapter, arena, scn, context);
  }
  return ret;
}

int ann_lookup(const ObTableSchema &base, uint64_t projection, const ObTableScanParam &statement_scan,
    const ObVectorQueryVidIterator &hits, ObIAllocator &arena, rust::Vec<NativeAnnRow> &out)
{
  int ret = OB_SUCCESS;
  ObSEArray<storage::DatumLookupKey, 1> keys;
  blocksstable::ObStorageDatum key;
  AnnScan lookup(arena);
  auto &scan = lookup.scan;
  const auto *column = base.get_column_schema(projection);
  if (lookup.service == nullptr) {
    ret = OB_NOT_INIT;
  } else if (column == nullptr || !column->is_user_visible_column() || column->is_generated_column()
      || !ob_is_int_tc(column->get_meta_type().get_type())) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(scan.column_ids_.push_back(projection))) {
  } else if (OB_FAIL(lookup.table.convert(base, scan.column_ids_))) {
  } else if (OB_FAIL(keys.push_back({&key, 1, 0}))) {
  } else if (OB_FAIL(scan.snapshot_.assign(statement_scan.snapshot_))) {
  } else {
    scan.tablet_id_ = base.get_tablet_id();
    scan.index_id_ = base.get_table_id();
    scan.schema_version_ = base.get_schema_version();
    scan.runtime_schema_version_ = statement_scan.runtime_schema_version_;
    scan.table_param_ = &lookup.table;
    scan.timeout_ = statement_scan.timeout_;
    scan.tx_id_ = statement_scan.tx_id_;
    scan.tx_seq_base_ = statement_scan.tx_seq_base_;
    scan.allocator_ = &arena;
    scan.scan_allocator_ = &arena;
    scan.reserved_cell_count_ = 1;
    scan.is_get_ = true;
    scan.datum_lookup_keys_ = &keys;
    for (int64_t i = 0; OB_SUCC(ret) && i < hits.get_total(); ++i) {
      blocksstable::ObDatumRow *row = nullptr;
      key.set_uint(static_cast<uint64_t>(hits.get_vids()[i]));
      if (lookup.rows == nullptr) {
        ret = lookup.service->table_scan(scan, lookup.rows);
      } else {
        if (OB_FAIL(lookup.service->reuse_scan_iter(false, lookup.rows))) {
        } else {
          ret = lookup.service->table_rescan(scan, lookup.rows);
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(table_scan_next_datum_row(lookup.rows, row))) {
        if (ret == OB_ITER_END) {
          ret = OB_SUCCESS;
        }
      } else if (row == nullptr || row->get_column_count() != 1) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        const auto &value = row->storage_datums_[0];
        out.push_back(NativeAnnRow{value.is_null() ? 0 : value.get_int(), value.is_null()});
      }
    }
  }
  return ret;
}

int read_ann_index(const AnnIndexSchema &index, const NativeAnnRequest &request,
    const ObTableScanParam &statement_scan, rust::Vec<NativeAnnRow> &out)
{
  int ret = OB_SUCCESS;
  auto *service = share::server_service<ObPluginVectorIndexService>();
  auto *lob_service = share::server_service<ObILobReadService>();
  if (service == nullptr || lob_service == nullptr) {
    return OB_NOT_INIT;
  }
  ObArenaAllocator arena("NativeAnnScan");
  auto &manager = service->get_index_mgr();
  // Bind the graph and visibility state to one snapshot. Publishing this
  // adapter into the shared cache would let statements at different SCNs mix.
  ObPluginVectorIndexAdaptor adapter(&arena, manager.get_memory_context());
  adapter.set_create_type(CreateTypeFullPartial);
  adapter.set_is_need_vid(false);
  AnnScan snapshot(arena);
  ObVectorQueryAdaptorResultContext context(0, &arena, &arena);
  context.statement_scan_ = &statement_scan;
  const SCN scn = statement_scan.snapshot_.core_.version_;
  ObLobReadOptions lob(*lob_service, statement_scan.timeout_);
  ObVectorQueryVidIterator *hits = nullptr;
  ObVectorQueryConditions query;
  query.extra_column_count_ = 0;
  query.query_limit_ = request.count;
  query.query_scn_ = scn;
  query.ef_search_ = request.ef_search == 0 ? index.ef_search : request.ef_search;
  query.query_vector_.assign_ptr(reinterpret_cast<const char *>(request.vector.data()),
      request.vector.size() * sizeof(float));
  query.lob_read_options_ = &lob;
  if (snapshot.service == nullptr) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(adapter.init(index.delta->get_index_params(), index.dimension,
      manager.get_memory_context(), manager.get_all_vsag_use_mem()))) {
  } else if (OB_FAIL(bind_ann_table(adapter, VIRT_DATA, *index.base))) {
  } else if (OB_FAIL(bind_ann_table(adapter, VIRT_INC, *index.delta))) {
  } else if (OB_FAIL(bind_ann_table(adapter, VIRT_BITMAP, *index.bitmap))) {
  } else if (OB_FAIL(bind_ann_table(adapter, VIRT_SNAP, *index.snapshot))) {
  } else if (OB_FAIL(read_ann_vectors(adapter, statement_scan, arena, context))) {
  } else if (OB_FAIL(ObPluginVectorIndexUtils::read_local_tablet(&adapter, scn,
      INDEX_TYPE_VEC_INDEX_SNAPSHOT_DATA_LOCAL, arena, arena, snapshot.scan,
      snapshot.table, snapshot.rows, nullptr, false, false, nullptr, &statement_scan))) {
  } else {
    // A new adapter has to load the persisted snapshot even when the bitmap
    // scan found enough information to search the in-memory delta.
    context.set_flag(PVQP_SECOND);
    query.row_iter_ = snapshot.rows;
    query.scan_param_ = &snapshot.scan;
    if (OB_FAIL(adapter.query_result(&context, &query, hits))) {
    } else if (context.get_status() == PVQ_REFRESH) {
      ret = OB_SCHEMA_EAGAIN;
    } else if (hits == nullptr) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      ret = ann_lookup(*index.base, request.projection, statement_scan, *hits, arena, out);
    }
  }
  if (hits != nullptr) {
    hits->~ObVectorQueryVidIterator();
  }
  return ret;
}
} // namespace

int32_t native_ann_indexes(uint64_t table, int64_t version, int64_t catalog_version,
    rust::Vec<NativeAnnIndex> &out) noexcept
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard guard;
  ObSEArray<uint64_t, 8> ids;
  const ObTableSchema *base = nullptr;
  if (OB_FAIL(ann_base_schema(table, version, catalog_version, guard, base))) {
  } else if (OB_FAIL(guard.get_can_read_index_array(table, ids, false, true, false, true))) {
  } else {
    for (const auto id : ids) {
      AnnIndexSchema index;
      if (OB_FAIL(resolve_ann_index(guard, *base, id, index))) {
        if (ret == OB_NOT_SUPPORTED) {
          ret = OB_SUCCESS;
          continue;
        }
        break;
      }
      NativeAnnIndex fact{};
      fact.id = id;
      fact.version = index.delta->get_schema_version();
      fact.column = index.column;
      fact.dimension = static_cast<uint16_t>(index.dimension);
      for (int64_t i = 0; i < index.name.length(); ++i) {
        fact.name.push_back(index.name.ptr()[i]);
      }
      out.push_back(std::move(fact));
    }
  }
  return ret;
}

int32_t native_ann_read(table_access::EngineStatement &statement, const NativeAnnRequest &request,
    rust::Vec<NativeAnnRow> &out) noexcept
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard guard;
  const ObTableSchema *base = nullptr;
  AnnIndexSchema index;
  ObTableScanParam statement_scan;
  if (request.count == 0) {
  } else if (OB_FAIL(ann_base_schema(request.table, request.table_version, request.catalog_version, guard, base))) {
  } else if (OB_FAIL(resolve_ann_index(guard, *base, request.index, index))) {
  } else if (index.delta->get_schema_version() != request.index_version) {
    ret = OB_SCHEMA_EAGAIN;
  } else if (request.vector.size() != static_cast<size_t>(index.dimension)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(statement_scan.snapshot_.assign(statement.snapshot()))) {
  } else {
    statement_scan.tx_id_ = tx_desc_id(&statement.descriptor());
    statement_scan.tx_seq_base_ = tx_desc_seq_base(&statement.descriptor());
    statement_scan.timeout_ = statement.deadline_micros();
    statement_scan.runtime_schema_version_ = request.catalog_version;
    int64_t current = 0;
    if (OB_FAIL(read_ann_index(index, request, statement_scan, out))) {
    } else if (OB_FAIL(physical_schema_version(current))) {
    } else if (current != request.catalog_version) {
      ret = OB_SCHEMA_EAGAIN;
    }
  }
  return ret;
}
} // namespace oceanbase::sql::binding
