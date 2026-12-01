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
#include "sql/das/ob_das_delete_op.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "share/rc/ob_server_runtime.h"
#include "sql/das/ob_das_domain_utils.h"
#include "sql/engine/dml/ob_dml_service.h"
#include "share/schema/ob_schema_struct.h"
namespace oceanbase
{
using namespace common;
using namespace storage;
using namespace share;
namespace sql
{
ObDASDeleteOp::ObDASDeleteOp(ObIAllocator &op_alloc)
  : ObIDASTaskOp(op_alloc),
    del_ctdef_(nullptr),
    del_rtdef_(nullptr),
    write_buffer_(),
    affected_rows_(0)
{
}

int ObDASDeleteOp::open_op()
{
  int ret = OB_SUCCESS;
  int64_t affected_rows = 0;
  common::ObSEArray<ObFTDocWordInfo, 4> doc_word_infos;
  doc_word_infos.set_attr(lib::ObMemAttr("FTDocWInfo"));
  ObDASDMLIterator dml_iter(
      del_ctdef_, write_buffer_, op_alloc_, srs_provider_,
      lob_read_options_);
  if (local_write_ == nullptr) {
    return OB_STATE_NOT_MATCH;
  }
  const auto data_table = del_ctdef_->table_param_.get_data_table();
  if (del_ctdef_->is_ignore_ || del_rtdef_->prelock_ || del_rtdef_->is_for_foreign_key_check_) {
    return OB_NOT_SUPPORTED;
  }
  if (related_ctdefs_.count() != related_rtdefs_.count()
      || related_ctdefs_.count() != related_tablet_ids_.count()) {
    return OB_ERR_UNEXPECTED;
  }
  const auto delete_tablet = [&](const ObTabletID &tablet, const ObDASDelCtDef &def,
                                 const int64_t deadline, bool record_index_deletion,
                                 int64_t &affected) {
    int ret = OB_SUCCESS;
    blocksstable::ObDatumRow *rows = nullptr;
    int64_t count = 0;
    const auto table = def.table_param_.get_data_table();
    const bool check_batch_count = del_ctdef_->is_batch_stmt_ && &def == del_ctdef_;
    while (OB_SUCC(ret)) {
      if (OB_FAIL(dml_iter.get_next_rows(rows, count))) {
      } else {
        int64_t batch_affected = 0;
        ret = record_index_deletion
            ? ObDMLService::insert_local_rows(*local_write_, tablet, def, *snapshot_, deadline, rows, count)
            : local_write_->write_rows(data_plane::LocalWriteMode::DELETE, tablet, data_plane::LocalWriteSchema::from(table),
                                      *snapshot_, deadline, def.table_param_.get_col_descs(),
                                      def.rowkey_cnt_, rows, count, nullptr, -1, nullptr, nullptr,
                                      check_batch_count ? &batch_affected : nullptr);
        if (OB_SUCC(ret)) {
          if (check_batch_count && batch_affected != count) {
            // SQL has already counted the scanned rows in each statement's cursor.
            ret = OB_BATCHED_MULTI_STMT_ROLLBACK;
          } else {
            affected += count;
          }
        }
      }
    }
    return ret == OB_ITER_END ? OB_SUCCESS : ret;
  };
  if (data_table.has_async_index()
      && OB_FAIL(wait_for_native_index_writes(data_table.get_schema_version(), del_rtdef_->timeout_ts_))) {
  } else {
    ret = delete_tablet(tablet_id_, *del_ctdef_, del_rtdef_->timeout_ts_,
                        false /* record_index_deletion */, affected_rows);
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < related_ctdefs_.count(); ++i) {
    const auto *index = static_cast<const ObDASDelCtDef *>(related_ctdefs_.at(i));
    const auto *runtime = static_cast<const ObDASDelRtDef *>(related_rtdefs_.at(i));
    const auto &tablet = related_tablet_ids_.at(i);
    if (index == nullptr || runtime == nullptr || !tablet.is_valid()) {
      return OB_ERR_UNEXPECTED;
    }
    const auto type = index->table_param_.get_data_table().get_index_type();
    if (index->table_param_.get_data_table().is_no_need_update_vector_index()) {
      continue;
    }
    if (index->is_ignore_ || runtime->prelock_ || runtime->is_for_foreign_key_check_
        || (!schema::is_ordinary_local_storage_index(type)
            && type != schema::INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY
            && !schema::is_local_vec_ivf_index(type)
            && !schema::is_vec_rowkey_vid_type(type)
            && !schema::is_vec_vid_rowkey_type(type)
            && !index->table_param_.get_data_table().is_spatial_index()
            && !schema::is_local_fts_index(type)
            && !schema::is_multivalue_index_aux(type)
            && !schema::is_vec_delta_buffer_type(type)
            && !schema::is_local_hybrid_vec_index(type))) {
      return OB_NOT_SUPPORTED;
    }
    const auto index_table = index->table_param_.get_data_table();
    const bool domain = index_table.is_domain_index();
    const bool record_index_deletion = index_table.is_vector_delta_buffer()
        || schema::is_hybrid_vec_index_log_type(type);
    int64_t index_affected = 0;
    if (domain && doc_word_infos.empty()
        && OB_FAIL(ObDASDomainUtils::build_ft_doc_word_infos(snapshot_, related_ctdefs_,
                   related_tablet_ids_, del_ctdef_->is_main_table_in_fts_ddl_, doc_word_infos))) {
    } else if (OB_FAIL(dml_iter.rewind(index, domain ? &doc_word_infos.at(i) : nullptr))) {
    } else if (OB_FAIL(delete_tablet(tablet, *index, runtime->timeout_ts_,
                                     record_index_deletion, index_affected))) {
    } else if (!domain && index_affected != affected_rows) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  if (OB_SUCC(ret)) {
    affected_rows_ = affected_rows;
  }
  return ret;
}

int ObDASDeleteOp::record_task_result_to_rtdef()
{
  int ret = OB_SUCCESS;
  del_rtdef_->affected_rows_ += affected_rows_;
  return ret;
}

int ObDASDeleteOp::release_op()
{
  int ret = OB_SUCCESS;
  return ret;
}

int ObDASDeleteOp::init_task_info(uint32_t row_extend_size)
{
  int ret = OB_SUCCESS;
  if (!write_buffer_.is_inited()
      && OB_FAIL(write_buffer_.init(op_alloc_, row_extend_size, "DASDeleteBuffer"))) {
  }
  return ret;
}

int ObDASDeleteOp::write_row(const ExprFixedArray &row,
                             ObEvalCtx &eval_ctx,
                             ObChunkDatumStore::StoredRow *&stored_row)
{
  int ret = OB_SUCCESS;
  if (!write_buffer_.is_inited()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(write_buffer_.add_row(row, &eval_ctx, stored_row, true))) {
  }
  return ret;
}

}  // namespace sql
}  // namespace oceanbase
