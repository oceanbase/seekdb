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

#define USING_LOG_PREFIX SHARE
#include "rust/config.h"
#include "lib/oblog/ob_log_module.h"
#include "share/rc/ob_server_runtime.h"
#include "share/rc/ob_server_runtime.h"
#include "observer/change_stream/ob_cs_plugin_async_index.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "share/schema/ob_schema_runtime_service.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/tablet/ob_tablet_mapping_operator.h"
#include "share/vector/ob_vector_index_mode.h"
#include "share/schema/ob_table_schema.h"
#include "share/schema/ob_column_schema.h"
#include "observer/vector_index/ob_vector_index_util.h"
#include "observer/vector_index/ob_plugin_vector_index_service.h"
#include "observer/vector_index/ob_plugin_vector_index_utils.h"
#include "lib/vector/ob_vector_util.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/blocksstable/ob_row_reader.h"
#include "storage/blocksstable/ob_storage_datum.h"
#include "storage/blocksstable/ob_datum_row.h"
#include "storage/tx_storage/ob_access_service.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "storage/ls/ob_ls.h"
#include "storage/ls/transaction_row_batch.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "storage/access/ob_table_scan_iterator.h"
#include "share/table/ob_table_util.h"
#include "share/ob_server_struct.h"
#include "common/mysqlclient/ob_isql_connection.h"
#include "storage/concurrency_control/ob_transaction_types.h"
#include "observer/ob_inner_sql_connection.h"
#include "sql/das/ob_das_factory.h"
#include "sql/das/ob_das_insert_op.h"
#include "lib/allocator/ob_allocator.h"
#include "sql/das/ob_das_dml_ctx_define.h"
#include "share/schema/ob_col_desc.h"  // uses only ObColDesc, use the pure header
#include "share/schema/ob_schema_utils.h"
#include "lib/time/ob_time_utility.h"
#include "share/ob_server_struct.h"

