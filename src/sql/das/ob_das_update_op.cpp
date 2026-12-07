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
#include "sql/das/ob_das_update_op.h"
#include "data_plane/blocksstable/ob_datum_row_factory.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "share/rc/ob_server_runtime.h"
#include "sql/das/ob_das_domain_utils.h"
#include "src/sql/engine/px/ob_dfo.h"
#include "sql/engine/dml/ob_dml_service.h"
#include "sql/das/ob_das_dml_vec_iter.h"

namespace oceanbase
{
using namespace common;
using namespace storage;
using namespace share;
namespace sql
{

class ObDASUpdIterator : public blocksstable::ObDatumRowIterator
{
public:
  ObDASUpdIterator(const ObDASUpdCtDef *das_ctdef,
                   ObDASWriteBuffer &write_buffer,
                   ObIAllocator &alloc,
                   common::ObISrsProvider *srs_provider,
                   const common::ObLobReadOptions *lob_read_options)
    : das_ctdef_(das_ctdef),
      write_buffer_(write_buffer),
      old_row_(nullptr),
      new_row_(nullptr),
      old_rows_(nullptr),
      new_rows_(nullptr),
      got_row_count_(0),
      domain_iter_(nullptr),
      ft_doc_word_info_(nullptr),
      got_old_row_(false),
      iter_has_built_(false),
      is_main_table_in_fts_ddl_(das_ctdef->is_main_table_in_fts_ddl_),
      allocator_(alloc),
      srs_provider_(srs_provider),
      lob_read_options_(lob_read_options)
  {
    batch_size_ = MIN(write_buffer_.get_row_cnt(), DEFAULT_BATCH_SIZE);
  }
  virtual ~ObDASUpdIterator();

  virtual int get_next_row(blocksstable::ObDatumRow *&row) override;
  virtual int get_next_rows(blocksstable::ObDatumRow *&rows, int64_t &row_count) override;

