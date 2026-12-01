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

#define USING_LOG_PREFIX SQL_DAS
#include "sql/das/ob_das_insert_op.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "share/rc/ob_server_runtime.h"
#include "sql/engine/dml/ob_dml_service.h"
#include "sql/das/ob_das_domain_utils.h"
#include "sql/das/ob_das_utils.h"
#include "data_plane/access/ob_table_scan_access.h"
#include "data_plane/access/ob_table_scan_param.h"
#include "data_plane/blocksstable/ob_datum_row_factory.h"

namespace oceanbase
{
using namespace common;
using namespace storage;
using namespace share;
namespace sql
{
ObDASInsertOp::ObDASInsertOp(ObIAllocator &op_alloc)
  : ObIDASTaskOp(op_alloc),
    ins_ctdef_(nullptr),
    ins_rtdef_(nullptr),
    result_(nullptr),
    affected_rows_(0),
    is_duplicated_(false)
{
}

int ObDASInsertOp::open_op()
{
  if (local_write_ == nullptr) {
    return OB_STATE_NOT_MATCH;
  }
  return ins_rtdef_->need_fetch_conflict_ ? insert_local_rows_with_fetch() : insert_local_rows();
}

static int append_index_conflict(const ObDASInsCtDef &def,
                                       const common::ObTabletID &tablet,
                                       const ObIArray<uint64_t> &output_ids,
                                       const ObDASInsRtDef &rtdef,
                                       const transaction::ObTxReadSnapshot &snapshot,
                                       blocksstable::ObDatumRow &key,
                                       ObDASConflictIterator &result)
{
  ObArenaAllocator allocator("SqlDupKey");
  ObTableScanParam param;
  param.allocator_ = &allocator;
  param.scan_allocator_ = &allocator;
  param.tablet_id_ = tablet;
  param.index_id_ = def.index_tid_;
  param.schema_version_ = def.schema_version_;
  param.runtime_schema_version_ = rtdef.runtime_schema_version_;
  param.is_get_ = true;
  param.timeout_ = rtdef.timeout_ts_;
  param.reserved_cell_count_ = output_ids.count();
  ObSEArray<DatumLookupKey, 1> keys;
  param.datum_lookup_keys_ = &keys;
  auto *service = share::server_service<common::ObITabletScan>();
  ObNewRowIterator *iter = nullptr;
  blocksstable::ObDatumRow *row = nullptr;
  int ret = OB_SUCCESS;
  if (OB_ISNULL(service)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(keys.push_back({key.storage_datums_, def.rowkey_cnt_, 0}))) {
  } else if (OB_FAIL(param.column_ids_.assign(output_ids))) {
  } else if (OB_FAIL(param.snapshot_.assign(snapshot))) {
  } else if (OB_FAIL(service->table_scan(param, iter))) {
  } else if (OB_FAIL(data_plane::table_scan_next_datum_row(iter, row))) {
    if (ret == OB_ITER_END) {
      ret = OB_TRANSACTION_SET_VIOLATION;
    }
  } else if (OB_FAIL(result.add_local_row(*row))) {
  }
  if (iter != nullptr) {
    const int cleanup = service->revert_scan_iter(iter);
    if (OB_SUCC(ret)) {
      ret = cleanup;
    }
  }
  return ret;
}

static bool supports_local_index_insert(const ObDASInsCtDef &index, bool ignore)
{
  const auto table = index.table_param_.get_data_table();
  const auto type = table.get_index_type();
  return schema::is_ordinary_local_storage_index(type)
      || type == schema::INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY
      || schema::is_local_vec_ivf_index(type) || schema::is_local_vec_hnsw_index(type)
      || schema::is_vec_rowkey_vid_type(type) || schema::is_vec_vid_rowkey_type(type)
      || (!ignore && (table.is_spatial_index() || schema::is_local_fts_index(type)
                      || schema::is_multivalue_index_aux(type)));
}

int ObDASInsertOp::insert_local_rows_with_fetch()
{
  const auto &ctdef = *ins_ctdef_;
  const auto &rtdef = *ins_rtdef_;
  const auto table = ctdef.table_param_.get_data_table();
  const auto supports_trial = [](const ObDASInsCtDef &def, const ObDASInsRtDef &runtime) {
    return !runtime.prelock_ && runtime.ddl_task_id_ == 0
        && !runtime.is_for_foreign_key_check_ && !is_inner_table(def.table_id_);
  };
  const auto index_type = table.get_index_type();
  if (!supports_trial(ctdef, rtdef)
      || (table.is_storage_index_table() && index_type != schema::INDEX_TYPE_NORMAL_GLOBAL
          && index_type != schema::INDEX_TYPE_UNIQUE_GLOBAL)) {
    return OB_NOT_SUPPORTED;
  }
  if (related_ctdefs_.count() != related_rtdefs_.count()
      || related_ctdefs_.count() != related_tablet_ids_.count()) {
    return OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; i < related_ctdefs_.count(); ++i) {
    const auto &index = static_cast<const ObDASInsCtDef &>(*related_ctdefs_.at(i));
    const auto &runtime = static_cast<const ObDASInsRtDef &>(*related_rtdefs_.at(i));
    const auto index_table = index.table_param_.get_data_table();
    if (index_table.is_no_need_update_vector_index()) {
      continue;
    }
    if (!supports_trial(index, runtime) || !supports_local_index_insert(index, ctdef.is_ignore_)) {
      return OB_NOT_SUPPORTED;
    }
  }

  const auto &columns = ctdef.table_param_.get_col_descs();
  ObSEArray<int32_t, 8> projection;
  int ret = OB_SUCCESS;
  if (table.has_async_index() && OB_FAIL(wait_for_native_index_writes(table.get_schema_version(), rtdef.timeout_ts_))) {
    return ret;
  }
  // Use the stored row when a conflict lookup needs columns outside the
  // physical key, such as partition columns on a heap table.
  bool project_root_key = index_type != schema::INDEX_TYPE_UNIQUE_GLOBAL;
  for (int64_t i = 0; project_root_key && i < ctdef.table_rowkey_cids_.count(); ++i) {
    const auto column_id = ctdef.table_rowkey_cids_.at(i);
    int32_t index = 0;
    for (; index < ctdef.rowkey_cnt_ && columns.at(index).col_id_ != column_id; ++index) {
    }
    if (index == ctdef.rowkey_cnt_) {
      project_root_key = false;
    } else if (OB_FAIL(projection.push_back(index))) {
      return ret;
    }
  }
  if (project_root_key && projection.empty()) {
    return OB_ERR_UNEXPECTED;
  }
  void *memory = op_alloc_.alloc(sizeof(ObDASConflictIterator));
  if (memory == nullptr) {
    return OB_ALLOCATE_MEMORY_FAILED;
  }
  auto *result = new (memory) ObDASConflictIterator(ctdef.table_rowkey_types_, op_alloc_);
  result_ = result;

  ObDASDMLIterator iter(&ctdef, insert_buffer_, op_alloc_, srs_provider_, lob_read_options_,
                        get_vec_datum_kind() == DAS_VEC_DATUM_TEXT);
  const auto try_rows = [&](const ObDASInsCtDef &def, const ObDASInsRtDef &runtime,
                            const ObTabletID &tablet, const bool root, const bool capture_conflicts) {
    int ret = OB_SUCCESS;
    const auto &columns = def.table_param_.get_col_descs();
    const auto schema = data_plane::LocalWriteSchema::from(def.table_param_.get_data_table());
    const auto write = [&](data_plane::LocalWriteMode mode, const blocksstable::ObDatumRow *rows,
                           const int64_t count, int64_t *applied = nullptr) {
      return local_write_->write_rows(mode, tablet, schema, *snapshot_, runtime.timeout_ts_,
          columns, def.rowkey_cnt_, rows, count, nullptr, -1, nullptr, applied);
    };
    blocksstable::ObDatumRow *rows = nullptr;
    int64_t count = 0;
    while (OB_SUCC(ret) && OB_SUCC(iter.get_next_rows(rows, count))) {
      int64_t applied = 0;
      if (!capture_conflicts) {
        ret = ObDMLService::insert_local_rows(*local_write_, tablet, def, *snapshot_, runtime.timeout_ts_, rows, count);
      } else {
        ret = write(data_plane::LocalWriteMode::INSERT, rows, count, &applied);
      }
      if (root) {
        affected_rows_ += applied;
      }
      if (ret == OB_ERR_PRIMARY_KEY_DUPLICATE && capture_conflicts) {
        // A large batch can span WAL records. Retry only the unapplied tail.
        ret = OB_SUCCESS;
        for (int64_t i = applied; OB_SUCC(ret) && i < count; ++i) {
          auto &row = rows[i];
          if (OB_FAIL(write(data_plane::LocalWriteMode::INSERT, &row, 1))) {
            if (ret == OB_ERR_PRIMARY_KEY_DUPLICATE) {
              if (OB_FAIL(write(data_plane::LocalWriteMode::LOCK, &row, 1))) {
              } else if (root && project_root_key) {
                ret = result->add_local_row(row, &projection);
              } else {
                transaction::ObTxReadSnapshot view;
                if (OB_FAIL(local_write_->refresh_statement_read(view))) {
                } else {
                  ret = append_index_conflict(def, tablet, ctdef.table_rowkey_cids_, runtime,
                                              view, row, *result);
                }
              }
              if (OB_SUCC(ret)) {
                is_duplicated_ = true;
              }
            }
          } else if (root) {
            ++affected_rows_;
          }
        }
      }
    }
    return ret == OB_ITER_END ? OB_SUCCESS : ret;
  };
  ret = try_rows(ctdef, rtdef, tablet_id_, true, true);
  for (int pass = 0; OB_SUCC(ret) && pass < 2; ++pass) {
    for (int64_t i = 0; OB_SUCC(ret) && i < related_ctdefs_.count(); ++i) {
      const auto &index = static_cast<const ObDASInsCtDef &>(*related_ctdefs_.at(i));
      const auto &runtime = static_cast<const ObDASInsRtDef &>(*related_rtdefs_.at(i));
      const auto index_table = index.table_param_.get_data_table();
      const bool unique = index_table.is_unique_index();
      if (index_table.is_no_need_update_vector_index() || (pass == 0) != unique || (!unique && is_duplicated_)) {
      } else if (OB_FAIL(iter.rewind(&index, nullptr))) {
      } else {
        ret = try_rows(index, runtime, related_tablet_ids_.at(i), false, unique);
      }
    }
  }
  return ret;
}

int ObDASInsertOp::insert_local_rows_ignoring_duplicates()
{
  ObDASWriteBuffer::Iterator input;
  const ObDASWriteBuffer::DmlRow *source = nullptr;
  blocksstable::ObDatumRow row;
  ObArenaAllocator row_allocator("IgnoreInsertRow");
  int ret = insert_buffer_.begin(input);
  const auto write_row = [&](const ObTabletID &tablet, const ObDASInsCtDef &def,
                             const ObDASInsRtDef &runtime) {
    int ret = OB_SUCCESS;
    const auto &projection = def.new_row_projector_;
    const auto table = def.table_param_.get_data_table();
    if (table.is_domain_index() && schema::is_local_vec_hnsw_index(table.get_index_type())) {
      ObDomainDMLParam param(row_allocator, &projection, input, &def, ins_ctdef_, srs_provider_, lob_read_options_);
      param.force_text_embedding_ = get_vec_datum_kind() == DAS_VEC_DATUM_TEXT;
      ObDomainDMLIterator *domain = nullptr;
      const ObDomainDMLIterator::ObDomainIndexRow *rows = nullptr;
      if (OB_FAIL(ObDomainDMLIterator::create_domain_dml_iterator(param, domain))) {
      } else if (OB_FAIL(domain->prepare_domain_record(source, rows))) {
      } else {
        for (int64_t i = 0; OB_SUCC(ret) && i < rows->count(); ++i) {
          ret = ObDMLService::insert_local_rows(
              *local_write_, tablet, def, *snapshot_, runtime.timeout_ts_, rows->at(i), 1);
        }
      }
      if (domain != nullptr) {
        domain->~ObDomainDMLIterator();
      }
    } else if (!row.is_valid() && OB_FAIL(row.init(projection.count()))) {
    } else if (OB_FAIL(row.reserve(projection.count()))) {
    } else {
      row.reuse();
      row.count_ = projection.count();
      if (OB_FAIL(ObDASUtils::project_storage_row(def, *source, projection, row_allocator, row))) {
      } else {
        ret = local_write_->write_rows(data_plane::LocalWriteMode::INSERT, tablet,
            data_plane::LocalWriteSchema::from(def.table_param_.get_data_table()), *snapshot_, runtime.timeout_ts_,
            def.table_param_.get_col_descs(), def.rowkey_cnt_, &row, 1);
      }
    }
    return ret;
  };
  while (OB_SUCC(ret) && OB_SUCC(input.get_next_row(source))) {
    row_allocator.reuse();
    if (OB_FAIL(local_write_->begin_statement_savepoint())) {
    } else if (OB_FAIL(write_row(tablet_id_, *ins_ctdef_, *ins_rtdef_))) {
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < related_ctdefs_.count(); ++i) {
        const auto &index = static_cast<const ObDASInsCtDef &>(*related_ctdefs_.at(i));
        if (!index.table_param_.get_data_table().is_no_need_update_vector_index()) {
          ret = write_row(related_tablet_ids_.at(i), index,
                          static_cast<const ObDASInsRtDef &>(*related_rtdefs_.at(i)));
        }
      }
    }
    if (ret == OB_ERR_PRIMARY_KEY_DUPLICATE) {
      ret = local_write_->finish_statement_savepoint(true);
    } else if (OB_SUCC(ret) && OB_SUCC(local_write_->finish_statement_savepoint(false))) {
      ++affected_rows_;
    }
  }
  return ret == OB_ITER_END ? OB_SUCCESS : ret;
}

int ObDASInsertOp::insert_local_rows()
{
  const auto &ctdef = *ins_ctdef_;
  const auto &rtdef = *ins_rtdef_;
  const auto table = ctdef.table_param_.get_data_table();
  const auto supports_insert = [](const ObDASInsCtDef &def, const ObDASInsRtDef &runtime) {
    return !runtime.use_put_ && !runtime.need_fetch_conflict_ && !runtime.prelock_
        && runtime.ddl_task_id_ == 0 && !runtime.is_for_foreign_key_check_
        && !is_inner_table(def.table_id_);
  };
  const auto type = table.get_index_type();
  if (!supports_insert(ctdef, rtdef)
      || (table.is_storage_index_table()
          && type != schema::INDEX_TYPE_NORMAL_GLOBAL && type != schema::INDEX_TYPE_UNIQUE_GLOBAL
          && !schema::is_vec_index_id_type(type))) {
    return OB_NOT_SUPPORTED;
  }
  if (related_ctdefs_.count() != related_rtdefs_.count()
      || related_ctdefs_.count() != related_tablet_ids_.count()) {
    return OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; i < related_ctdefs_.count(); ++i) {
    const auto *index = static_cast<const ObDASInsCtDef *>(related_ctdefs_.at(i));
    const auto *runtime = static_cast<const ObDASInsRtDef *>(related_rtdefs_.at(i));
    if (index == nullptr || runtime == nullptr || !related_tablet_ids_.at(i).is_valid()) {
      return OB_ERR_UNEXPECTED;
    }
    if (index->table_param_.get_data_table().is_no_need_update_vector_index()) {
      continue;
    }
    if (!supports_insert(*index, *runtime) || !supports_local_index_insert(*index, ctdef.is_ignore_)) {
      return OB_NOT_SUPPORTED;
    }
  }

  int ret = OB_SUCCESS;
  if (table.has_async_index() && OB_FAIL(wait_for_native_index_writes(table.get_schema_version(), rtdef.timeout_ts_))) {
    return ret;
  }
  if (ctdef.is_ignore_) {
    return insert_local_rows_ignoring_duplicates();
  }

  // Each native batch waits for WAL durability before sending the next batch.
  constexpr int64_t max_batch_size = 1024;
  ObDASDMLIterator iter(&ctdef, insert_buffer_, op_alloc_, srs_provider_, lob_read_options_,
                        get_vec_datum_kind() == DAS_VEC_DATUM_TEXT, max_batch_size);
  const auto insert_tablet = [&](const ObTabletID &tablet, const ObDASInsCtDef &def,
                                 const int64_t deadline, int64_t &affected) {
    int ret = OB_SUCCESS;
    blocksstable::ObDatumRow *rows = nullptr;
    int64_t count = 0;
    while (OB_SUCC(ret)) {
      if (OB_FAIL(iter.get_next_rows(rows, count))) {
      } else if (OB_FAIL(ObDMLService::insert_local_rows(
          *local_write_, tablet, def, *snapshot_, deadline, rows, count))) {
      } else {
        affected += count;
      }
    }
    return ret == OB_ITER_END ? OB_SUCCESS : ret;
  };

  int64_t affected = 0;
  ret = insert_tablet(tablet_id_, ctdef, rtdef.timeout_ts_, affected);
  for (int64_t i = 0; OB_SUCC(ret) && i < related_ctdefs_.count(); ++i) {
    const auto &index = static_cast<const ObDASInsCtDef &>(*related_ctdefs_.at(i));
    const auto &runtime = static_cast<const ObDASInsRtDef &>(*related_rtdefs_.at(i));
    if (index.table_param_.get_data_table().is_no_need_update_vector_index()) {
      continue;
    }
    int64_t index_affected = 0;
    if (OB_FAIL(iter.rewind(&index, nullptr))) {
    } else if (OB_FAIL(insert_tablet(related_tablet_ids_.at(i), index,
                                   runtime.timeout_ts_, index_affected))) {
    } else if (!index.table_param_.get_data_table().is_domain_index() && index_affected != affected) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  if (OB_SUCC(ret)) {
    affected_rows_ = affected;
  }
  return ret;
}

int ObDASInsertOp::release_op()
{
  int ret = OB_SUCCESS;
  if (result_ != NULL) {
    result_->reset();
    result_ = NULL;
  }
  return ret;
}

int ObDASInsertOp::record_task_result_to_rtdef()
{
  int ret = OB_SUCCESS;
  ins_rtdef_->affected_rows_ += affected_rows_;
  ins_rtdef_->is_duplicated_ |= is_duplicated_;
  return ret;
}
int ObDASInsertOp::init_task_info(uint32_t row_extend_size)
{
  int ret = OB_SUCCESS;
  if (!insert_buffer_.is_inited()
      && OB_FAIL(insert_buffer_.init(op_alloc_, row_extend_size, "DASInsertBuffer"))) {
  }
  return ret;
}

int ObDASInsertOp::write_row(const ExprFixedArray &row,
                             ObEvalCtx &eval_ctx,
                             ObChunkDatumStore::StoredRow *&stored_row)
{
  int ret = OB_SUCCESS;
  bool added = false;
  if (!insert_buffer_.is_inited()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(insert_buffer_.add_row(row, &eval_ctx, stored_row, true))) {
  }
  return ret;
}

void ObDASConflictIterator::reset()
{
  local_rows_.reset();
  local_index_ = 0;
}

int ObDASConflictIterator::add_local_row(const ObDatumRow &row, const ObIArray<int32_t> *projector)
{
  const int64_t count = output_types_.count();
  if ((projector == nullptr ? row.get_column_count() : projector->count()) != count) {
    return OB_ERR_UNEXPECTED;
  }
  int ret = OB_SUCCESS;
  ObDatumRow *copy = nullptr;
  if (OB_FAIL(data_plane::create_datum_row(allocator_, count, copy))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < count; ++i) {
    const int32_t index = projector == nullptr ? static_cast<int32_t>(i) : projector->at(i);
    ret = copy->storage_datums_[i].deep_copy(row.storage_datums_[index], allocator_);
  }
  if (OB_SUCC(ret)) {
    ret = local_rows_.push_back(copy);
  }
  return ret;
}

int ObDASConflictIterator::get_next_row(ObDatumRow *&row)
{
  if (local_index_ < local_rows_.count()) {
    row = local_rows_.at(local_index_++);
    return OB_SUCCESS;
  }
  return OB_ITER_END;
}

}  // namespace sql
}  // namespace oceanbase