namespace oceanbase
{
using namespace common;
namespace share
{

// ---------------------------------------------------------------------------
// ObCSAsyncIndexProcessor: per-thread processor (stack-allocated per process() call)
// ---------------------------------------------------------------------------

ObCSAsyncIndexProcessor::ObCSAsyncIndexProcessor(ObCSExecCtx &ctx)
  : ctx_(ctx)
{
}

int ObCSAsyncIndexProcessor::init_schema_guard_()
{
  int ret = common::OB_SUCCESS;
  ObMultiVersionSchemaService *schema_service =
      nullptr != ::oceanbase::share::server_service<::oceanbase::share::schema::ObSchemaRuntimeService>()
          ? ::oceanbase::share::server_service<::oceanbase::share::schema::ObSchemaRuntimeService>()->get_schema_service()
          : nullptr;
  if (OB_ISNULL(schema_service)) {
    ret = common::OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_service->get_runtime_schema_guard(
      schema_guard_, ctx_.schema_version_,
      ObMultiVersionSchemaService::RefreshSchemaMode::FORCE_FALLBACK))) {
  }
  return ret;
}

ObCSAsyncIndexProcessor::~ObCSAsyncIndexProcessor()
{
}

int ObCSAsyncIndexProcessor::get_or_cache_vec_index_info_(
    uint64_t table_id,
    schema::ObSchemaGetterGuard &schema_guard,
    const common::ObIArray<ObCSVecIndexInfo> *&out_vec_infos_ptr)
{
  int ret = common::OB_SUCCESS;
  out_vec_infos_ptr = nullptr;

  const common::ObSEArray<ObCSVecIndexInfo, 4> *cached = vec_index_cache_.get(table_id);
  if (cached != nullptr) {
    out_vec_infos_ptr = cached;
  } else {
    common::ObSEArray<ObCSVecIndexInfo, 4> resolved_infos;
    ret = resolve_vector_index_info_(table_id, schema_guard, resolved_infos);
    if (OB_FAIL(ret)) {
    } else {
      if (OB_FAIL(vec_index_cache_.set_refactored(table_id, resolved_infos))) {
      } else {
        out_vec_infos_ptr = vec_index_cache_.get(table_id);
      }
    }
  }
  return ret;
}

int ObCSAsyncIndexProcessor::process(common::ObIArray<ObCSRow> &rows,
                                     const AsyncIndexDestination &destination)
{
  int ret = common::OB_SUCCESS;
  if (rows.count() == 0) {
    // nothing to process
  } else if (!vec_index_cache_.created() && OB_FAIL(vec_index_cache_.create(64, "CSAsyncIdxCa"))) {
  } else if (!tablet_to_table_.created() && OB_FAIL(tablet_to_table_.create(64, "CSTabletToTb"))) {
  } else if (OB_FAIL(init_schema_guard_())) {
  } else {
    common::ObArenaAllocator image_allocator(common::ObMemAttr("CSRowImage"));
    common::ObSEArray<TabletEventGroup, 16> groups;
    common::hash::ObHashMap<GroupKey, int64_t, common::hash::NoPthreadDefendMode> key_to_group;
    if (OB_FAIL(key_to_group.create(64, "CSAsyncGrp"))) {
    }

    // Step 1 — iterate rows, look up vec_infos, build events, group by (tablet_id, index_id_table_id)
    for (int64_t i = 0; OB_SUCC(ret) && i < rows.count(); ++i) {
      const ObCSRow &row = rows.at(i);
      uint64_t data_table_id = common::OB_INVALID_ID;
      bool need_process  = false;
      if (OB_FAIL(resolve_table_id_from_tablet_id_(row.tablet_id_, data_table_id))) {
        if (common::OB_TABLET_NOT_EXIST == ret) {
          LOG_INFO("skip non-existent tablet_id", K(row.tablet_id_), K(row));
          ret = common::OB_SUCCESS;
        } else {
        }
      } else if (common::OB_INVALID_ID == data_table_id) {
        LOG_INFO("skip invalid tablet_id", K(row.tablet_id_), K(row));
      } else {
        const common::ObIArray<ObCSVecIndexInfo> *vec_infos_ptr = nullptr;
        if (OB_FAIL(get_or_cache_vec_index_info_(data_table_id, schema_guard_, vec_infos_ptr))) {
        } else if (OB_ISNULL(vec_infos_ptr) || vec_infos_ptr->count() <= 0) {
        } else {
          for (int64_t vi = 0; OB_SUCC(ret) && vi < vec_infos_ptr->count(); ++vi) {
            const ObCSVecIndexInfo &vec_info = vec_infos_ptr->at(vi);
            if (row.column_id_row_ && row.dml_flag_ == blocksstable::DF_UPDATE) {
              ObASyncIndexEvent before;
              ObASyncIndexEvent after;
              bool before_null = false;
              bool after_null = false;
              if (OB_FAIL(build_event_from_row_(row, vec_info, false, image_allocator, before, before_null))) {
              } else if (OB_FAIL(build_event_from_row_(row, vec_info, true, image_allocator, after, after_null))) {
              } else if (before_null != after_null
                         || (!before_null && (before.vec_data_len_ != after.vec_data_len_
                             || MEMCMP(before.vec_data_, after.vec_data_, before.vec_data_len_) != 0))) {
                ret = OB_INVALID_DATA;
                LOG_WARN("indexed vector changed without replacing its heap row ID", KR(ret), K(row.tablet_id_));
              }
              continue;
            }
            const bool has_before = row.dml_flag_ == blocksstable::DF_DELETE;
            const bool has_after = row.dml_flag_ == blocksstable::DF_INSERT;
            if (row.column_id_row_ && !has_before && !has_after) {
              // An indexed row must supply explicit DML metadata.
              ret = OB_INVALID_DATA;
            }
            for (const bool is_insert : {false, true}) {
              if (OB_SUCCESS != ret || (is_insert ? !has_after : !has_before)) {
                continue;
              }
              ObASyncIndexEvent event;
              bool skip_row = false;
              if (OB_FAIL(build_event_from_row_(row, vec_info, is_insert,
                                                image_allocator, event, skip_row)) || skip_row) {
                continue;
              }
              const GroupKey key(row.tablet_id_, vec_info.index_id_table_id_);
              int64_t group_idx = -1;
              ret = key_to_group.get_refactored(key, group_idx);
              if (common::OB_HASH_NOT_EXIST == ret) {
                TabletEventGroup g;
                g.tablet_id_ = row.tablet_id_;
                g.table_id_ = data_table_id;
                g.vec_info_ = vec_info;
                if (OB_FAIL(groups.push_back(g))) {
                } else {
                  group_idx = groups.count() - 1;
                  if (OB_FAIL(key_to_group.set_refactored(key, group_idx))) {
                  }
                }
              }

              if (OB_SUCC(ret)) {
                if (group_idx < 0 || group_idx >= groups.count()) {
                  ret = common::OB_ERR_UNEXPECTED;
                } else if (groups.at(group_idx).table_id_ != data_table_id) {
                  ret = common::OB_ERR_UNEXPECTED;
                  LOG_WARN("group key maps to different table_id in this batch",
                           K(ret), K(key),
                           "old_table_id", groups.at(group_idx).table_id_,
                           "new_table_id", data_table_id);
                } else if (groups.at(group_idx).vec_info_.index_id_table_id_ != vec_info.index_id_table_id_) {
                  ret = common::OB_ERR_UNEXPECTED;
                  LOG_WARN("group vec_info mismatch", K(ret), K(key), K(vec_info), K(groups.at(group_idx).vec_info_));
                } else if (OB_FAIL(groups.at(group_idx).events_.push_back(event))) {
                } else {
                  // Successfully built event and added to corresponding tablet group
                  need_process = true;
                }
              }
            }

          }
        }
      }
      if (need_process) {
        ATOMIC_INC(&ctx_.process_cnt_);
      }
      //FLOG_INFO("process row for async index", K(row), K(need_process));
    }

    // Stage each group in the destination transaction.
    for (int64_t gi = 0; OB_SUCC(ret) && gi < groups.count(); ++gi) {
      TabletEventGroup &g = groups.at(gi);
      if (g.events_.count() <= 0) {
      } else {
        ret = stage_native_index_rows_(g, destination);
        if (ret == OB_TABLET_NOT_EXIST || ret == OB_TABLE_NOT_EXIST) {
          bool dropped = false;
          const int check_ret = check_index_dropped_(g.vec_info_.index_id_table_id_, dropped);
          if (check_ret == OB_SUCCESS && dropped) {
            ret = OB_SUCCESS;
          }
        }
      }
    }
  }
  return ret;
}

// ---------------------------------------------------------------------------
// ObCSAsyncIndexProcessor: implementation methods
// ---------------------------------------------------------------------------

int ObCSAsyncIndexProcessor::check_index_dropped_(uint64_t index_id_table_id, bool &is_dropped)
{
  int ret = common::OB_SUCCESS;
  is_dropped = false;
  schema::ObSchemaGetterGuard latest_guard;
  int64_t latest_version = common::OB_INVALID_VERSION;
  const schema::ObTableSchema *latest_index_schema = nullptr;
  ObMultiVersionSchemaService *schema_service =
      nullptr != ::oceanbase::share::server_service<::oceanbase::share::schema::ObSchemaRuntimeService>()
          ? ::oceanbase::share::server_service<::oceanbase::share::schema::ObSchemaRuntimeService>()->get_schema_service()
          : nullptr;
  if (OB_ISNULL(schema_service)) {
    ret = common::OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_service->get_full_runtime_schema_guard(latest_guard))) {
  } else if (OB_FAIL(latest_guard.get_schema_version(latest_version))) {
  } else if (latest_version < ctx_.schema_version_) {
    ret = common::OB_SCHEMA_EAGAIN;
  } else if (OB_FAIL(latest_guard.get_table_schema(index_id_table_id, latest_index_schema))) {
  } else {
    is_dropped = OB_ISNULL(latest_index_schema) || latest_index_schema->is_in_deleting();
  }
  return ret;
}