  ObDASWriteBuffer &get_write_buffer() { return write_buffer_; }
  common::ObISrsProvider *get_srs_provider() const { return srs_provider_; }
  const common::ObLobReadOptions *get_lob_read_options() const
  {
    return lob_read_options_;
  }
  int rewind(const ObDASDMLBaseCtDef *das_ctdef, const ObFTDocWordInfo *ft_doc_word_info)
  {
    int ret = common::OB_SUCCESS;
    old_row_ = nullptr;
    new_row_ = nullptr;
#define FREE_ROW_PTR(row_ptr)     \
  if (nullptr != row_ptr) {       \
    allocator_.free(row_ptr);     \
    row_ptr = nullptr;            \
  }
    FREE_ROW_PTR(old_rows_);
    FREE_ROW_PTR(new_rows_);
#undef FREE_ROW_PTR
    got_old_row_ = false;
    iter_has_built_ = false;
    ft_doc_word_info_ = ft_doc_word_info;
    das_ctdef_ = static_cast<const ObDASUpdCtDef*>(das_ctdef);
    if (OB_NOT_NULL(domain_iter_)) {
      if (!das_ctdef->table_param_.get_data_table().is_domain_index()) {
        // This table isn't domain index, nothing to do.
      } else if (domain_iter_->is_same_domain_type(das_ctdef)) {
        // The das_ctdef and das_ctdef_ are either full-text search or multi-value index.
        ObDomainDMLMode mode = ObDomainDMLMode::DOMAIN_DML_MODE_DEFAULT;
        if (das_ctdef->table_param_.get_data_table().is_fts_index()) {
          static_cast<ObFTDMLIterator *>(domain_iter_)->set_ft_doc_word_info(ft_doc_word_info_);
          if (!got_old_row_ && !is_main_table_in_fts_ddl_) {
            mode = ObDomainDMLMode::DOMAIN_DML_MODE_FT_SCAN;
          }
        }
        domain_iter_->set_ctdef(das_ctdef_,
                                &(got_old_row_ ? das_ctdef_->new_row_projector_
                                               : das_ctdef_->old_row_projector_),
                                mode);
        if (OB_FAIL(domain_iter_->rewind())) {
        }
      } else {
        // need to reset domain iter
        domain_iter_->~ObDomainDMLIterator();
        domain_iter_ = nullptr;
      }
    }
    return ret;
  }
private:
  // domain index
  int get_next_domain_index_row(blocksstable::ObDatumRow *&row);
  int get_next_domain_index_rows(ObDatumRow *&rows, int64_t &row_count);
private:
  static const int64_t DEFAULT_BATCH_SIZE = 256;
  const ObDASUpdCtDef *das_ctdef_;
  ObDASWriteBuffer &write_buffer_;
  blocksstable::ObDatumRow *old_row_;
  blocksstable::ObDatumRow *new_row_;
  blocksstable::ObDatumRow *old_rows_;
  blocksstable::ObDatumRow *new_rows_;
  int64_t got_row_count_;
  ObDASWriteBuffer::Iterator result_iter_;
  ObDomainDMLIterator *domain_iter_;
  const ObFTDocWordInfo *ft_doc_word_info_;
  bool got_old_row_;
  bool iter_has_built_;
  bool is_main_table_in_fts_ddl_;
  common::ObIAllocator &allocator_;
  common::ObISrsProvider *srs_provider_;
  const common::ObLobReadOptions *lob_read_options_;
  int64_t batch_size_;
};

int ObDASUpdIterator::get_next_row(blocksstable::ObDatumRow *&row)
{
  int ret = OB_SUCCESS;
  const ObChunkDatumStore::StoredRow *sr = NULL;

  if (OB_UNLIKELY(das_ctdef_->table_param_.get_data_table().is_domain_index())) {
    if (OB_FAIL(get_next_domain_index_row(row))) {
      if (OB_ITER_END != ret) {
      }
    }
  } else if (!got_old_row_) {
    got_old_row_ = true;
    if (OB_ISNULL(old_row_)) {
      if (OB_FAIL(data_plane::create_datum_row(allocator_, das_ctdef_->old_row_projector_.count(), old_row_))) {
      } else if (OB_FAIL(write_buffer_.begin(result_iter_))) {
      }
    }

    if (OB_SUCC(ret) && OB_ISNULL(new_row_)) {
      if (OB_FAIL(data_plane::create_datum_row(allocator_, das_ctdef_->new_row_projector_.count(), new_row_))) {
      }
    }

    if (OB_SUCC(ret)) {
      if (OB_FAIL(result_iter_.get_next_row(sr))) {
        if (OB_ITER_END != ret) {
        }
      } else if (OB_FAIL(ObDASUtils::project_storage_row(*das_ctdef_,
                                                         *sr,
                                                         das_ctdef_->old_row_projector_,
                                                         allocator_,
                                                         *old_row_))) {
      } else if (OB_FAIL(ObDASUtils::project_storage_row(*das_ctdef_,
                                                         *sr,
                                                         das_ctdef_->new_row_projector_,
                                                         allocator_,
                                                         *new_row_))) {
      } else {
        row = old_row_;
      }
    }
  } else {
    got_old_row_ = false;
    if (OB_ISNULL(new_row_)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      row = new_row_;
    }
  }
  return ret;
}

int ObDASUpdIterator::get_next_rows(blocksstable::ObDatumRow *&rows, int64_t &row_count)
{
  int ret = OB_SUCCESS;
  const ObChunkDatumStore::StoredRow *sr = NULL;
  const bool is_domain_index = das_ctdef_->table_param_.get_data_table().is_domain_index();
  row_count = 0;

  if (1 == batch_size_) {
    if (OB_FAIL(get_next_row(rows))) {
      if (OB_ITER_END != ret) {
      }
    } else {
      row_count = 1;
    }
  } else if (is_domain_index) {
    if (OB_FAIL(get_next_domain_index_rows(rows, row_count))) {
    }
  } else if (!got_old_row_) {
    got_old_row_ = true;
    if (OB_ISNULL(old_rows_)) {
      if (OB_FAIL(data_plane::create_datum_rows(allocator_, batch_size_, das_ctdef_->old_row_projector_.count(), old_rows_))) {
      } else if (OB_FAIL(write_buffer_.begin(result_iter_))) {
      }
    }

    if (OB_SUCC(ret) && OB_ISNULL(new_rows_)) {
      if (OB_FAIL(data_plane::create_datum_rows(allocator_, batch_size_, das_ctdef_->new_row_projector_.count(), new_rows_))) {
      }
    }
    while (OB_SUCC(ret) && row_count < batch_size_) {
      if (OB_FAIL(result_iter_.get_next_row(sr))) {
        if (OB_ITER_END != ret) {
        }
      } else if (OB_FAIL(ObDASUtils::project_storage_row(*das_ctdef_,
                                                         *sr,
                                                         das_ctdef_->old_row_projector_,
                                                         allocator_,
                                                         old_rows_[row_count]))) {
      } else if (OB_FAIL(ObDASUtils::project_storage_row(*das_ctdef_,
                                                         *sr,
                                                         das_ctdef_->new_row_projector_,
                                                         allocator_,
                                                         new_rows_[row_count]))) {
      } else {
        ++row_count;
        got_row_count_ = row_count;
      }
    }
    if (OB_SUCC(ret) || OB_LIKELY(OB_ITER_END == ret)) {
      if (0 == row_count) {
        ret = OB_ITER_END;
      } else {
        rows = old_rows_;
        ret = OB_SUCCESS;
      }
    }
  } else {
    got_old_row_ = false;
    if (OB_ISNULL(new_rows_)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      rows = new_rows_;
      row_count = got_row_count_; 
      got_row_count_ = 0;
    }
  }
  return ret;
}

ObDASUpdIterator::~ObDASUpdIterator()
{
  if (nullptr != domain_iter_) {
    domain_iter_->~ObDomainDMLIterator();
    domain_iter_ = nullptr;
  }
}

int ObDASUpdIterator::get_next_domain_index_row(ObDatumRow *&row)
{
  int ret = OB_SUCCESS;
  if (!iter_has_built_) {
    if (OB_FAIL(write_buffer_.begin(result_iter_))) {
    } else {
      iter_has_built_ = true;
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_ISNULL(domain_iter_)){
      const IntFixedArray &cur_proj = got_old_row_ ? das_ctdef_->new_row_projector_ : das_ctdef_->old_row_projector_;
      ObDomainDMLParam param(
          allocator_, &cur_proj, result_iter_, das_ctdef_,
          nullptr/*main_ctdef*/, srs_provider_, lob_read_options_);
      if (das_ctdef_->table_param_.get_data_table().is_fts_index() && !got_old_row_) {
        param.mode_ = is_main_table_in_fts_ddl_ ? ObDomainDMLMode::DOMAIN_DML_MODE_DEFAULT : ObDomainDMLMode::DOMAIN_DML_MODE_FT_SCAN;
        param.ft_doc_word_info_ = ft_doc_word_info_;
      }
      if (OB_FAIL(ObDomainDMLIterator::create_domain_dml_iterator(param, domain_iter_))) {
      }
    }
    if (FAILEDx(domain_iter_->get_next_domain_row(row))) {
      if (OB_ITER_END != ret) {
      } else if (!got_old_row_) {
        // ret == OB_ITER_END, old row is finished, get next new row
        iter_has_built_ = false;
        got_old_row_ = true;
        domain_iter_->set_row_projector(&(das_ctdef_->new_row_projector_));
        sql::ObEmbeddedVecDMLIterator* tmp_iter = dynamic_cast<sql::ObEmbeddedVecDMLIterator *>(domain_iter_);
        if (OB_NOT_NULL(tmp_iter)) {
          tmp_iter->is_old_row_ = false;
        }
        if (OB_FAIL(domain_iter_->change_domain_dml_mode(ObDomainDMLMode::DOMAIN_DML_MODE_DEFAULT))) {
        } else {
          ret = OB_ITER_END;
        }
      }
    }
  }
  return ret;
}

int ObDASUpdIterator::get_next_domain_index_rows(ObDatumRow *&rows, int64_t &row_count)
{
  int ret = OB_SUCCESS;
  if (!iter_has_built_) {
    if (OB_FAIL(write_buffer_.begin(result_iter_))) {
    } else {
      iter_has_built_ = true;
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_ISNULL(domain_iter_)) {
      const IntFixedArray &cur_proj = got_old_row_ ? das_ctdef_->new_row_projector_ : das_ctdef_->old_row_projector_;
      ObDomainDMLParam param(
          allocator_, &cur_proj, result_iter_, das_ctdef_,
          nullptr/*main_ctdef*/, srs_provider_, lob_read_options_);
      if (das_ctdef_->table_param_.get_data_table().is_fts_index() && !got_old_row_) {
        param.mode_ = is_main_table_in_fts_ddl_ ? ObDomainDMLMode::DOMAIN_DML_MODE_DEFAULT : ObDomainDMLMode::DOMAIN_DML_MODE_FT_SCAN;
        param.ft_doc_word_info_ = ft_doc_word_info_;
      }
      if (OB_FAIL(ObDomainDMLIterator::create_domain_dml_iterator(param, domain_iter_))) {
      }
    }
    if (FAILEDx(domain_iter_->get_next_domain_rows(rows, row_count))) {
      if (OB_ITER_END != ret) {
      } else if (!got_old_row_) {
        // ret == OB_ITER_END, old row is finished, get next new row
        iter_has_built_ = false;
        got_old_row_ = true;
        domain_iter_->set_row_projector(&(das_ctdef_->new_row_projector_));
        sql::ObEmbeddedVecDMLIterator* tmp_iter = dynamic_cast<sql::ObEmbeddedVecDMLIterator *>(domain_iter_);
        if (OB_NOT_NULL(tmp_iter)) {
          tmp_iter->is_old_row_ = false;
        }
        if (OB_FAIL(domain_iter_->change_domain_dml_mode(ObDomainDMLMode::DOMAIN_DML_MODE_DEFAULT))) {
        } else {
          ret = OB_ITER_END;
        }
      }
    }
  }
  return ret;
}

ObDASUpdateOp::ObDASUpdateOp(ObIAllocator &op_alloc)
  : ObIDASTaskOp(op_alloc),
    upd_ctdef_(nullptr),
    upd_rtdef_(nullptr),
    write_buffer_(),
    affected_rows_(0)
{
}

int ObDASUpdateOp::open_op()
{
  int ret = OB_SUCCESS;
  int64_t affected_rows = 0;
  common::ObSEArray<ObFTDocWordInfo, 4> doc_word_infos;
  doc_word_infos.set_attr(lib::ObMemAttr("FTDocWInfo"));
  ObDASUpdIterator upd_iter(
      upd_ctdef_, write_buffer_, op_alloc_, srs_provider_,
      lob_read_options_);
  if (local_write_ == nullptr) {
    return OB_STATE_NOT_MATCH;
  }
  const auto data_table = upd_ctdef_->table_param_.get_data_table();
  const auto index_type = data_table.get_index_type();
  const bool global_index = index_type == schema::INDEX_TYPE_NORMAL_GLOBAL
      || index_type == schema::INDEX_TYPE_UNIQUE_GLOBAL;
  const bool async_index = data_table.has_async_index();
  const bool ignore_duplicate = upd_ctdef_->is_ignore_;
  // INSERT IGNORE ... ON DUPLICATE KEY UPDATE submits one logical row.
  // Its base and index mutations share the same undo point.
  if ((ignore_duplicate && (write_buffer_.get_row_cnt() != 1 || global_index || async_index))
      || upd_rtdef_->prelock_
      || upd_rtdef_->is_for_foreign_key_check_
      || (upd_ctdef_->is_update_partition_key_ && !global_index && !ignore_duplicate)
      || (upd_ctdef_->is_update_pk_ && (async_index || upd_ctdef_->is_update_pk_with_dop_))) {
    return OB_NOT_SUPPORTED;
  }
  if (related_ctdefs_.count() != related_rtdefs_.count()
      || related_ctdefs_.count() != related_tablet_ids_.count()) {
    return OB_ERR_UNEXPECTED;
  }
  if (upd_ctdef_->rowkey_cnt_ > upd_ctdef_->column_ids_.count()) {
    return OB_ERR_UNEXPECTED;
  }
  const auto assigns_rowkey = [](const ObDASUpdCtDef &def) {
    for (int64_t i = 0; i < def.rowkey_cnt_; ++i) {
      if (has_exist_in_array(def.updated_column_ids_, def.column_ids_.at(i))) {
        return true;
      }
    }
    return false;
  };
  // The upsert plan can use an ordinary update for its IGNORE branch even
  // when the assignments change the primary key.
  const bool rekey_base = upd_ctdef_->is_update_pk_
      || (ignore_duplicate && assigns_rowkey(*upd_ctdef_));
  const auto update_tablet = [&](const ObTabletID &tablet, const ObDASUpdCtDef &def,
                                 const int64_t deadline, const bool rekey, int64_t &affected) {
    int ret = OB_SUCCESS;
    const auto &columns = def.table_param_.get_col_descs();
    const auto table = def.table_param_.get_data_table();
    const bool immediate = rekey && upd_ctdef_->is_update_pk_
        && upd_rtdef_->is_immediate_row_conflict_check_
        && (!table.is_storage_index_table() || table.is_unique_index());
    blocksstable::ObDatumRow *old_rows = nullptr;
    int64_t count = 0;
    while (OB_SUCC(ret)) {
      if (OB_FAIL(upd_iter.get_next_rows(old_rows, count))) {
        break;
      }
      blocksstable::ObDatumRow *rows = nullptr;
      int64_t new_count = 0;
      if (OB_FAIL(upd_iter.get_next_rows(rows, new_count))) {
        ret = ret == OB_ITER_END ? OB_ERR_UNEXPECTED : ret;
      } else if (new_count != count) {
        ret = OB_ERR_UNEXPECTED;
      } else if (rekey) {
        const int64_t step = immediate ? 1 : count;
        for (int64_t i = 0; OB_SUCC(ret) && i < count; i += step) {
          if (OB_FAIL(local_write_->write_rows(data_plane::LocalWriteMode::DELETE, tablet,
              data_plane::LocalWriteSchema::from(table), *snapshot_, deadline,
              columns, def.rowkey_cnt_, old_rows + i, step))) {
          } else if (ignore_duplicate) {
            ret = local_write_->write_rows(data_plane::LocalWriteMode::INSERT, tablet,
                data_plane::LocalWriteSchema::from(table), *snapshot_, deadline, columns,
                def.rowkey_cnt_, rows + i, step);
          } else {
            ret = ObDMLService::insert_local_rows(
                *local_write_, tablet, def, *snapshot_, deadline, rows + i, step);
          }
        }
      } else {
        auto schema = data_plane::LocalWriteSchema::from(table);
        schema.updated_column_ids = &def.updated_column_ids_;
        schema.allow_update_patch = def.is_minimal_row_image_
            && !table.is_storage_index_table() && !assigns_rowkey(def);
        ret = local_write_->write_rows(data_plane::LocalWriteMode::UPDATE, tablet, schema, *snapshot_, deadline,
            columns, def.rowkey_cnt_, rows, count, old_rows);
      }
      if (OB_SUCC(ret)) {
        affected += count;
      }
    }
    return ret == OB_ITER_END ? OB_SUCCESS : ret;
  };
  const auto update_postings = [&](const ObTabletID &tablet, const ObDASUpdCtDef &def,
                                    const int64_t deadline) {
    const auto table = def.table_param_.get_data_table();
    const auto &columns = def.table_param_.get_col_descs();
    blocksstable::ObDatumRow *rows = nullptr;
    int64_t count = 0;
    int ret = OB_SUCCESS;
    // Vector updates emit a delete marker and an insert in the same stream.
    if (table.is_vector_delta_buffer() || schema::is_hybrid_vec_index_log_type(table.get_index_type())) {
      while (OB_SUCC(ret) && OB_SUCC(upd_iter.get_next_rows(rows, count))) {
        ret = ObDMLService::insert_local_rows(*local_write_, tablet, def, *snapshot_, deadline, rows, count);
      }
      return ret == OB_ITER_END ? OB_SUCCESS : ret;
    }
    // Other domain iterators emit all old postings before the new postings.
    while (OB_SUCC(ret) && OB_SUCC(upd_iter.get_next_rows(rows, count))) {
      ret = local_write_->write_rows(data_plane::LocalWriteMode::DELETE, tablet,
          data_plane::LocalWriteSchema::from(table), *snapshot_, deadline, columns, def.rowkey_cnt_, rows, count);
    }
    if (ret == OB_ITER_END) {
      ret = OB_SUCCESS;
    }
    while (OB_SUCC(ret) && OB_SUCC(upd_iter.get_next_rows(rows, count))) {
      ret = ObDMLService::insert_local_rows(*local_write_, tablet, def, *snapshot_, deadline, rows, count);
    }
    return ret == OB_ITER_END ? OB_SUCCESS : ret;
  };
  if (ignore_duplicate && OB_FAIL(local_write_->begin_statement_savepoint())) {
  } else if (async_index && OB_FAIL(wait_for_native_index_writes(data_table.get_schema_version(), upd_rtdef_->timeout_ts_))) {
  } else {
    ret = update_tablet(tablet_id_, *upd_ctdef_, upd_rtdef_->timeout_ts_,
                        rekey_base, affected_rows);
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < related_ctdefs_.count(); ++i) {
    const auto *index = static_cast<const ObDASUpdCtDef *>(related_ctdefs_.at(i));
    const auto *runtime = static_cast<const ObDASUpdRtDef *>(related_rtdefs_.at(i));
    const auto &tablet = related_tablet_ids_.at(i);
    if (index == nullptr || runtime == nullptr || !tablet.is_valid()
        || index->rowkey_cnt_ > index->column_ids_.count()) {
      return OB_ERR_UNEXPECTED;
    }
    const auto type = index->table_param_.get_data_table().get_index_type();
    const bool domain = index->table_param_.get_data_table().is_domain_index();
    if (index->table_param_.get_data_table().is_no_need_update_vector_index()) {
      continue;
    }
    if ((index->is_ignore_ && !ignore_duplicate) || runtime->prelock_ || runtime->is_for_foreign_key_check_
        || (!schema::is_ordinary_local_storage_index(type)
            && type != schema::INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY
            && !schema::is_local_vec_ivf_index(type)
            && !schema::is_vec_rowkey_vid_type(type)
            && !schema::is_vec_vid_rowkey_type(type)
            && !((index->table_param_.get_data_table().is_spatial_index() || schema::is_local_fts_index(type)
                  || schema::is_multivalue_index_aux(type) || schema::is_vec_delta_buffer_type(type)
                  || schema::is_local_hybrid_vec_index(type))
                  && !ignore_duplicate))) {
      return OB_NOT_SUPPORTED;
    }
    // A nullable unique key can carry the base key in a shadow column
    // outside the SQL updated-column list.
    const bool rekey = rekey_base || assigns_rowkey(*index);
    int64_t index_affected = 0;
    if (domain && doc_word_infos.empty()
        && OB_FAIL(ObDASDomainUtils::build_ft_doc_word_infos(snapshot_, related_ctdefs_,
                   related_tablet_ids_, upd_ctdef_->is_main_table_in_fts_ddl_, doc_word_infos))) {
    } else if (OB_FAIL(upd_iter.rewind(index, domain ? &doc_word_infos.at(i) : nullptr))) {
    } else if (domain) {
      ret = update_postings(tablet, *index, runtime->timeout_ts_);
    } else if (OB_FAIL(update_tablet(tablet, *index, runtime->timeout_ts_, rekey, index_affected))) {
    } else if (index_affected != affected_rows) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  if (ignore_duplicate && ret == OB_ERR_PRIMARY_KEY_DUPLICATE) {
    ret = local_write_->finish_statement_savepoint(true);
  } else if (OB_SUCC(ret)
             && (!ignore_duplicate || OB_SUCC(local_write_->finish_statement_savepoint(false)))) {
    affected_rows_ = affected_rows;
  }
  return ret;
}

int ObDASUpdateOp::release_op()
{
  int ret = OB_SUCCESS;
  return ret;
}

int ObDASUpdateOp::record_task_result_to_rtdef()
{
  int ret = OB_SUCCESS;
  upd_rtdef_->affected_rows_ += affected_rows_;
  return ret;
}

int ObDASUpdateOp::init_task_info(uint32_t row_extend_size)
{
  int ret = OB_SUCCESS;
  if (!write_buffer_.is_inited()
      && OB_FAIL(write_buffer_.init(op_alloc_, row_extend_size, "DASUpdateBuffer"))) {
  }
  return ret;
}

int ObDASUpdateOp::write_row(const ExprFixedArray &row,
                             ObEvalCtx &eval_ctx,
                             ObChunkDatumStore::StoredRow *&stored_row)
{
  return write_buffer_.write_row(row, eval_ctx, stored_row);
}

}  // namespace sql
}  // namespace oceanbase