int ObCSAsyncIndexProcessor::resolve_vector_index_info_(
    uint64_t table_id,
    schema::ObSchemaGetterGuard &schema_guard,
    common::ObIArray<ObCSVecIndexInfo> &vec_infos)
{
  int ret = common::OB_SUCCESS;
  vec_infos.reset();
  
  const schema::ObTableSchema *data_table_schema = nullptr;
  bool need_resolve = true;

  if (OB_FAIL(schema_guard.get_table_schema( table_id, data_table_schema))) {
  } else if (OB_ISNULL(data_table_schema)) {
    ret = common::OB_ERR_UNEXPECTED;
  } else if (!data_table_schema->is_user_table() || !data_table_schema->is_heap_organized_table()) {
    // Skip: not user table or not heap table (async index only supports heap + ASYNC)
    need_resolve = false;
  }

  if (OB_SUCC(ret) && need_resolve) {
    common::ObSEArray<schema::ObAuxTableMetaInfo, 16> simple_index_infos;
    common::ObSEArray<schema::ObColDesc, 16> col_descs;
    if (OB_FAIL(data_table_schema->get_simple_index_infos(simple_index_infos))) {
    } else if (OB_FAIL(data_table_schema->get_store_column_ids(col_descs))) {
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < simple_index_infos.count(); ++i) {
        const uint64_t index_table_id = simple_index_infos.at(i).table_id_;
        const schema::ObTableSchema *index_schema = nullptr;
        if (OB_FAIL(schema_guard.get_table_schema( index_table_id, index_schema))) {
        } else if (OB_ISNULL(index_schema)) {
          ret = common::OB_ERR_UNEXPECTED;
        } else if (index_schema->is_in_deleting()) {
          // Auxiliary tables may already be dropped while the index schema is retained.
        } else if (!schema::is_vec_index_id_type(index_schema->get_index_type())) {
          // skip non-vector-index-id tables
        } else {
          uint64_t index_id_table_id = index_table_id;
          common::ObSEArray<uint64_t, 1> vec_col_ids;
          if (OB_FAIL(ObVectorIndexUtil::get_vector_index_column_id(
                    *data_table_schema, *index_schema, vec_col_ids))) {
          } else if (vec_col_ids.count() <= 0) {
            ret = common::OB_ERR_UNEXPECTED;
          } else {
            const ObString index_params = index_schema->get_index_params();
            const auto *data_col_schema = data_table_schema->get_column_schema(vec_col_ids.at(0));
            ObVectorIndexParam param;
            bool is_async_mode = false;
            bool is_semantic_index = false;
            if (OB_ISNULL(data_col_schema)) {
              ret = common::OB_ERR_UNEXPECTED;
            } else if (!index_params.empty()
                       && OB_FAIL(ObVectorIndexUtil::parser_params_from_string(
                           index_params, ObVectorIndexType::VIT_HNSW_INDEX, param, false))) {
            } else {
              // Only dense HNSW uses the heap-table asynchronous default.
              is_async_mode = param.type_ != ObVectorIndexAlgorithmType::VIAT_IPIVF
                  && is_vector_index_sync_mode_async(index_params, data_table_schema->is_heap_organized_table());
              is_semantic_index = ob_is_varchar_type(
                  data_col_schema->get_data_type(), data_col_schema->get_collation_type())
                  && param.endpoint_[0] != '\0' && param.dim_ > 0;
            }
            if (OB_SUCC(ret) && (!is_async_mode || is_semantic_index)) {
              // skip:
              // 1. non-async vector index (SYNC_MODE!=ASYNC)
              // 2. semantic vector index, which does not use delta_buffer
            } else if (OB_SUCC(ret)) {
              for (int64_t col_idx = 0; OB_SUCC(ret) && col_idx < vec_col_ids.count(); ++col_idx) {
                int64_t vec_column_id = vec_col_ids.at(col_idx);
                int64_t vec_col_idx = -1;
                for (int64_t j = 0; j < col_descs.count(); ++j) {
                  if (col_descs.at(j).col_id_ == static_cast<uint32_t>(vec_column_id)) {
                    vec_col_idx = j;
                    break;
                  }
                }
                if (vec_col_idx < 0) {
                  ret = common::OB_ERR_UNEXPECTED;
                }

                int64_t dim = 0;
                if (OB_FAIL(ret)) {
                } else if (OB_FAIL(ObVectorIndexUtil::get_vector_index_column_dim(*index_schema, dim))) {
                } else if (dim <= 0) {
                  ret = common::OB_ERR_UNEXPECTED;
                }

                uint64_t delta_buffer_table_id = common::OB_INVALID_ID;
                if (OB_SUCC(ret)) {
                  ObString index_id_prefix;
                  if (OB_FAIL(ObPluginVectorIndexUtils::get_vector_index_prefix(*index_schema, index_id_prefix))) {
                  } else {
                    for (int64_t k = 0; OB_SUCC(ret) && k < simple_index_infos.count(); ++k) {
                      const schema::ObTableSchema *candidate_schema = nullptr;
                      if (OB_FAIL(schema_guard.get_table_schema( simple_index_infos.at(k).table_id_, candidate_schema))) {
                      } else if (OB_ISNULL(candidate_schema)) {
                        ret = common::OB_ERR_UNEXPECTED;
                      } else if (schema::is_vec_delta_buffer_type(candidate_schema->get_index_type())) {
                        ObString candidate_prefix;
                        if (OB_FAIL(ObPluginVectorIndexUtils::get_vector_index_prefix(*candidate_schema, candidate_prefix))) {
                        } else if (candidate_prefix == index_id_prefix) {
                          delta_buffer_table_id = simple_index_infos.at(k).table_id_;
                          break;
                        }
                      }
                    }
                    if (OB_SUCC(ret) && delta_buffer_table_id == common::OB_INVALID_ID) {
                      bool is_dropped = false;
                      if (OB_FAIL(check_index_dropped_(index_id_table_id, is_dropped))) {
                      } else if (is_dropped) {
                        // Delta can be renamed before index-id in the historical schema.
                        break;
                      } else {
                        ret = common::OB_ERR_UNEXPECTED;
                      }
                    }
                  }
                }

                if (OB_SUCC(ret)) {
                  ObCSVecIndexInfo vec_info;
                  vec_info.data_table_id_ = table_id;
                  vec_info.index_id_table_id_ = index_id_table_id;
                  vec_info.delta_buffer_table_id_ = delta_buffer_table_id;
                  vec_info.vec_column_id_ = vec_column_id;
                  vec_info.vec_col_idx_ = vec_col_idx;
                  vec_info.index_type_ = index_schema->get_index_type();
                  vec_info.dim_ = dim;

                  // Identify extra columns in index_id_table (partition key columns from
                  // data table) that are neither rowkey nor vector columns.
                  // These must be extracted from redo row and populated during insert.
                  const schema::ObTableSchema *idx_id_schema = nullptr;
                  if (OB_FAIL(vec_info.image_projection_.push_back(col_descs.at(vec_col_idx)))) {
                  } else if (OB_FAIL(schema_guard.get_table_schema(index_id_table_id, idx_id_schema))) {
                  } else if (OB_NOT_NULL(idx_id_schema)) {
                    for (schema::ObTableSchema::const_column_iterator cit = idx_id_schema->column_begin();
                         OB_SUCC(ret) && cit != idx_id_schema->column_end(); ++cit) {
                      const schema::ObColumnSchemaV2 *c = *cit;
                      if (OB_ISNULL(c)) {
                        // skip
                      } else if (c->get_rowkey_position() > 0) {
                        // rowkey column (scn/vid/type), already handled
                      } else if (schema::ObSchemaUtils::is_vec_hnsw_vector_column(c->get_column_flags())) {
                        // vector column, already handled
                      } else {
                        // Extra column (partition key): find its index in data table's col_descs
                        const uint64_t col_id = c->get_column_id();
                        int64_t data_col_idx = -1;
                        for (int64_t ci = 0; ci < col_descs.count(); ++ci) {
                          if (col_descs.at(ci).col_id_ == static_cast<uint32_t>(col_id)) {
                            data_col_idx = ci;
                            break;
                          }
                        }
                        if (data_col_idx >= 0) {
                          if (OB_FAIL(vec_info.part_key_col_ids_.push_back(col_id))) {
                          } else if (OB_FAIL(vec_info.part_key_col_idxs_.push_back(data_col_idx))) {
                          } else if (OB_FAIL(vec_info.image_projection_.push_back(col_descs.at(data_col_idx)))) {
                          }
                        } else {
                        }
                      }
                    }
                  }

                  if (OB_SUCC(ret) && OB_FAIL(vec_infos.push_back(vec_info))) {
                  }
                }
              }
            }
          }
        }
      }
    }
    // vec_infos.count() == 0: skip (no async vector index); count() > 0: success
  }
  return ret;
}

int ObCSAsyncIndexProcessor::resolve_table_id_from_tablet_id_(
    const common::ObTabletID &tablet_id,
    uint64_t &table_id)
{
  int ret = common::OB_SUCCESS;
  table_id = common::OB_INVALID_ID;
  

  if (OB_UNLIKELY(!tablet_id.is_valid())) {
    ret = common::OB_INVALID_ARGUMENT;
  } else if (tablet_id.is_inner_tablet()) {
    table_id = tablet_id.id();
  } else if (OB_SUCC(tablet_to_table_.get_refactored(tablet_id.id(), table_id))) {
    if (common::OB_INVALID_ID == table_id) {
      ret = common::OB_TABLET_NOT_EXIST;
    }
  } else if (OB_HASH_NOT_EXIST != ret) {
  } else if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = common::OB_ERR_UNEXPECTED;
  } else {
    common::ObSEArray<common::ObTabletID, 1> tablet_ids;
    common::ObSEArray<ObTabletTablePair, 1> infos;
    if (OB_FAIL(tablet_ids.push_back(tablet_id))) {
    } else if (OB_FAIL(ObTabletMappingTableOperator::batch_get(
                   *GCTX.sql_proxy_, tablet_ids, infos))) {
      if (common::OB_ITEM_NOT_MATCH == ret) {
        ret = common::OB_TABLET_NOT_EXIST;
        table_id = common::OB_INVALID_ID;
        if (OB_FAIL(tablet_to_table_.set_refactored(tablet_id.id(), common::OB_INVALID_ID))) {
        }
      } else {
      }
    } else if (OB_UNLIKELY(infos.count() != 1)) {
      ret = common::OB_ERR_UNEXPECTED;
    } else {
      table_id = infos.at(0).get_table_id();
      if (common::OB_INVALID_ID == table_id) {
        ret = common::OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(tablet_to_table_.set_refactored(tablet_id.id(), table_id))) {
      }
    }
  }
  return ret;
}

int ObCSAsyncIndexProcessor::decode_column_id_image_(
    const common::ObString &image,
    const ObCSVecIndexInfo &vec_info,
    ObIAllocator &allocator,
    blocksstable::ObStorageDatum &vector,
    ObASyncIndexEvent &event,
    const bool sparse_update)
{
  int ret = OB_SUCCESS;
  blocksstable::ObDatumRow row;
  ObSEArray<schema::ObColDesc, 1> vector_column;
  if (sparse_update && OB_FAIL(vector_column.push_back(vec_info.image_projection_.at(0)))) {
  } else if (OB_FAIL(storage::TransactionRowBatch::decode_row(
                 {reinterpret_cast<const uint8_t *>(image.ptr()), static_cast<size_t>(image.length())},
                 sparse_update ? static_cast<const ObIArray<schema::ObColDesc> &>(vector_column)
                               : vec_info.image_projection_, allocator, row))) {
  } else if (row.storage_datums_[0].is_nop() && !sparse_update) {
    ret = OB_INVALID_DATA;
  } else {
    vector = row.storage_datums_[0];
    for (int64_t i = 1; OB_SUCC(ret) && !vector.is_null() && i < row.count_; ++i) {
      const auto &datum = row.storage_datums_[i];
      ret = datum.is_nop() ? OB_INVALID_DATA : event.part_key_datums_.push_back(datum);
    }
  }
  return ret;
}

int ObCSAsyncIndexProcessor::build_event_from_row_(
    const ObCSRow &row,
    const ObCSVecIndexInfo &vec_info,
    const bool is_insert,
    ObIAllocator &allocator,
    ObASyncIndexEvent &event,
    bool &skip)
{
  event.reset();
  skip = false;
  const common::ObString &image = is_insert ? row.new_row_ : row.old_row_;
  if (image.length() <= 0 || OB_ISNULL(image.ptr())) {
    skip = !is_insert && !row.column_id_row_;
    return skip ? OB_SUCCESS : OB_ERR_UNEXPECTED;
  }

  int ret = OB_SUCCESS;
  blocksstable::ObStorageDatum vector;
  blocksstable::ObRowReader reader;
  if (row.column_id_row_) {
    ret = decode_column_id_image_(image, vec_info, allocator, vector, event, row.sparse_update_);
  } else {
    ret = reader.read_column(image.ptr(), image.length(), vec_info.vec_col_idx_, vector);
    if (ret == OB_ERR_UNEXPECTED || (OB_SUCC(ret) && vector.is_nop())) {
      skip = true;
      return OB_SUCCESS;
    }
  }
  if (OB_FAIL(ret)) {
    return ret;
  } else if (vector.is_null() || (row.sparse_update_ && vector.is_nop())) {
    skip = true;
    return OB_SUCCESS;
  } else if (row.column_id_row_) {
    if (OB_FAIL(storage::TransactionRowBatch::decode_heap_row_id(row.encoded_key_, event.vid_))) {
      return ret;
    }
  } else {
    event.vid_ = row.heap_pk_;
  }

  ObString payload = vector.get_string();
  if (row.column_id_row_ && vector.has_lob_header()) {
    const ObLobLocatorV2 locator(payload);
    if (OB_FAIL(locator.get_inrow_data(payload))) {
      return ret;
    }
  }
  const int64_t expected_len = vec_info.dim_ * static_cast<int64_t>(sizeof(float));
  const int64_t header_len = sizeof(uint32_t);
  if (OB_ISNULL(payload.ptr())
      || (payload.length() != expected_len && payload.length() != expected_len + header_len)) {
    skip = !row.column_id_row_;
    return skip ? OB_SUCCESS : OB_INVALID_DATA;
  }
  char *vector_data = const_cast<char *>(payload.ptr()) + (payload.length() - expected_len);
  if (vector.is_local_buf()) {
    auto *saved = static_cast<char *>(allocator.alloc(expected_len));
    if (OB_ISNULL(saved)) {
      return OB_ALLOCATE_MEMORY_FAILED;
    }
    MEMCPY(saved, vector_data, expected_len);
    vector_data = saved;
  }
  event.tablet_id_ = row.tablet_id_;
  event.table_id_ = vec_info.data_table_id_;
  event.commit_version_ = row.commit_version_;
  event.type_ = is_insert ? ObCSAsyncIndexEventType::INSERT : ObCSAsyncIndexEventType::DELETE;
  event.vec_data_ = vector_data;
  event.vec_data_len_ = expected_len;
  if (!row.column_id_row_) {
    for (int64_t i = 0; OB_SUCC(ret) && i < vec_info.part_key_col_idxs_.count(); ++i) {
      blocksstable::ObStorageDatum datum;
      if (OB_FAIL(reader.read_column(image.ptr(), image.length(), vec_info.part_key_col_idxs_.at(i), datum))) {
      } else {
        ret = event.part_key_datums_.push_back(datum);
      }
    }
  }
  return ret;
}

namespace
{
struct IndexEventLayout
{
  static constexpr int64_t KEY_COLUMNS = 3;

  int init(const schema::ObTableSchema &index_schema, const ObCSVecIndexInfo &info,
           const common::ObIArray<schema::ObColDesc> &columns)
  {
    count_ = columns.count();
    if (index_schema.get_rowkey_info().get_size() != KEY_COLUMNS || count_ < KEY_COLUMNS) {
      return OB_ERR_UNEXPECTED;
    }
    const auto find_column = [&](uint64_t id) {
      for (int64_t i = 0; i < count_; ++i) {
        if (columns.at(i).col_id_ == id) {
          return i;
        }
      }
      return int64_t{-1};
    };
    int ret = OB_SUCCESS;
    for (int64_t i = 0; OB_SUCC(ret) && i < KEY_COLUMNS; ++i) {
      uint64_t id = OB_INVALID_ID;
      if (OB_FAIL(index_schema.get_rowkey_info().get_column_id(i, id))) {
      } else if (0 > (key_[i] = find_column(id))) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < info.part_key_col_ids_.count(); ++i) {
      const int64_t column = find_column(info.part_key_col_ids_.at(i));
      if (column < 0) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        ret = partition_.push_back(column);
      }
    }
    return ret;
  }

  void fill(const ObASyncIndexEvent &event, blocksstable::ObDatumRow &row) const
  {
    row.count_ = count_;
    row.row_flag_.set_flag(blocksstable::DF_INSERT);
    for (int64_t i = 0; i < count_; ++i) {
      row.storage_datums_[i].set_null();
    }
    row.storage_datums_[key_[0]].set_uint(event.commit_version_);
    row.storage_datums_[key_[1]].set_int(event.vid_);
    row.storage_datums_[key_[2]].set_string(&event.type_, 1);
    for (int64_t i = 0; i < partition_.count() && i < event.part_key_datums_.count(); ++i) {
      row.storage_datums_[partition_.at(i)] = event.part_key_datums_.at(i);
    }
  }

  int64_t count_ = 0;
  int64_t key_[KEY_COLUMNS]{};
  common::ObSEArray<int64_t, 4> partition_;
};
}

int ObCSAsyncIndexProcessor::resolve_index_tablet_(const common::ObTabletID &source,
    const ObCSVecIndexInfo &info, common::ObTabletID &target)
{
  int ret = OB_SUCCESS;
  int64_t part = 0;
  int64_t subpart = 0;
  if (OB_FAIL(table::ObTableUtils::get_part_idx_by_tablet_id(
          schema_guard_, info.data_table_id_, source, part, subpart))) {
  } else if (OB_FAIL(table::ObTableUtils::get_tablet_id_by_part_idx(
          schema_guard_, info.index_id_table_id_, part, subpart, target))) {
  } else if (!target.is_valid()) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObCSAsyncIndexProcessor::stage_native_index_rows_(const TabletEventGroup &group,
                                                     const AsyncIndexDestination &destination)
{
  int ret = OB_SUCCESS;
  common::ObTabletID tablet;
  const schema::ObTableSchema *index_schema = nullptr;
  common::ObSEArray<schema::ObColDesc, 8> columns;
  common::ObArenaAllocator allocator(common::ObMemAttr("CSNativeRow"));
  IndexEventLayout layout;
  constexpr int64_t MAX_ROWS = 32;
  blocksstable::ObDatumRow rows[MAX_ROWS];
  if (OB_FAIL(resolve_index_tablet_(group.tablet_id_, group.vec_info_, tablet))) {
  } else if (OB_FAIL(schema_guard_.get_table_schema(group.vec_info_.index_id_table_id_, index_schema))) {
  } else if (OB_ISNULL(index_schema)) {
    ret = OB_TABLE_NOT_EXIST;
  } else if (OB_FAIL(index_schema->get_store_column_ids(columns))) {
  } else if (OB_FAIL(layout.init(*index_schema, group.vec_info_, columns))) {
  } else {
    const int64_t row_count = group.events_.count();
    for (int64_t i = 0; OB_SUCC(ret) && i < MIN(row_count, MAX_ROWS); ++i) {
      ret = rows[i].init(allocator, layout.count_);
    }
    for (int64_t start = 0; OB_SUCC(ret) && start < row_count; start += MAX_ROWS) {
      const int64_t count = MIN(MAX_ROWS, row_count - start);
      for (int64_t i = 0; OB_SUCC(ret) && i < count; ++i) {
        const auto &event = group.events_.at(start + i);
        if (event.part_key_datums_.count() != layout.partition_.count()) {
          ret = OB_INVALID_DATA;
        } else {
          layout.fill(event, rows[i]);
        }
      }
      if (OB_SUCC(ret)) {
        ret = destination.writer_->write_rows(data_plane::LocalWriteMode::INSERT, tablet,
            data_plane::LocalWriteSchema::from(*index_schema), destination.snapshot_, destination.deadline_us_,
            columns, IndexEventLayout::KEY_COLUMNS, rows, count);
      }
    }
  }
  return ret;
}

ObCSPluginAsyncIndex::ObCSPluginAsyncIndex()
  : ObCSPlugin(),
    is_inited_(false)
{
}

ObCSPluginAsyncIndex::~ObCSPluginAsyncIndex()
{
  destroy();
}

// ---------------------------------------------------------------------------
// Lifecycle: init / destroy
// ---------------------------------------------------------------------------

int ObCSPluginAsyncIndex::init()
{
  int ret = common::OB_SUCCESS;
  if (is_inited_) {
    ret = common::OB_INIT_TWICE;
  } else {
    is_inited_ = true;
  }
  return ret;
}

void ObCSPluginAsyncIndex::destroy()
{
  if (is_inited_) {
    is_inited_ = false;
  }
}

// ---------------------------------------------------------------------------
// process(): delegate to per-thread processor (stack-allocated)
// ---------------------------------------------------------------------------

int ObCSPluginAsyncIndex::process(common::ObIArray<ObCSRow> &rows, ObCSExecCtx &ctx)
{
  int ret = common::OB_SUCCESS;
  if (!is_inited_) {
    ret = common::OB_NOT_INIT;
  } else if (rows.count() == 0) {
    // nothing to process, ret stays OB_SUCCESS
  } else {
    const auto *destination = ctx.native_index_destination_.get();
    if (OB_ISNULL(destination) || OB_ISNULL(destination->writer_)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      ObCSAsyncIndexProcessor processor(ctx);
      ret = processor.process(rows, *destination);
    }
  }
  return ret;
}

// ---------------------------------------------------------------------------
// commit(): do nothing for now
// ---------------------------------------------------------------------------

int ObCSPluginAsyncIndex::commit()
{
  int ret = common::OB_SUCCESS;
  if (!is_inited_) {
    ret = common::OB_NOT_INIT;
  } else {
    // Periodically trigger GC of fallback schema cache to prevent
    // TenaSchMgrForLi arena memory leak.
    // At commit() time all process() calls have completed and all
    // schema_guard handles are released (ref_cnt == 0), so GC can
    // evict every fallback cache entry and reset the arena.
    static int64_t last_gc_time = 0;
    const int64_t GC_INTERVAL_US = 30L * 1000L * 1000L; // 30 seconds
    const int64_t now = common::ObTimeUtility::current_time();
    if (now - ATOMIC_LOAD(&last_gc_time) > GC_INTERVAL_US) {
      ATOMIC_STORE(&last_gc_time, now);
      schema::ObMultiVersionSchemaService *schema_service =
          ::oceanbase::share::server_service<::oceanbase::share::schema::ObSchemaRuntimeService>() != nullptr
              ? ::oceanbase::share::server_service<::oceanbase::share::schema::ObSchemaRuntimeService>()->get_schema_service()
              : nullptr;
      if (OB_NOT_NULL(schema_service)) {
        int tmp_ret = OB_SUCCESS;
        if (OB_TMP_FAIL(schema_service->try_eliminate_schema_mgr())) {
        }
      }
    }
  }
  return ret;
}
// ---------------------------------------------------------------------------
// Factory function
// ---------------------------------------------------------------------------

ObCSPlugin *create_async_index_plugin()
{
  return OB_NEW(ObCSPluginAsyncIndex, common::ObMemAttr("CSAsyncIdx"));
}

}  // namespace share
}  // namespace oceanbase
