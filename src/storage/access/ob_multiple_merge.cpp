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

#define USING_LOG_PREFIX STORAGE

#include "rust/config.h"
#include "ob_multiple_merge.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "storage/ls/transaction_row_batch.h"
#include "share/rc/ob_server_runtime.h"
#include "ob_aggregated_store.h"
#include "query/engine/expr/ob_expr_lob_utils.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "storage/compaction/ob_tablet_scheduler.h"
#include "storage/truncate_info/ob_truncate_partition_filter.h"

namespace oceanbase
{
using namespace common;
using namespace blocksstable;
using namespace share::schema;
using namespace sql;
namespace storage
{

ObMultipleMerge::ObMultipleMerge()
    : padding_allocator_("MULTI_MERGE_PAD"),
      local_row_allocator_("TxScanRow"),
      iters_(),
      access_param_(NULL),
      access_ctx_(NULL),
      tables_(),
      cur_row_(),
      unprojected_row_(),
      curr_rowkey_(),
      nop_pos_(),
      scan_cnt_(0),
      range_idx_delta_(0),
      curr_scan_index_(0),
      major_table_version_(0),
      major_physical_write_upper_(0),
      need_padding_(false),
      need_fill_default_(false),
      need_fill_virtual_columns_(false),
      need_output_row_with_nop_(false),
      inited_(false),
      iter_del_row_(false),
      read_memtable_only_(false),
      is_unprojected_row_valid_(false),
      get_table_param_(nullptr),
      block_row_store_(nullptr),
      group_by_cell_(nullptr),
      skip_bit_(nullptr),
      long_life_allocator_(nullptr),
      stmt_iter_pool_(nullptr),
      lob_reader_(),
      scan_state_(ScanState::NONE)
  {
}

ObMultipleMerge::~ObMultipleMerge()
{
  if (nullptr != long_life_allocator_) {
    for (int64_t i = 0; i < iters_.count(); ++i) {
      if (OB_NOT_NULL(iters_.at(i))) {
        iters_.at(i)->~ObStoreRowIterator();
        long_life_allocator_->free(iters_.at(i));
      }
    }
  }
  if (nullptr != block_row_store_) {
    block_row_store_->~ObBlockRowStore();
    if (OB_NOT_NULL(access_ctx_->stmt_allocator_)) {
      access_ctx_->stmt_allocator_->free(block_row_store_);
    }
    block_row_store_ = nullptr;
  }
  if (nullptr != group_by_cell_) {
    group_by_cell_->~ObGroupByCell();
    if (OB_NOT_NULL(access_ctx_->stmt_allocator_)) {
      access_ctx_->stmt_allocator_->free(group_by_cell_);
    }
    group_by_cell_ = nullptr;
  }
  if (nullptr != skip_bit_) {
    if (OB_NOT_NULL(access_ctx_->stmt_allocator_)) {
      access_ctx_->stmt_allocator_->free(skip_bit_);
    }
    skip_bit_ = nullptr;
  }
}

int ObMultipleMerge::init(
    ObTableAccessParam &param,
    ObTableAccessContext &context,
    ObGetTableParam &get_table_param)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(inited_)) {
    ret = OB_INIT_TWICE;
    STORAGE_LOG(WARN, "The ObMultipleMerge has been inited, ", K(ret));
  } else if (OB_UNLIKELY(!param.is_valid())
          || OB_UNLIKELY(!context.is_valid())
          || OB_UNLIKELY(!get_table_param.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "Invalid argument", K(ret), K(param), K(context), K(get_table_param));
  } else if (OB_ISNULL(long_life_allocator_ = context.get_long_life_allocator())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(cur_row_.init(*long_life_allocator_, param.get_max_out_col_cnt()))) {
  } else if (OB_FAIL(unprojected_row_.init(*long_life_allocator_, param.get_out_col_cnt()))) {
  } else if (OB_FAIL(nop_pos_.init(*long_life_allocator_, param.get_max_out_col_cnt()))) {
  } else if (NULL != param.get_op() && (NULL == param.output_exprs_ || NULL == param.row2exprs_projector_
              || OB_FAIL(param.row2exprs_projector_->init(
                      *param.output_exprs_,
                      *param.get_op(),
                      *param.iter_param_.out_cols_project_)))) {
    if (OB_SUCCESS == ret) {
      ret = OB_ERR_UNEXPECTED;
    } else {
    }
  } else if (OB_FAIL(init_lob_reader(param.iter_param_, context))) {
  }
  if (OB_SUCC(ret)) {
    need_padding_ = is_pad_char_to_full_length(context.sql_mode_);
    need_fill_default_ = true;
    need_output_row_with_nop_ = true;
    need_fill_virtual_columns_ = NULL != param.row2exprs_projector_ && param.row2exprs_projector_->has_virtual();
    iters_.reuse();
    access_param_ = &param;
    access_ctx_ = &context;
    cur_row_.count_ = access_param_->iter_param_.out_cols_project_->count();
    scan_state_ = ScanState::NONE;
    read_memtable_only_ = false;
    for (int64_t i = cur_row_.get_column_count(); i < param.get_out_col_cnt(); ++i) {
      cur_row_.storage_datums_[i].set_nop();
    }
    unprojected_row_.count_ = 0;
    get_table_param_ = &get_table_param;
    access_param_->iter_param_.set_tablet_handle(get_table_param.tablet_iter_.get_tablet_handle_ptr());
    const int64_t batch_size = access_param_->iter_param_.vectorized_enabled_ ? access_param_->get_op()->get_batch_size() : 1;
    if (OB_FAIL(prepare_read_tables())) {
    } else if (OB_ISNULL(skip_bit_ = to_bit_vector(long_life_allocator_->alloc(ObBitVector::memory_size(batch_size))))) {
      ret = common::OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_UNLIKELY(access_param_->iter_param_.need_truncate_filter()) &&
               OB_FAIL(prepare_truncate_filter())) {
    } else if (OB_FAIL(alloc_row_store(context, param))) {
    } else if (param.iter_param_.is_use_stmt_iter_pool() &&
        OB_FAIL(access_ctx_->alloc_iter_pool())) {
    } else if (FALSE_IT(stmt_iter_pool_ = access_ctx_->get_stmt_iter_pool())) {
    } else {
      skip_bit_->init(batch_size);
      access_ctx_->block_row_store_ = block_row_store_;
      if (OB_FAIL(build_extra_access_ctx())) {
      } else {
        inited_ = true;
      }
    }
  }
  return ret;
}

int ObMultipleMerge::build_extra_access_ctx()
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(get_table_param_) || OB_ISNULL(access_ctx_) || OB_ISNULL(access_ctx_->stmt_allocator_) || OB_ISNULL(access_ctx_->store_ctx_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const ObIArray<ObForkTabletInfo> *fork_infos = get_table_param_->tablet_iter_.get_fork_infos();
    const int64_t total_cnt = OB_NOT_NULL(fork_infos) ? fork_infos->count() : 0;
    if (0 == total_cnt) {
    } else if (!extra_access_ctx_.created() && OB_FAIL(extra_access_ctx_.create(total_cnt * 2, "EAccessCtx"))) {
    } else {
      for (int64_t i = 0; OB_NOT_NULL(fork_infos) && OB_SUCC(ret) && i < fork_infos->count(); i++) {
        const ObForkTabletInfo &fork_info = fork_infos->at(i);
        const ObTabletID fork_src_tablet_id = fork_info.get_fork_src_tablet_id();
        ObTableAccessContext *fork_ctx = nullptr;
        ObStoreCtx *fork_store_ctx = nullptr;
        share::SCN fork_snapshot_scn;
        int tmp_ret = extra_access_ctx_.get_refactored(fork_src_tablet_id, fork_ctx);
        if (OB_HASH_NOT_EXIST == tmp_ret) {
          fork_ctx = nullptr;
          tmp_ret = OB_SUCCESS;
        } else if (OB_SUCCESS != tmp_ret) {
          ret = tmp_ret;
        }

        if (OB_FAIL(ret)) {
        } else if (OB_NOT_NULL(fork_ctx)) {
          // fork ctx already exists, no need do anything
        } else {
          fork_ctx = (ObTableAccessContext*)access_ctx_->stmt_allocator_->alloc(sizeof(ObTableAccessContext));
          fork_store_ctx = (ObStoreCtx*)access_ctx_->stmt_allocator_->alloc(sizeof(ObStoreCtx));
          if (OB_ISNULL(fork_ctx) || OB_ISNULL(fork_store_ctx)) {
            ret = OB_ALLOCATE_MEMORY_FAILED;
          } else {
            new (fork_ctx) ObTableAccessContext();
            new (fork_store_ctx) ObStoreCtx();
            if (OB_FAIL(fork_snapshot_scn.convert_for_tx(fork_info.get_fork_snapshot_version()))) {
            } else if (OB_FAIL(fork_store_ctx->init_for_read(
                fork_src_tablet_id,
                access_ctx_->store_ctx_->timeout_,
                0, // tx_lock_timeout
                fork_snapshot_scn))) {
            } else if (OB_FAIL(fork_ctx->init_for_fork(*access_ctx_, fork_store_ctx, fork_info))) {
            } else if (OB_FAIL(extra_access_ctx_.set_refactored(fork_src_tablet_id, fork_ctx, true))) {
            } else {
            }
          }
          if (OB_FAIL(ret) && (OB_NOT_NULL(fork_store_ctx) || OB_NOT_NULL(fork_ctx))) {
            access_ctx_->stmt_allocator_->free(fork_store_ctx);
            access_ctx_->stmt_allocator_->free(fork_ctx);
          }
        }
      }

      LOG_DEBUG("build_extra_access_ctx finished", K(extra_access_ctx_.size()), K(access_ctx_->tablet_id_));
    }
  }

  if (OB_FAIL(ret)) {
    reset_extra_access_ctx();
  }
  return ret;
}

int ObMultipleMerge::get_access_ctx(ObTabletID tablet_id, ObTableAccessContext *&access_ctx)
{
  int ret = OB_SUCCESS;
  if (tablet_id == access_ctx_->tablet_id_) {
    access_ctx = access_ctx_;
  } else if (!extra_access_ctx_.created()) {
    // extra_access_ctx_ is only created when fork info exists.
    // Fall back to the main access_ctx_ to avoid OB_NOT_INIT from hash map.
    access_ctx = access_ctx_;
  } else {
    int tmp_ret = extra_access_ctx_.get_refactored(tablet_id, access_ctx);
    if (OB_SUCCESS == tmp_ret && OB_NOT_NULL(access_ctx)) {
      // fork scenario: found a specific access_ctx for this tablet_id
    } else if (OB_SUCCESS == tmp_ret || OB_HASH_NOT_EXIST == tmp_ret) {
      // A missing entry falls back to the main access context.
      access_ctx = access_ctx_;
    } else {
      ret = tmp_ret;
    }
  }
  return ret;
}

int ObMultipleMerge::switch_param(
    ObTableAccessParam &param,
    ObTableAccessContext &context,
    ObGetTableParam &get_table_param)
{
  int ret = OB_SUCCESS;
  access_param_ = &param;
  access_ctx_ = &context;
  get_table_param_ = &get_table_param;
  access_param_->iter_param_.set_tablet_handle(get_table_param.tablet_iter_.get_tablet_handle_ptr());

  if (OB_FAIL(prepare_read_tables())) {
  } else if (OB_FAIL(init_lob_reader(param.iter_param_, context))) {
  } else if (OB_UNLIKELY(param.iter_param_.need_truncate_filter()) && OB_FAIL(prepare_truncate_filter())) {
  } else if (OB_FAIL(build_extra_access_ctx())) {
  }
  return ret;
}

int ObMultipleMerge::switch_table(
    ObTableAccessParam &param,
    ObTableAccessContext &context,
    ObGetTableParam &get_table_param)
{
  int ret = OB_SUCCESS;
  access_param_ = &param;
  access_ctx_ = &context;
  get_table_param_ = &get_table_param;
  access_param_->iter_param_.set_tablet_handle(get_table_param.tablet_iter_.get_tablet_handle_ptr());
  if (OB_UNLIKELY(nullptr != block_row_store_ || nullptr != skip_bit_)) {
  } else if (NULL != param.get_op() && (NULL == param.output_exprs_ || NULL == param.row2exprs_projector_
      || OB_FAIL(param.row2exprs_projector_->init(
              *param.output_exprs_,
              *param.get_op(),
              *param.iter_param_.out_cols_project_)))) {
    if (OB_SUCCESS == ret) {
      ret = OB_ERR_UNEXPECTED;
    } else {
    }
  } else {
    need_padding_ = is_pad_char_to_full_length(context.sql_mode_);
    need_fill_default_ = true;
    need_output_row_with_nop_ = true;
    need_fill_virtual_columns_ = NULL != param.row2exprs_projector_ && param.row2exprs_projector_->has_virtual();
    cur_row_.count_ = access_param_->iter_param_.out_cols_project_->count();
    for (int64_t i = cur_row_.get_column_count(); i < param.get_out_col_cnt(); ++i) {
      cur_row_.storage_datums_[i].set_nop();
    }
    unprojected_row_.count_ = 0;
    const ObITableReadInfo *read_info = access_param_->iter_param_.get_read_info();
    const int64_t batch_size = access_param_->iter_param_.vectorized_enabled_ ? access_param_->get_op()->get_batch_size() : 1;
    if (OB_ISNULL(read_info)) {
      ret = OB_ERR_UNEXPECTED;
      STORAGE_LOG(WARN, "Unexpected null read_info", K(ret));
    } else if (OB_FAIL(prepare_read_tables())) {
    } else if (OB_UNLIKELY(param.iter_param_.need_truncate_filter()) && OB_FAIL(prepare_truncate_filter())) {
    } else if (OB_FAIL(alloc_row_store(context, param))) {
    } else if (OB_ISNULL(skip_bit_ = to_bit_vector(access_ctx_->stmt_allocator_->alloc(ObBitVector::memory_size(batch_size))))) {
      ret = common::OB_ALLOCATE_MEMORY_FAILED;
    } else {
      skip_bit_->init(batch_size);
      access_ctx_->block_row_store_ = block_row_store_;
      if (OB_FAIL(build_extra_access_ctx())) {
      }
    }
  }
  return ret;
}

int ObMultipleMerge::reset_tables()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!inited_)) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "The ObMultipleMerge has not inited", K(ret));
  } else if (OB_FAIL(prepare())) {
  } else if (OB_FAIL(calc_scan_range())) {
  } else if (OB_FAIL(is_range_valid())) {
    // skip construct iters if range is not valid any more
    if (OB_UNLIKELY(OB_ITER_END != ret)) {
      STORAGE_LOG(WARN, "failed to check is range valid", K(ret));
    } else {
      ret = OB_SUCCESS;
    }
  } else if (FALSE_IT(set_base_version())) {
  } else if (OB_FAIL(construct_iters())) {
  } else {
    curr_rowkey_.reset();
    curr_scan_index_ = 0;
  }

  return ret;
}

int ObMultipleMerge::save_curr_rowkey()
{
  int ret = OB_SUCCESS;
  // TODO remove this after delete store_rowkey from memtable
  const ObColDescIArray *rowkey_col_descs = nullptr;

  if (OB_UNLIKELY(!inited_)) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "The ObMultipleMerge has not been inited, ", K(ret));
  } else if (ScanState::BATCH == scan_state_) {
    ret = OB_ERR_UNEXPECTED;
    STORAGE_LOG(WARN, "can not do refresh in batch", K(ret), K(scan_state_), K_(unprojected_row), KPC_(block_row_store));
  }

  if (OB_SUCC(ret)) {
    // save curr rowkey
    curr_rowkey_.reset();
    curr_scan_index_ = 0;
    ObDatumRowkey tmp_rowkey;
    if (ScanState::SINGLE_ROW == scan_state_) {
      if (OB_UNLIKELY(!is_unprojected_row_valid_)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(tmp_rowkey.assign(unprojected_row_.storage_datums_,
                                           access_param_->iter_param_.get_schema_rowkey_count()))) {
      } else {
        curr_scan_index_ = unprojected_row_.scan_index_;
      }
    } else {
      ret = OB_ERR_UNEXPECTED;
    }

    if (OB_FAIL(ret)) {
    } else if (OB_UNLIKELY(!tmp_rowkey.is_valid())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(tmp_rowkey.deep_copy(curr_rowkey_, *access_ctx_->allocator_))) {
    } else if (OB_ISNULL(rowkey_col_descs = access_param_->iter_param_.get_out_col_descs())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(curr_rowkey_.prepare_memtable_readable(*rowkey_col_descs, *access_ctx_->allocator_))) {
    }
  }
  if (OB_SUCC(ret)) {
    LOG_INFO("save refresh table info", K(ret), K_(curr_rowkey), K_(curr_scan_index), K_(scan_state));
  }
  return ret;
}

int ObMultipleMerge::project_row(const ObDatumRow &unprojected_row,
    const ObIArray<int32_t> *projector,
    const int64_t range_idx_delta,
    ObDatumRow &projected_row)
{
  int ret = OB_SUCCESS;
  int64_t idx = 0;
  projected_row.row_flag_ = unprojected_row.row_flag_;
  projected_row.mvcc_row_flag_ = unprojected_row.mvcc_row_flag_;
  projected_row.scan_index_ = unprojected_row.scan_index_ + range_idx_delta;
  projected_row.snapshot_version_ = unprojected_row.snapshot_version_;
  projected_row.group_idx_ = unprojected_row.group_idx_;
  nop_pos_.reset();
  for (int64_t i = 0; OB_SUCC(ret) && i < projected_row.get_column_count(); ++i) {
    idx = nullptr == projector ? i : projector->at(i);
    if (OB_UNLIKELY(idx >= unprojected_row.get_column_count())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (idx >= 0) {
      projected_row.storage_datums_[i] = unprojected_row.storage_datums_[idx];
    } else {
      projected_row.storage_datums_[i].set_nop();
    }
    if (OB_SUCC(ret) && projected_row.storage_datums_[i].is_nop()) {
      nop_pos_.nops_[nop_pos_.count_++] = static_cast<int16_t>(i);
    }
  }

  return ret;
}

int ObMultipleMerge::project2output_exprs(ObDatumRow &unprojected_row, ObDatumRow &cur_row)
{
  int ret = OB_SUCCESS;
  nop_pos_.reset();
  // need set group_idx_ which is checked in ObTableScanRangeArrayRowIterator::get_next_row.
  cur_row.group_idx_ = unprojected_row.group_idx_;
  // in function multi_get_rows, the flag is used to identify whether the row exists or not
  cur_row.row_flag_ = unprojected_row.row_flag_;
  if (OB_FAIL(access_param_->row2exprs_projector_->project(
              *access_param_->output_exprs_, unprojected_row.storage_datums_,
              nop_pos_.nops_, nop_pos_.count_))) {
  } else {
  }
  return ret;
}

static bool can_use_transaction_coverage(const SampleInfo &sample)
{
  return sample.is_no_sample()
      || ((sample.is_row_sample() || sample.is_block_sample())
          && sample.scope_ != SampleInfo::SAMPLE_BASE_DATA);
}

int ObMultipleMerge::pin_local_read(const data_plane::ILocalReadView &view, TabletPhysicalRead &read) const
{
  const auto &param = *get_table_param_;
  const auto &iter = param.tablet_iter_;
  const auto &iter_param = access_param_->iter_param_;
  const auto *tablet = iter.get_tablet();
  TransactionRowCoverage proof;
  if (tablet != nullptr && param.pin_tables_ && param.frozen_version_ == -1
      && can_use_transaction_coverage(param.sample_info_) && !iter_param.is_mds_query_) {
    const auto *truncate_filter = access_ctx_->get_truncate_part_filter();
    const bool applies_truncate_filter = iter_param.need_truncate_filter()
        && truncate_filter != nullptr && truncate_filter->is_valid_filter();
    const bool incremental_sample = param.sample_info_.scope_ == SampleInfo::SAMPLE_INCR_DATA;
    if (!incremental_sample) {
      proof = iter.certify_transaction_rows(tables_, applies_truncate_filter);
    }
    // Incremental sampling and empty tables can omit publication evidence
    // from the row iterator without discarding it from the pinned root.
    if (incremental_sample || (!proof.is_valid() && iter.table_iter()->count() > tables_.count()
        && tablet->get_tablet_meta().has_readable_transaction_row_coverage(applies_truncate_filter))) {
      proof = iter.certify_complete_transaction_rows(generate_read_tables_version(), applies_truncate_filter);
    }
  }
  // Use the same storage projection as apply_local_change(), including rowkeys and filter inputs.
  const auto *info = iter_param.get_read_info();
  return read.open(view, iter_param.tablet_id_, iter, proof, param.pin_tables_ && !has_pending_rows_,
                   info == nullptr ? nullptr : &info->get_columns_desc());
}

int ObMultipleMerge::check_local_physical_range(const ObDatumRange &range) const
{
  const auto *read = local_physical_read();
  if (read == nullptr) {
    return OB_SUCCESS;
  }
  int ret = OB_SUCCESS;
  ObSqlString lower_key;
  ObSqlString upper_key;
  data_plane::LocalScanBound lower;
  data_plane::LocalScanBound upper;
  const auto &read_info = get_table_param_->tablet_iter_.get_tablet()->get_rowkey_read_info();
  if (!range.get_start_key().is_min_rowkey()) {
    if (OB_FAIL(TransactionRowBatch::encode_key(range.get_start_key(), read_info, lower_key))) {
      return ret;
    }
    lower = {std::string_view(lower_key.ptr(), lower_key.length()), range.is_left_closed()};
  }
  if (!range.get_end_key().is_max_rowkey()) {
    if (OB_FAIL(TransactionRowBatch::encode_key(range.get_end_key(), read_info, upper_key))) {
      return ret;
    }
    upper = {std::string_view(upper_key.ptr(), upper_key.length()), range.is_right_closed()};
  }
  return read->check_physical_scan(lower, upper);
}

int ObMultipleMerge::select_local_change(const bool found, const bool own_write, const uint64_t version,
                                         const ObDatumRowkey *physical_key, bool &use_local,
                                         const bool is_delta, const uint64_t base_version,
                                         const uint64_t base_sequence)
{
  namespace native_tx = transaction::transaction_rs;
  using native_tx::RowSource;
  if (!found) {
    use_local = false;
    return OB_SUCCESS;
  }
  if (own_write && !is_delta) {
    use_local = true;
    return OB_SUCCESS;
  }
  if (is_delta && (base_sequence == 0 || (!own_write && (base_version == 0 || base_version > version)))) {
    return OB_INVALID_ARGUMENT;
  }
  const auto &meta = get_table_param_->tablet_iter_.get_tablet()->get_tablet_meta();
  const auto &coverage = meta.transaction_row_coverage_;
  uint64_t physical_upper = 0;
  uint64_t declared_upper = major_table_version_;
  const auto *truncate_filter = access_ctx_->get_truncate_part_filter();
  const bool can_use_coverage = can_use_transaction_coverage(get_table_param_->sample_info_)
      && get_table_param_->tablet_iter_.get_fork_infos() == nullptr;
  const bool filters_truncated_rows = truncate_filter != nullptr && truncate_filter->is_valid_filter();
  const uint64_t major_upper = can_use_coverage ? major_physical_write_upper_ : major_table_version_;
  bool covered_tables = meta.has_readable_transaction_row_coverage(filters_truncated_rows)
      && major_upper <= coverage.through_version_;
  bool regular_tables = true;
  for (int64_t i = 0; i < tables_.count(); ++i) {
    const auto &table = *tables_.at(i);
    const int64_t committed_upper = table.get_max_merged_trans_version();
    const int64_t table_upper = MAX(MAX(committed_upper, table.get_upper_trans_version()),
        table.is_major_sstable() ? table.get_snapshot_version() : 0);
    if (table_upper < 0) {
      return OB_NOT_SUPPORTED;
    }
    const int64_t bound = can_use_coverage && table.is_major_sstable()
        ? static_cast<const blocksstable::ObSSTable &>(table).get_physical_write_upper() : table_upper;
    physical_upper = MAX(physical_upper, static_cast<uint64_t>(bound));
    declared_upper = MAX(declared_upper, static_cast<uint64_t>(table_upper));
    covered_tables = covered_tables && (table.is_major_sstable() || table.is_minor_sstable())
        && static_cast<uint64_t>(bound) <= coverage.through_version_
        && !static_cast<const blocksstable::ObSSTable &>(table).contain_uncommitted_row();
    regular_tables = regular_tables && (table.is_minor_sstable()
        || (table.is_major_sstable() && table_upper <= major_table_version_));
  }
  // A major snapshot may advance without adding a new physical row version.
  const uint64_t upper = regular_tables ? MAX(physical_upper, major_upper) : declared_upper;
  if (!own_write && covered_tables && can_use_coverage && filters_truncated_rows
      && coverage.from_version_ < version && version <= coverage.through_version_) {
    use_local = false;
    return OB_SUCCESS;
  }
  const uint64_t independent_upper = covered_tables && can_use_coverage ? coverage.from_version_ : upper;
  const bool can_probe_minor = regular_tables && can_use_coverage && !filters_truncated_rows
      && (own_write || version > static_cast<uint64_t>(major_table_version_));
  RowSource source = native_tx::select_row_source(own_write, version, independent_upper, false);
  uint64_t exact = 0;
  uint64_t physical_sequence = 0;
  bool deleted = false;
  bool resolved_pending = false;
  bool probed = false;
  if (source == RowSource::Undetermined && can_probe_minor) {
    if (physical_key == nullptr) {
      // The ordered scan has no physical candidate for this key.
      source = native_tx::select_row_source(false, version, major_upper, false);
    } else {
      const int ret = probe_local_minor_version(*physical_key, exact, deleted, resolved_pending,
                                                is_delta ? &physical_sequence : nullptr);
      if (OB_SUCCESS != ret) {
        return ret;
      }
      probed = true;
      // A pending image and its resident successor can acquire the same commit
      // SCN. The resident winner already accounts for every statement sequence.
      source = resolved_pending && version == exact ? RowSource::Transaction
          : native_tx::select_row_source(false, version, exact > 0 ? exact : major_upper, exact > 0);
      // Pending images are full projections. Other sparse physical updates
      // can still need columns from the intervening resident row.
      if (source == RowSource::Physical && !deleted && !resolved_pending) {
        source = RowSource::Undetermined;
      }
    }
  }
  use_local = source == RowSource::Transaction;
  if (source == RowSource::Undetermined) {
    return OB_NOT_SUPPORTED;
  }
  if (!use_local || !is_delta) {
    return OB_SUCCESS;
  }
  // A fused physical row is a valid base only when its newest visible
  // mutation precedes every resident delta included in the projection.
  if (regular_tables && !has_pending_rows_ && (base_version == 0 || upper < base_version)) {
    return OB_SUCCESS;
  }
  if (!can_probe_minor || physical_key == nullptr || (base_version > 0 && major_upper >= base_version)) {
    return OB_NOT_SUPPORTED;
  }
  if (!probed) {
    const int ret = probe_local_minor_version(*physical_key, exact, deleted, resolved_pending, &physical_sequence);
    if (OB_SUCCESS != ret) {
      return ret;
    }
  }
  if (base_version == 0) {
    return exact != static_cast<uint64_t>(INT64_MAX)
        || (physical_sequence != 0 && physical_sequence < base_sequence) ? OB_SUCCESS : OB_NOT_SUPPORTED;
  }
  return exact < base_version
      || (exact == base_version && physical_sequence != 0 && physical_sequence < base_sequence)
      ? OB_SUCCESS : OB_NOT_SUPPORTED;
}

int ObMultipleMerge::probe_local_minor_version(const ObDatumRowkey &key,
                                               uint64_t &version, bool &deleted, bool &resolved_pending,
                                               uint64_t *sequence)
{
  int ret = OB_SUCCESS;
  auto &tablet_iter = get_table_param_->tablet_iter_;
  const auto &read_info = tablet_iter.get_tablet()->get_rowkey_read_info();
  const int64_t index = read_info.get_trans_col_index();
  ObArenaAllocator allocator("TxReadVersion");
  ObStoreCtx store_ctx;
  ObTableAccessContext probe_ctx;
  ObTableIterParam param;
  ObQueryFlag flags;
  flags.set_not_use_row_cache();
  store_ctx.ls_ = access_ctx_->store_ctx_->ls_;
  store_ctx.tablet_id_ = access_ctx_->store_ctx_->tablet_id_;
  store_ctx.timeout_ = access_ctx_->timeout_;
  param.tablet_id_ = store_ctx.tablet_id_;
  param.read_info_ = &read_info;
  param.rowkey_read_info_ = &read_info;
  param.set_tablet_handle(tablet_iter.get_tablet_handle_ptr());
  const share::SCN snapshot = access_ctx_->store_ctx_->get_snapshot_version();
  const ObVersionRange range(major_table_version_, access_ctx_->trans_version_range_.snapshot_version_);
  if (OB_FAIL(store_ctx.init_committed_sstable_read(snapshot, store_ctx.timeout_))) {
  } else if (OB_FAIL(probe_ctx.init(flags, store_ctx, allocator, range))) {
  } else {
    if (sequence != nullptr) {
      probe_ctx.pending_row_read_ = access_ctx_->pending_row_read_;
    }
    // Read the hidden MVCC column from the same pinned tables used by the
    // caller. A missing key supplies only the compacted major's version bound.
    for (int64_t i = tables_.count(); OB_SUCC(ret) && i > 0 && version == 0; --i) {
      auto &table = *tables_.at(i - 1);
      if (table.is_major_sstable()) {
        break;
      }
      ObStoreRowIterator *iter = nullptr;
      const ObDatumRow *row = nullptr;
      if (OB_FAIL(table.get(param, probe_ctx, key, iter))) {
      } else if (OB_FAIL(iter->get_next_row(row))) {
        if (ret == OB_ITER_END) {
          ret = OB_ERR_UNEXPECTED;
        }
      } else if (row == nullptr || !row->row_flag_.is_valid()) {
        ret = OB_ERR_UNEXPECTED;
      } else if (row->is_ghost_row()) {
        ret = OB_NOT_SUPPORTED;
      } else if (!row->row_flag_.is_not_exist()) {
        if (index < 0 || index >= row->count_ || row->storage_datums_[index].is_nop()
            || (row->is_uncommitted_row() && sequence == nullptr) || row->row_flag_.is_lock()) {
          ret = OB_NOT_SUPPORTED;
        } else {
          const int64_t stored = row->storage_datums_[index].get_int();
          const bool own_pending = sequence != nullptr && row->snapshot_version_ == INT64_MAX;
          if (stored >= 0 || stored == INT64_MIN || (!own_pending && -stored > range.snapshot_version_)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (own_pending || -stored > major_table_version_) {
            version = static_cast<uint64_t>(own_pending ? INT64_MAX : -stored);
            deleted = row->row_flag_.is_delete();
            resolved_pending = row->is_have_uncommited_row();
            if (sequence != nullptr && resolved_pending) {
              const auto &columns = read_info.get_columns_desc();
              for (int64_t seq_index = 0; seq_index < row->count_ && seq_index < columns.count(); ++seq_index) {
                if (columns.at(seq_index).col_id_ == OB_HIDDEN_SQL_SEQUENCE_COLUMN_ID
                    && !row->storage_datums_[seq_index].is_nop()) {
                  const int64_t stored_sequence = row->storage_datums_[seq_index].get_int();
                  if (stored_sequence < 0 && stored_sequence != INT64_MIN) {
                    *sequence = static_cast<uint64_t>(-stored_sequence);
                  }
                  break;
                }
              }
            }
          }
        }
      }
      if (iter != nullptr) {
        iter->~ObStoreRowIterator();
        allocator.free(iter);
      }
    }
  }
  return ret;
}

int ObMultipleMerge::apply_local_change(const bool deleted, const bool own_write, const uint64_t version,
                                        const std::string_view value, const bool borrow, ObDatumRow &row,
                                        const bool is_delta)
{
  nop_pos_.reset();
  if (deleted) {
    row.reuse();
    row.count_ = 0;
    row.row_flag_.set_flag(ObDmlFlag::DF_DELETE);
    return OB_SUCCESS;
  }
  const auto &iter_param = access_param_->iter_param_;
  const auto &read_info = *iter_param.get_read_info();
  const ::rust::Slice<const uint8_t> bytes{
      reinterpret_cast<const uint8_t *>(value.data()), value.size()};
  int ret = OB_SUCCESS;
  if (is_delta) {
    if (!row.row_flag_.is_exist_without_delete()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      local_row_allocator_.reuse();
      ret = TransactionRowBatch::apply_columns(bytes, read_info.get_columns_desc(), local_row_allocator_, row);
    }
  } else if (borrow) {
    ret = TransactionRowBatch::decode_row_borrowed(bytes, read_info.get_columns_desc(), local_row_allocator_, row);
  } else {
    local_row_allocator_.reuse();
    ret = TransactionRowBatch::decode_row(bytes, read_info.get_columns_desc(), local_row_allocator_, row);
  }
  if (OB_SUCC(ret) && iter_param.need_scn_) {
    const int64_t column = read_info.get_trans_col_index();
    if (column < 0 || column >= row.count_) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const int64_t scn = own_write ? SCN::max_scn().get_val_for_tx() : version;
      row.storage_datums_[column].set_int(scn);
    }
  }
  return ret;
}

int ObMultipleMerge::get_next_row(ObDatumRow *&row)
{
  int ret = OB_SUCCESS;
  bool not_using_static_engine = false;
  if (OB_UNLIKELY(!inited_)) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "The ObMultipleMerge has not been inited, ", K(ret));
  } else if (FALSE_IT(not_using_static_engine = (nullptr == access_param_->output_exprs_))) {
  } else if (access_param_->iter_param_.enable_pd_aggregate()) {
    ret = get_next_aggregate_row(row);
  } else {
    row = nullptr;
    if (need_padding_) {
      padding_allocator_.reuse();
    }
    reuse_lob_locator();
    is_unprojected_row_valid_ = false;
    while (OB_SUCC(ret)) {
      if (access_ctx_->is_limit_end()) {
        ret = OB_ITER_END;
      } else if (OB_FAIL(refresh_table_on_demand())) {
      } else {
        if (OB_FAIL(inner_get_next_row(unprojected_row_))) {
          if (OB_PUSHDOWN_STATUS_CHANGED == ret) {
            ret = OB_SUCCESS;
            scan_state_ = ScanState::BATCH;
            continue;
          } else if (OB_ITER_END != ret) {
            STORAGE_LOG(WARN, "Fail to inner get next row, ", K(ret), KP(this));
          }
        } else if (need_handle_lob_columns(unprojected_row_)) {
          if (OB_FAIL(handle_lob_before_fuse_row())) {
          }
        }
        if (OB_SUCC(ret)) {
          is_unprojected_row_valid_ = true;
          scan_state_ = ScanState::SINGLE_ROW;
        }
      }
      if (OB_SUCC(ret)) {
        if (OB_FAIL(fill_group_idx_if_need(unprojected_row_))) {
        } else if (OB_FAIL(process_fuse_row(not_using_static_engine, unprojected_row_, row))) {
        } else if (OB_NOT_NULL(access_param_->get_op()) &&
            OB_FAIL(access_param_->get_op()->write_trans_info_datum(unprojected_row_))) {
        } else if (nullptr != row) {
          if (OB_UNLIKELY(nullptr != group_by_cell_)) {
            if (OB_FAIL(group_by_cell_->copy_single_output_row(access_param_->get_op()->get_eval_ctx()))) {
            }
          }
          break;
        }
      }
    }

    if (OB_ITER_END == ret) {
      update_and_report_tablet_stat();
      scan_state_ = ScanState::NONE;
    }
    if (OB_SUCC(ret)) {
      if (NULL != access_ctx_->table_scan_stat_) {
        access_ctx_->table_scan_stat_->out_row_cnt_++;
      }
    }
  }
  if (OB_SUCC(ret)) {
  }
  return ret;
}

int ObMultipleMerge::get_next_rows(int64_t &count, int64_t capacity)
{
  int ret = OB_SUCCESS;
  if (OB_NOT_NULL(access_param_->get_op())) {
    access_param_->get_op()->clear_evaluated_flag();
  }
  count = 0;
  if (access_param_->iter_param_.enable_pd_aggregate()) {
    ObDatumRow *row = nullptr;
    if (OB_FAIL(get_next_aggregate_row(row))) {
      if (OB_ITER_END != ret) {
      }
    } else {
      count = 1;
    }
  } else if (ObQRIterType::T_SINGLE_GET == get_type()) {
    ObDatumRow *row = nullptr;
    sql::ObEvalCtx *eval_ctx = nullptr;
    const int64_t size = min(capacity, access_param_->get_op()->get_batch_size());
    if (OB_ISNULL(access_param_->get_op())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (FALSE_IT(eval_ctx = &access_param_->get_op()->get_eval_ctx())) {
    } else if (FALSE_IT(eval_ctx->reuse(size))) {
    } else if (OB_FAIL(get_next_row(row))) {
      if (OB_ITER_END != ret) {
      }
    } else {
      count = 1;
    }
  } else {
    ret = get_next_normal_rows(count, capacity);
  }
  if (OB_NOT_NULL(access_param_->get_op())) {
    access_param_->get_op()->clear_evaluated_flag();
  }
  return ret;
}

/*
 * fill elements into datum vector of exprs
 * count: rows filled in expr
 * capacity: max rows returned
 * return: OB_ITER_END -> finished flag
 */
int ObMultipleMerge::get_next_normal_rows(int64_t &count, int64_t capacity)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(nullptr == access_param_->get_op()
                         || !access_param_->get_op()->is_vectorized()
                         || !access_param_->iter_param_.vectorized_enabled_
                         || nullptr == block_row_store_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(refresh_table_on_demand())) {
  } else {
    ObVectorStore *vector_store = reinterpret_cast<ObVectorStore *>(block_row_store_);
    int64_t batch_size = min(capacity, access_param_->get_op()->get_batch_size());
    vector_store->reuse_capacity(batch_size);
    if (need_padding_) {
      padding_allocator_.reuse();
    }
    if (access_param_->iter_param_.enable_pd_group_by()) {
      lob_reader_.reuse();
    } else {
      reuse_lob_locator();
    }
    while (OB_SUCC(ret) && !vector_store->is_end()) {
      /* causes of vector_store->is_end()
       * 1. batch full;
       * 2. end of micro block with row returned;
       * 3. pushdown changed with row returned;
       * 4. limit/offset end
       */
      if (access_ctx_->is_limit_end()) {
        ret = OB_ITER_END;
      } else {
        is_unprojected_row_valid_ = false;
        switch (scan_state_) {
          case ScanState::BATCH: {
            bool can_batch = false;
            if (OB_FAIL(can_batch_scan(can_batch))) {
            } else if (!can_batch) {
              scan_state_ = ScanState::SINGLE_ROW;
              break;
            } else if (OB_FAIL(inner_get_next_rows())) {
              if (OB_UNLIKELY(OB_PUSHDOWN_STATUS_CHANGED != ret && OB_ITER_END != ret)) {
              } else {
                ret = OB_SUCCESS;
                scan_state_ = ScanState::SINGLE_ROW;
              }
            }
            break;
          }
          case ScanState::SINGLE_ROW: {
            if (OB_FAIL(inner_get_next_row(unprojected_row_))) {
              if (OB_UNLIKELY(OB_PUSHDOWN_STATUS_CHANGED != ret && OB_ITER_END != ret)) {
              } else if (OB_PUSHDOWN_STATUS_CHANGED == ret) {
                ret = OB_SUCCESS;
                vector_store->set_end();
                scan_state_ = ScanState::BATCH;
                break;
              }
            } else {
              is_unprojected_row_valid_ = true;
            }

            if (OB_FAIL(ret)) {
            } else if (need_handle_lob_columns(unprojected_row_) && OB_FAIL(handle_lob_before_fuse_row())) {
            } else {
              // back to normal path
              ObDatumRow *out_row = nullptr;
              if (OB_FAIL(fill_group_idx_if_need(unprojected_row_))) {
              } else if (OB_FAIL(process_fuse_row(nullptr == access_param_->output_exprs_, unprojected_row_, out_row))) {
              } else if (nullptr != out_row) {
                if (OB_FAIL(access_param_->get_op()->deep_copy(access_param_->output_exprs_, vector_store->get_row_count()))) {
                } else if (OB_FAIL(access_param_->get_op()->write_trans_info_datum(unprojected_row_))) {
                } else if (OB_FAIL(vector_store->fill_row(unprojected_row_))) {
                }
              }
            }
            break;
          }
          case ScanState::NONE: {
            scan_state_ = ScanState::SINGLE_ROW;
            break;
          }
          default:
            break;
        }
      }
    }

    count = vector_store->get_row_count();
    if (nullptr != access_ctx_->table_scan_stat_) {
      access_ctx_->table_scan_stat_->out_row_cnt_ += count;
    }
  }
  if (OB_ITER_END == ret) {
    update_and_report_tablet_stat();
    scan_state_ = ScanState::NONE;
  }

  return ret;
}

// This function only returns one aggregated row to upper layer, i.e.
// first time: aggregated row, ret = OB_SUCCESS
// second time: ret = OB_ITER_END
int ObMultipleMerge::get_next_aggregate_row(ObDatumRow *&row)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(nullptr == block_row_store_ || access_param_->iter_param_.need_fill_group_idx())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(nullptr != access_ctx_->range_array_pos_ &&
             access_ctx_->range_array_pos_->count() > 1)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObBlockBatchedRowStore *batch_row_store = static_cast<ObBlockBatchedRowStore *>(block_row_store_);
    if (OB_NOT_NULL(access_param_->get_op())) {
      sql::ObEvalCtx &eval_ctx = access_param_->get_op()->get_eval_ctx();
      int64_t batch_size = max(1, access_param_->get_op()->get_batch_size());
      if (OB_FAIL(batch_row_store->reuse_capacity(batch_size))) {
      }
    }
    if (need_padding_) {
      padding_allocator_.reuse();
    }
    reuse_lob_locator();
    while (OB_SUCC(ret) && !batch_row_store->is_end()) {
      // clear evaluated flag for every row
      // all rows will be touched in this loop
      if (NULL != access_param_->get_op()) {
        access_param_->get_op()->clear_datum_eval_flag();
      }
      if (OB_FAIL(refresh_table_on_demand())) {
      } else {
        is_unprojected_row_valid_ = false;
        switch(scan_state_) {
          case ScanState::BATCH: {
            bool can_batch = false;
            if (OB_FAIL(can_batch_scan(can_batch))) {
            } else if (!can_batch) {
              scan_state_ = ScanState::SINGLE_ROW;
              break;
            }
            if (OB_FAIL(ret)) {
            } else if (OB_FAIL(inner_get_next_rows())) {
              if (OB_UNLIKELY(OB_PUSHDOWN_STATUS_CHANGED != ret && OB_ITER_END != ret)) {
              } else {
                // OB_ITER_END should use fuse to make sure no greater key in dynamic data
                ret = OB_SUCCESS;
                scan_state_ = ScanState::SINGLE_ROW;
              }
            }
            break;
          }
          case ScanState::SINGLE_ROW: {
            if (OB_FAIL(inner_get_next_row(unprojected_row_))) {
              if (OB_UNLIKELY(OB_PUSHDOWN_STATUS_CHANGED != ret && OB_ITER_END != ret)) {
              } else if (OB_PUSHDOWN_STATUS_CHANGED == ret) {
                ret = OB_SUCCESS;
                scan_state_ = ScanState::BATCH;
                break;
              }
            } else {
              is_unprojected_row_valid_ = true;
            }

            if (OB_FAIL(ret)) {
            } else if (need_handle_lob_columns(unprojected_row_) && OB_FAIL(handle_lob_before_fuse_row())) {
            } else {
              ObDatumRow *out_row = nullptr;
              if (OB_FAIL(process_fuse_row(
                          false,
                          unprojected_row_,
                          out_row))) {
              } else if (nullptr != out_row) {
                if (OB_FAIL(batch_row_store->fill_row(unprojected_row_))) {
                }
              }
            }
            break;
          }
          case ScanState::NONE: {
            scan_state_ = ScanState::SINGLE_ROW;
            break;
          }
          default:
            break;
        }
      }
    }
    // second time: ret = OB_ITER_END
    if (batch_row_store->is_end()) {
      ret = OB_ITER_END;
    }
    // first time: aggregated row, ret = OB_SUCCESS
    if (OB_ITER_END == ret && !batch_row_store->is_end()) {
      ObAggStoreBase *agg_store_base = static_cast<ObAggregatedStore *>(batch_row_store);
      if (OB_FAIL(agg_store_base->collect_aggregated_result())) {
        if (OB_UNLIKELY(OB_ITER_END != ret)) {
        }
      }
      batch_row_store->ObBlockBatchedRowStore::set_end();
    }

    if (nullptr != access_ctx_->table_scan_stat_) {
      access_ctx_->table_scan_stat_->out_row_cnt_++;
    }
  }
  if (OB_ITER_END == ret) {
    update_and_report_tablet_stat();
    scan_state_ = ScanState::NONE;
  }
  return ret;
}

void ObMultipleMerge::report_tablet_stat()
{
  if (OB_ISNULL(access_ctx_) || OB_ISNULL(access_param_)) {
  } else if (0 == access_ctx_->table_store_stat_.physical_read_cnt_
      && (0 == access_ctx_->table_store_stat_.micro_access_cnt_ || !access_param_->iter_param_.enable_pd_blockscan())) {
    // empty query, ignore it
  } else {
    int tmp_ret = OB_SUCCESS;
    bool report_succ = false; /*placeholder*/
    storage::ObTabletStat tablet_stat;
    tablet_stat.tablet_id_ = access_ctx_->tablet_id_.id();
    tablet_stat.query_cnt_ = 1;
    tablet_stat.scan_logical_row_cnt_ = access_ctx_->table_store_stat_.logical_read_cnt_;
    tablet_stat.scan_physical_row_cnt_ = access_ctx_->table_store_stat_.physical_read_cnt_;
    tablet_stat.scan_micro_block_cnt_ = access_param_->iter_param_.enable_pd_blockscan() ? access_ctx_->table_store_stat_.micro_access_cnt_ : 0;
    tablet_stat.pushdown_micro_block_cnt_ = access_ctx_->table_store_stat_.pushdown_micro_access_cnt_;
    if (!tablet_stat.is_valid()) {
      // do nothing
    } else if (OB_TMP_FAIL(::oceanbase::share::server_service<::oceanbase::storage::ObTabletStatMgr>()->report_stat(tablet_stat, report_succ))) {
      STORAGE_LOG_RET(ERROR, tmp_ret, "failed to report tablet stat", K(tmp_ret), K(tablet_stat));
    }
  }
}

int ObMultipleMerge::update_and_report_tablet_stat()
{
  int ret = OB_SUCCESS;
  if (NULL != access_ctx_->table_scan_stat_) {
    access_ctx_->table_scan_stat_->access_row_cnt_ += access_ctx_->table_store_stat_.logical_read_cnt_;
    access_ctx_->table_scan_stat_->rowkey_prefix_ = access_ctx_->table_store_stat_.rowkey_prefix_;
    access_ctx_->table_scan_stat_->bf_filter_cnt_ += access_ctx_->table_store_stat_.bf_filter_cnt_;
    access_ctx_->table_scan_stat_->bf_access_cnt_ += access_ctx_->table_store_stat_.bf_access_cnt_;
    access_ctx_->table_scan_stat_->empty_read_cnt_ += access_ctx_->table_store_stat_.empty_read_cnt_;
    access_ctx_->table_scan_stat_->fuse_row_cache_hit_cnt_ += access_ctx_->table_store_stat_.fuse_row_cache_hit_cnt_;
    access_ctx_->table_scan_stat_->fuse_row_cache_miss_cnt_ += access_ctx_->table_store_stat_.fuse_row_cache_miss_cnt_;
    access_ctx_->table_scan_stat_->block_cache_hit_cnt_ += access_ctx_->table_store_stat_.block_cache_hit_cnt_;
    access_ctx_->table_scan_stat_->block_cache_miss_cnt_ += access_ctx_->table_store_stat_.block_cache_miss_cnt_;
    access_ctx_->table_scan_stat_->row_cache_hit_cnt_ += access_ctx_->table_store_stat_.row_cache_hit_cnt_;
    access_ctx_->table_scan_stat_->row_cache_miss_cnt_ += access_ctx_->table_store_stat_.row_cache_miss_cnt_;
  }
  const compaction::ObBasicMergeScheduler *scheduler = nullptr;
  if (OB_ISNULL(scheduler = compaction::ObBasicMergeScheduler::get_merge_scheduler())) {
    // may be during the start phase
  } else if (scheduler->enable_adaptive_compaction()) {
    report_tablet_stat();
  }
  access_ctx_->table_store_stat_.reuse();
  return ret;
}

int ObMultipleMerge::process_fuse_row(const bool not_using_static_engine,
                                      ObDatumRow &in_row,
                                      ObDatumRow *&out_row)
{
  int ret = OB_SUCCESS;
  bool need_skip = false;
  bool is_filter_filtered = false;
  out_row = nullptr;
  access_ctx_->table_store_stat_.logical_read_cnt_++;
  if (OB_FAIL((not_using_static_engine)
          ?  project_row(in_row,
                         access_param_->iter_param_.out_cols_project_,
                         range_idx_delta_,
                         cur_row_)
          : project2output_exprs(in_row, cur_row_))) {
  } else if (need_fill_default_ && nop_pos_.count() > 0 && OB_FAIL(fuse_default(cur_row_))) {
  } else if (!need_fill_default_ && !need_output_row_with_nop_ && nop_pos_.count() > 0) {
    // this is for sample scan on increment data, we only output one row if increment data
    // has all the column data needed by the sample scan
    need_skip = true;
  } else if (!not_using_static_engine
             && OB_NOT_NULL(access_ctx_->lob_locator_helper_)
             && access_ctx_->lob_locator_helper_->enable_lob_locator_v2() == false
             && OB_FAIL(fill_lob_locator(cur_row_))) {
  } else if (need_padding_ && OB_FAIL(pad_columns(cur_row_))) {
  } else if (need_fill_virtual_columns_ && OB_FAIL(fill_virtual_columns(cur_row_))) {
  }
  if (OB_FAIL(ret)) {
  } else {
    INC_AND_CHECK_INTERRUPT_IN_SCAN(access_ctx_, scan_cnt_);
  }
  if (OB_SUCC(ret) && !need_skip) {
    if (in_row.fast_filter_skipped_) {
      in_row.read_flag_ = 0;
    } else if (OB_FAIL(check_filtered(cur_row_, is_filter_filtered))) {
    }
    if (OB_FAIL(ret)) {
    } else if (is_filter_filtered) {
    } else if (nullptr != access_ctx_->limit_param_
               && access_ctx_->out_cnt_ < access_ctx_->limit_param_->offset_) {
      // clear evaluated flag for next row.
      if (NULL != access_param_->get_op()) {
        access_param_->get_op()->clear_datum_eval_flag();
      }
      ++access_ctx_->out_cnt_;
    } else {
      out_row = &cur_row_;
      ++access_ctx_->out_cnt_;
    }
  }
  return ret;
}

void ObMultipleMerge::reset()
{
  reset_iter_array();
  inner_reset();
  tables_.reset();
  long_life_allocator_ = nullptr;
  stmt_iter_pool_ = nullptr;
  inited_ = false;
}

void ObMultipleMerge::reuse()
{
  local_row_allocator_.reset();
  reuse_iter_array();
  local_physical_read_.reset();
  range_idx_delta_ = 0;
  unprojected_row_.row_flag_.reset();
  if (nullptr != block_row_store_) {
    block_row_store_->reuse();
  }
  lob_reader_.reuse();
  scan_state_ = ScanState::NONE;
  is_unprojected_row_valid_ = false;
  curr_scan_index_ = 0;
  curr_rowkey_.reset();
}

void ObMultipleMerge::reclaim()
{
  reclaim_iter_array();
  inner_reset();
  tables_.reuse();
  unprojected_row_.row_flag_.reset();
  unprojected_row_.trans_info_ = nullptr;
}

void ObMultipleMerge::inner_reset()
{
  local_physical_read_.reset();
  if (nullptr != block_row_store_) {
    block_row_store_->~ObBlockRowStore();
    if (OB_NOT_NULL(access_ctx_->stmt_allocator_)) {
      access_ctx_->stmt_allocator_->free(block_row_store_);
    }
    block_row_store_ = nullptr;
  }
  if (nullptr != group_by_cell_) {
    group_by_cell_->~ObGroupByCell();
    if (OB_NOT_NULL(access_ctx_->stmt_allocator_)) {
      access_ctx_->stmt_allocator_->free(group_by_cell_);
    }
    group_by_cell_ = nullptr;
  }
  if (nullptr != skip_bit_) {
    if (OB_NOT_NULL(access_ctx_->stmt_allocator_)) {
      access_ctx_->stmt_allocator_->free(skip_bit_);
    }
    skip_bit_ = nullptr;
  }
  if (OB_UNLIKELY(nullptr != access_ctx_ && nullptr != access_ctx_->truncate_part_filter_)) {
    access_ctx_->truncate_part_filter_->uncombined_from_pd_filter();
  }
  padding_allocator_.reset();
  local_row_allocator_.reset();
  access_param_ = NULL;
  access_ctx_ = NULL;
  reset_extra_access_ctx();
  nop_pos_.reset();
  scan_cnt_ = 0;
  need_padding_ = false;
  need_fill_default_ = false;
  need_fill_virtual_columns_ = false;
  need_output_row_with_nop_ = false;
  range_idx_delta_ = 0;
  read_memtable_only_ = false;
  lob_reader_.reset();
  scan_state_ = ScanState::NONE;
  iter_del_row_ = false;
  is_unprojected_row_valid_ = false;
  curr_scan_index_ = 0;
  major_table_version_ = 0;
  major_physical_write_upper_ = 0;
  curr_rowkey_.reset();
}

void ObMultipleMerge::reset_extra_access_ctx()
{
  int ret = OB_SUCCESS;
  if (!extra_access_ctx_.created()) {
    // nothing
  } else {
    for (hash::ObHashMap<ObTabletID, ObTableAccessContext*>::iterator it = extra_access_ctx_.begin();
         it != extra_access_ctx_.end();
         ++it) {
      ObTableAccessContext *access_ctx = it->second;
      if (OB_ISNULL(access_ctx)) {
        // nothing to release
      } else if (access_ctx == access_ctx_) {
        // extra map should not own the main access ctx
      } else {
        ObIAllocator *allocator = access_ctx->stmt_allocator_;
        if (OB_ISNULL(allocator)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          ObStoreCtx *store_ctx = access_ctx->store_ctx_;
          access_ctx->store_ctx_ = nullptr;
          if (OB_NOT_NULL(store_ctx)) {
            store_ctx->~ObStoreCtx();
            allocator->free(store_ctx);
          }
          access_ctx->~ObTableAccessContext();
          allocator->free(access_ctx);
        }
      }
    }
    extra_access_ctx_.clear();
  }
}

void ObMultipleMerge::reset_iter_array(const bool can_reuse)
{
  if (can_reuse) {
    reclaim_iter_array();
  } else {
    ObStoreRowIterator *iter = NULL;
    for (int64_t i = 0; i < iters_.count(); ++i) {
      if (NULL != (iter = iters_.at(i))) {
        iter->~ObStoreRowIterator();
        if (OB_NOT_NULL(long_life_allocator_)) {
          long_life_allocator_->free(iter);
        }
        iter = NULL;
      }
    }
    iters_.reset();
  }
}

void ObMultipleMerge::reuse_iter_array()
{
  ObStoreRowIterator *iter = NULL;
  for (int64_t i = 0; i < iters_.count(); ++i) {
    if (NULL != (iter = iters_.at(i))) {
      iter->reuse();
      if (nullptr != stmt_iter_pool_) {
        stmt_iter_pool_->return_iter(iter);
      }
    }
  }
  if (nullptr != stmt_iter_pool_) {
    iters_.reuse();
  }
}

void ObMultipleMerge::reclaim_iter_array()
{
  ObStoreRowIterator *iter = NULL;
  for (int64_t i = 0; i < iters_.count(); ++i) {
    if (nullptr != (iter = iters_.at(i))) {
      iter->reclaim();
      stmt_iter_pool_->return_iter(iter);
    }
  }
  iters_.reuse();
}

int ObMultipleMerge::open(const data_plane::ILocalReadView *view,
                          const std::span<const ObDatumRange> physical_ranges,
                          bool *needs_overlay, const bool allow_overlay)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!inited_)) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "The ObMultipleMerge has not been inited, ", K(ret));
  } else if (OB_UNLIKELY(nullptr == access_param_ || nullptr == access_ctx_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(cur_row_.reserve(access_param_->get_max_out_col_cnt()))) {
  } else if (OB_FAIL(nop_pos_.init(*long_life_allocator_, access_param_->get_max_out_col_cnt()))) {
  } else if (FALSE_IT(set_base_version())) {
  } else if (access_param_->iter_param_.is_use_stmt_iter_pool()) {
    if (OB_FAIL(access_ctx_->alloc_iter_pool())) {
    } else {
      stmt_iter_pool_ = access_ctx_->get_stmt_iter_pool();
    }
  }
  if (OB_SUCC(ret)) {
    access_ctx_->block_row_store_ = block_row_store_;
    // Keep the previous generation pinned until the replacement is admitted.
    TabletPhysicalRead previous_read(std::move(local_physical_read_));
    ObMultipleMerge::reuse();
    if (view != nullptr && OB_FAIL(pin_local_read(*view, local_physical_read_))) {
    } else if (view != nullptr && needs_overlay != nullptr && local_physical_read() == nullptr) {
      *needs_overlay = false;
    } else if (view != nullptr && needs_overlay != nullptr) {
      if (allow_overlay || (ret = local_physical_read()->check_physical_scan()) == OB_NOT_SUPPORTED) {
        ret = OB_SUCCESS;
        for (const auto &range : physical_ranges) {
          if (OB_FAIL(check_local_physical_range(range))) {
            break;
          }
        }
      }
      if (ret == OB_NOT_SUPPORTED && allow_overlay) {
        *needs_overlay = true;
        access_param_->iter_param_.disable_blockscan();
        access_param_->iter_param_.disable_pd_filter();
        ret = OB_SUCCESS;
      } else if (OB_SUCC(ret)) {
        *needs_overlay = false;
      }
    }
    access_ctx_->pending_row_read_ = has_pending_rows_ ? local_physical_read_.lease() : nullptr;
    if (has_pending_rows_) {
      access_ctx_->query_flag_.set_not_use_row_cache();
      access_ctx_->query_flag_.set_not_use_fuse_row_cache();
    }
    if (OB_FAIL(ret)) {
    } else if (nullptr != block_row_store_ && OB_FAIL(block_row_store_->open(access_param_->iter_param_))) {
    } else if (nullptr != stmt_iter_pool_ && 0 != iters_.count()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      scan_cnt_ = 0;
    }
  }
  return ret;
}

int ObMultipleMerge::alloc_row_store(ObTableAccessContext &context, const ObTableAccessParam &param)
{
  int ret = OB_SUCCESS;
  void *buf = nullptr;
  if (OB_UNLIKELY((param.iter_param_.enable_pd_aggregate() || param.iter_param_.enable_pd_group_by()) &&
      (ObQRIterType::T_SINGLE_GET == get_type() || ObQRIterType::T_MULTI_GET == get_type()))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(param.iter_param_.enable_pd_group_by() && context.query_flag_.is_reverse_scan())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (param.iter_param_.enable_pd_aggregate()) {
    if (OB_ISNULL(buf = context.stmt_allocator_->alloc(sizeof(ObAggregatedStore)))) {
      ret = common::OB_ALLOCATE_MEMORY_FAILED;
    } else {
      block_row_store_ = new (buf) ObAggregatedStore(
          param.iter_param_.vectorized_enabled_ ? param.get_op()->get_batch_size() : AGGREGATE_STORE_BATCH_SIZE,
          param.get_op()->get_eval_ctx(),
          context);
    }
  } else if (ObQRIterType::T_SINGLE_GET != get_type()) {
    if (param.iter_param_.vectorized_enabled_) {
      if (OB_ISNULL(buf = context.stmt_allocator_->alloc(sizeof(ObVectorStore)))) {
        ret = common::OB_ALLOCATE_MEMORY_FAILED;
      } else {
        block_row_store_ = new (buf) ObVectorStore(
            param.get_op()->get_batch_size(),
            param.get_op()->get_eval_ctx(),
            context,
            skip_bit_);
      }
    } else if (param.iter_param_.enable_pd_blockscan()) {
      if (OB_ISNULL(buf = context.stmt_allocator_->alloc(sizeof(ObBlockRowStore)))) {
        ret = common::OB_ALLOCATE_MEMORY_FAILED;
        LOG_WARN("fail to alloc row store");
      } else {
        block_row_store_ = new (buf) ObBlockRowStore(context);
      }
    }
  }
  if (OB_SUCC(ret) && nullptr != block_row_store_) {
    if (OB_FAIL(block_row_store_->init(param))) {
    }
  }
  if (OB_SUCC(ret) && param.iter_param_.enable_pd_group_by() && !param.iter_param_.vectorized_enabled_) {
    if (OB_ISNULL(buf = context.stmt_allocator_->alloc(sizeof(ObGroupByCell)))) {
      ret = common::OB_ALLOCATE_MEMORY_FAILED;
    } else if (FALSE_IT(group_by_cell_ = new (buf) ObGroupByCell(0, *context.stmt_allocator_))) {
    } else if (OB_FAIL(group_by_cell_->init_for_single_row(param, context, param.get_op()->get_eval_ctx()))) {
    }
  }
  return ret;
}

int ObMultipleMerge::fuse_default(ObDatumRow &row)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  int64_t idx = 0;
  const ObIArray<ObColumnParam *> *out_cols_param = access_param_->iter_param_.get_col_params();
  if (OB_ISNULL(out_cols_param)) {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < nop_pos_.count(); ++i) {
    if (OB_FAIL(nop_pos_.get_nop_pos(i, pos))) {
    } else {
      idx = access_param_->iter_param_.out_cols_project_->at(pos);
      ObObj def_cell(out_cols_param->at(idx)->get_orig_default_value());
      if (is_lob_storage(def_cell.get_type())
          && OB_FAIL(fuse_lob_default(def_cell, out_cols_param->at(idx)->get_column_id()))) {
        STORAGE_LOG(WARN, "Fail to fuse lob default, ", K(ret));
      } else if (NULL == access_param_->output_exprs_) {
        if (OB_FAIL(row.storage_datums_[pos].from_obj(def_cell))) {
        }
      } else {
        // skip virtual column which has nop default value.
        if (!def_cell.is_nop_value()) {
          sql::ObExpr *expr = access_param_->output_exprs_->at(pos);
          sql::ObDatum &datum = expr->locate_datum_for_write(
              access_param_->get_op()->get_eval_ctx());
          sql::ObEvalInfo &eval_info = expr->get_eval_info(
              access_param_->get_op()->get_eval_ctx());
          if (OB_FAIL(datum.from_obj(def_cell, expr->obj_datum_map_))) {
          } else if (is_lob_storage(def_cell.get_type()) &&
                     OB_FAIL(sql::ob_adjust_lob_datum(
                         access_param_->get_op()->get_eval_ctx().exec_ctx_,
                         def_cell, expr->obj_meta_, expr->obj_datum_map_,
                         lob_reader_.get_allocator(), datum))) {
          } else {
            eval_info.evaluated_ = true;
          }
        }
      }
    }
  }
  return ret;
}

int ObMultipleMerge::fill_lob_locator(ObDatumRow &row)
{
  int ret = OB_SUCCESS;
  if (NULL != access_ctx_->lob_locator_helper_) {
    if (!access_ctx_->lob_locator_helper_->is_valid()) {
      ret = OB_ERR_UNEXPECTED;
      STORAGE_LOG(WARN, "Unexpected lob locator helper", K(ret),
                  KPC(access_ctx_->lob_locator_helper_));
    } else if (access_ctx_->lob_locator_helper_->enable_lob_locator_v2()) {
      if (OB_FAIL(access_ctx_->lob_locator_helper_->fill_lob_locator_v2(row,
                                                                        *access_ctx_,
                                                                        *access_param_))) {
      }
    } else { // locator v1
      if (OB_FAIL(access_ctx_->lob_locator_helper_->fill_lob_locator(unprojected_row_,
                                                                     false,
                                                                     *access_param_))) {
      }
    }
  }
  return ret;
}

int ObMultipleMerge::pad_columns(ObDatumRow &row)
{
  int ret = OB_SUCCESS;
  const common::ObIArray<int32_t> *padding_cols = access_param_->padding_cols_;
  int32_t idx = 0;
  const ObIArray<ObColumnParam *> *out_cols_param = access_param_->iter_param_.get_col_params();
  if (OB_ISNULL(out_cols_param)) {
    ret = OB_ERR_UNEXPECTED;
  }

  for (int64_t i = 0; OB_SUCC(ret) && NULL != padding_cols && i < padding_cols->count(); ++i) {
    idx = padding_cols->at(i);
    const int64_t col_idx = access_param_->iter_param_.out_cols_project_->at(idx);
    share::schema::ObColumnParam *col_param = out_cols_param->at(col_idx);
    if (NULL == access_param_->output_exprs_) {
      if (OB_FAIL(pad_column(col_param->get_meta_type(), col_param->get_accuracy(), padding_allocator_, row.storage_datums_[idx]))) {
      }
    } else {
      sql::ObExpr *e = access_param_->output_exprs_->at(idx);
      if (e->arg_cnt_ > 0 && unprojected_row_.storage_datums_[col_idx].is_nop()) {
        // do nothing for virtual column with no data read,
        // datum is filled && padded in fill_virtual_columns().
      } else {
        if (OB_ISNULL(access_param_->get_op())) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(pad_column(col_param->get_accuracy(), access_param_->get_op()->get_eval_ctx(), *e))) {
        }
      }
    }
  }
  return ret;
}

int ObMultipleMerge::fill_virtual_columns(ObDatumRow &row)
{
  int ret = OB_SUCCESS;
  if (NULL != access_param_->get_op()) {
    for (int64_t i = 0; OB_SUCC(ret) && i < nop_pos_.count(); i++) {
      int64_t pos = 0;
      if (OB_FAIL(nop_pos_.get_nop_pos(i, pos))) {
      } else {
        sql::ObExpr *expr = access_param_->output_exprs_->at(pos);
        // table scan access exprs is column reference expr, only virtual column has argument.
        if (expr->arg_cnt_ > 0) {
          ObDatum *datum = NULL;
          access_param_->get_op()->clear_datum_eval_flag();
          if (OB_FAIL(expr->eval(access_param_->get_op()->get_eval_ctx(), datum))) {
          } else if (need_padding_ && expr->obj_meta_.is_fixed_len_char_type()) {
            const int64_t col_idx = access_param_->iter_param_.out_cols_project_->at(pos);
            if (OB_ISNULL(access_param_->get_op())) {
              ret = OB_ERR_UNEXPECTED;
            } else if (OB_FAIL(pad_column(access_param_->iter_param_.get_col_params()->at(col_idx)->get_accuracy(),
                                          access_param_->get_op()->get_eval_ctx(),
                                          *expr))) {
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObMultipleMerge::check_filtered(const ObDatumRow &row, bool &filtered)
{
  int ret = OB_SUCCESS;
  auto *sample_executor = static_cast<ObSampleFilterExecutor *>(access_ctx_->get_sample_executor());
  if (nullptr != sample_executor && OB_FAIL(sample_executor->check_filtered_after_fuse(filtered))) {
  } else if (!filtered && NULL != access_param_->op_filters_ && !access_param_->op_filters_->empty()) {
    // Execute filter in sql static typing engine.
    // %row is already projected to output expressions for main table scan.
    if (OB_FAIL(access_param_->get_op()->filter_row_outside(*access_param_->op_filters_, *skip_bit_, filtered))) {
    }
  }
  if (OB_SUCC(ret) && !filtered) {
    ObTruncatePartitionFilter *truncate_filter = access_ctx_->get_truncate_part_filter();
    if (nullptr != truncate_filter && truncate_filter->is_normal_filter() &&
        OB_FAIL(truncate_filter->filter(unprojected_row_, filtered))) {
    }
  }
  return ret;
}

const ObTableIterParam * ObMultipleMerge::get_actual_iter_param(const ObITable *table) const
{
  const ObTableIterParam *ptr = NULL;
  if (OB_ISNULL(table)) {
    STORAGE_LOG_RET(WARN, OB_INVALID_ARGUMENT, "input table is NULL", KP(table));
  } else{
    ptr = &access_param_->iter_param_;
  }
  return ptr;
}

int ObMultipleMerge::prepare_read_tables(bool refresh)
{
  int ret = OB_SUCCESS;
  tables_.reuse();
  const bool is_mds_query = access_param_->iter_param_.is_mds_query_;
  if (OB_UNLIKELY(NULL == get_table_param_ || !access_param_->is_valid() || NULL == access_ctx_)) {
    ret = OB_NOT_INIT;
  } else if (is_mds_query) {
    ObTableStoreIterator *table_store_iter = get_table_param_->tablet_iter_.table_iter();
    table_store_iter->reset();
    if (OB_FAIL(prepare_mds_tables(refresh))) {
    } else if (OB_FAIL(prepare_tables_from_iterator(*table_store_iter, &get_table_param_->sample_info_))) {
    }
  } else if (!refresh && get_table_param_->tablet_iter_.table_iter()->is_valid()) {
    if (OB_FAIL(prepare_tables_from_iterator(
        *get_table_param_->tablet_iter_.table_iter(), &get_table_param_->sample_info_))) {
    }
  } else if (FALSE_IT(get_table_param_->tablet_iter_.table_iter()->reset())) {
  } else {
    if (OB_UNLIKELY(get_table_param_->frozen_version_ != -1)) {
      if (!get_table_param_->sample_info_.is_no_sample()) {
        ret = OB_NOT_SUPPORTED;
      } else if (OB_FAIL(get_table_param_->tablet_iter_.refresh_read_tables_from_tablet(
          get_table_param_->frozen_version_,
          false/*allow_not_ready*/,
          true/*major_sstable_only*/))) {
      }
    } else if (OB_FAIL(get_table_param_->tablet_iter_.refresh_read_tables_from_tablet(
        generate_read_tables_version(),
        false/*allow_not_ready*/,
        false/*major_sstable_only*/))) {
    }

    if (OB_SUCC(ret)) {
      if (OB_FAIL(prepare_tables_from_iterator(
          *get_table_param_->tablet_iter_.table_iter(),
          &get_table_param_->sample_info_))) {
      }
    }
  }
  return ret;
}

int ObMultipleMerge::prepare_mds_tables(bool refresh)
{
  int ret = OB_SUCCESS;

  if (OB_UNLIKELY(refresh)) {
    ret = OB_NOT_SUPPORTED;
  } else {
    ObTabletTableIterator &tablet_iter = get_table_param_->tablet_iter_;
    int64_t snapshot_version = get_table_param_->frozen_version_;
    if (-1 == snapshot_version) {
      snapshot_version = access_ctx_->store_ctx_->get_snapshot_version().get_val_for_tx();
    }

    if (OB_FAIL(tablet_iter.get_mds_sstables_from_tablet(snapshot_version))) {
    } else {
    }
  }

  return ret;
}

int ObMultipleMerge::prepare_tables_from_iterator(
    ObTableStoreIterator &table_iter,
    const common::SampleInfo *sample_info)
{
  int ret = OB_SUCCESS;
  table_iter.resume();
  read_memtable_only_ = false;
  has_pending_rows_ = false;
  int64_t major_version = -1;
  major_table_version_ = 0;
  major_physical_write_upper_ = 0;
  while (OB_SUCC(ret)) {
    ObITable *table_ptr = nullptr;
    bool need_table = true;
    if (OB_FAIL(table_iter.get_next(table_ptr))) {
      if (OB_ITER_END != ret) {
      }
    } else if (OB_ISNULL(table_ptr)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (table_ptr->is_major_sstable()) {
      major_table_version_ = table_ptr->get_snapshot_version();
      major_physical_write_upper_ = static_cast<const ObSSTable *>(table_ptr)->get_physical_write_upper();
      if (major_table_version_ <= 0 || major_physical_write_upper_ < 0) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
    if (OB_SUCC(ret) && nullptr != sample_info && !sample_info->is_no_sample()) {
      need_table = false;
      if (SampleInfo::SAMPLE_ALL_DATA == sample_info->scope_) {
        need_table = true;
      } else if (SampleInfo::SAMPLE_BASE_DATA == sample_info->scope_) {
        need_table = table_ptr->is_major_sstable();
      } else if (SampleInfo::SAMPLE_INCR_DATA == sample_info->scope_) {
        need_table = !table_ptr->is_major_sstable();
      }
    }
    if (OB_SUCC(ret) && need_table) {
      need_table = check_table_need_read(*table_ptr, major_version);
    }
    if (OB_SUCC(ret) && need_table) {
      if (table_ptr->no_data_to_read() || (table_ptr->is_memtable() && table_ptr->is_empty())) {
        continue;
      } else if (!table_ptr->is_sstable()) {
        ret = OB_NOT_SUPPORTED;
        break;
      }
      has_pending_rows_ |= static_cast<const ObSSTable *>(table_ptr)->contain_uncommitted_row();
      if (OB_FAIL(tables_.push_back(table_ptr))) {
      }
    }
  } // end while
  if (OB_ITER_END == ret) {
    ret = OB_SUCCESS;
  }
  if (OB_SUCC(ret)) {
    if (tables_.count() > common::MAX_TABLE_CNT_IN_STORAGE) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  if (OB_SUCC(ret) && tables_.empty()) {
    read_memtable_only_ = true;
  }

  return ret;
}

int ObMultipleMerge::refresh_table_on_demand()
{
  int ret = OB_SUCCESS;
  bool need_refresh = false;
  if (OB_UNLIKELY(!inited_)) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "ObMultipleMerge has not been inited", K(ret));
  } else if (ScanState::NONE == scan_state_) {
  } else if (get_table_param_->pin_tables_ || get_table_param_->sample_info_.is_block_sample() ||
             get_table_param_->sample_info_.is_ddl_block_sample() ||
             (nullptr != block_row_store_ && !block_row_store_->can_refresh())) {
    // TODO : @yuanzhe refactor block sample for table refresh
    STORAGE_LOG(DEBUG, "skip refresh table for block sample or aggregated in prefetch",
        K(get_table_param_->sample_info_.is_block_sample()), K(get_table_param_->sample_info_.is_ddl_block_sample()), KPC(block_row_store_));
  } else if (OB_FAIL(check_need_refresh_table(need_refresh))) {
    STORAGE_LOG(WARN, "fail to check need refresh table", K(ret));
  } else if (need_refresh) {
    bool refreshed = false;
    if (ScanState::BATCH == scan_state_) {
      if (OB_NOT_NULL(block_row_store_)) {
        block_row_store_->disable();
      }
    } else if (!is_unprojected_row_valid_ && ScanState::SINGLE_ROW == scan_state_) {
      // do nothing
    } else if (OB_FAIL(save_curr_rowkey())) {
      if (OB_NOT_IMPLEMENT == ret) {
        ret = OB_SUCCESS;
        // do nothing
      } else {
        STORAGE_LOG(WARN, "fail to save current rowkey", K(ret));
      }
    } else if (FALSE_IT(reset_iter_array(access_param_->is_use_global_iter_pool()))) {
    } else if (OB_FAIL(refresh_tablet_iter())) {
    } else if (OB_FAIL(prepare_read_tables(true/*refresh*/))) {
    } else if (OB_FAIL(build_extra_access_ctx())) {
    } else if (OB_FAIL(reset_tables())) {
    } else if (OB_UNLIKELY(access_param_->iter_param_.need_truncate_filter()) &&
               OB_FAIL(prepare_truncate_filter())) {
    } else if (nullptr != block_row_store_ && FALSE_IT(block_row_store_->reuse())) {
    } else {
      refreshed = true;
    }

    if (OB_SUCC(ret) && refreshed) {
      STORAGE_LOG(INFO, "table refreshed", "tablet_id", access_param_->iter_param_.tablet_id_,
                  K(curr_scan_index_), K(scan_state_), K_(major_table_version));
    }
  }
  return ret;
}

int ObMultipleMerge::refresh_tablet_iter()
{
  int ret = OB_SUCCESS;
  ObLS *tenant_ls = nullptr;
  if (OB_UNLIKELY(!get_table_param_->tablet_iter_.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    // reset first, in case get_read_tables fail and rowkey_read_info_ become dangling
    access_param_->iter_param_.rowkey_read_info_ = nullptr;
    const int64_t remain_timeout = THIS_WORKER.get_timeout_remain();
    const common::ObTabletID &tablet_id = get_table_param_->tablet_iter_.get_tablet()->get_tablet_meta().tablet_id_;
    const int64_t snapshot_version = generate_read_tables_version();
    if (OB_UNLIKELY(remain_timeout <= 0)) {
      ret = OB_TIMEOUT;
    } else if (OB_FAIL(::oceanbase::share::server_service<::oceanbase::storage::ObLSService>()->get_ls(tenant_ls))) {
    } else if (OB_FAIL(tenant_ls->get_tablet_svr()->get_read_tables(
        tablet_id,
        remain_timeout,
        snapshot_version,
        snapshot_version,
        get_table_param_->tablet_iter_,
        false/*allow_not_ready*/))) {
    } else {
      get_table_param_->refreshed_merge_ = this;
      access_param_->iter_param_.rowkey_read_info_ =
        &(get_table_param_->tablet_iter_.get_tablet_handle().get_obj()->get_rowkey_read_info());
    }
  }
  return ret;
}

int ObMultipleMerge::init_lob_reader(
    const ObTableIterParam &iter_param,
    ObTableAccessContext &access_ctx)
{
  int ret = OB_SUCCESS;
  if (iter_param.has_lob_column_out_) {
    lob_reader_.reset();
    if (OB_FAIL(lob_reader_.init(iter_param, access_ctx))) {
    }
  }
  return ret;
}

int ObMultipleMerge::fill_group_idx_if_need(blocksstable::ObDatumRow &row)
{
  int ret = OB_SUCCESS;
  if (access_param_->iter_param_.need_fill_group_idx()) {
    const uint64_t col_idx = access_param_->iter_param_.get_group_idx_col_index();
    if (col_idx < 0 || col_idx >= row.get_column_count()) {
      ret = OB_ERR_UNEXPECTED;
      STORAGE_LOG(WARN, "invalid iter idx col", K(ret), K(col_idx), K(row.get_column_count()));
    } else {
      row.storage_datums_[col_idx].reuse();
      row.storage_datums_[col_idx].set_int(row.group_idx_);
    }
  }
  return ret;
}

int ObMultipleMerge::read_lob_columns_full_data(blocksstable::ObDatumRow &row)
{
  int ret = OB_SUCCESS;
  const ObIArray<ObColDesc> *out_cols = access_param_->iter_param_.get_out_col_descs();
  if (!lob_reader_.is_init()) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "ObLobDataReader not init", K(ret));
  } else if (OB_ISNULL(out_cols)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (out_cols->count() != row.count_) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("Invalid col count", K(row), KPC(out_cols));
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < row.count_; ++i) {
      blocksstable::ObStorageDatum &datum = row.storage_datums_[i];
      if (out_cols->at(i).col_type_.is_lob_storage()) {
        if (OB_FAIL(lob_reader_.read_lob_data(datum, out_cols->at(i).col_type_.get_collation_type()))) {
        } else {
        }
      }
    }
  }
  return ret;
}

OB_INLINE bool ObMultipleMerge::need_handle_lob_columns(const blocksstable::ObDatumRow &row)
{
  bool bret = !access_ctx_->query_flag_.is_skip_read_lob() &&
              access_param_->iter_param_.has_lob_column_out_ &&
              row.row_flag_.is_exist();
  if (bret &&
      OB_NOT_NULL(access_ctx_->lob_locator_helper_) &&
      access_ctx_->lob_locator_helper_->enable_lob_locator_v2() &&
      !is_sys_table(access_param_->iter_param_.table_id_)) {
    bret = false;
    for (int64_t i = access_param_->iter_param_.get_schema_rowkey_count(); !bret && i < row.count_; ++i) {
      blocksstable::ObStorageDatum &datum = row.storage_datums_[i];
      ObObjMeta datum_meta = access_param_->iter_param_.get_col_params()->at(i)->get_meta_type();
      if (datum_meta.is_lob_storage() && !datum.is_null() && !datum.is_nop()) {
        const ObLobCommon *lob_common = reinterpret_cast<const ObLobCommon *>(datum.ptr_);
        bret |= (!lob_common->in_row_);
      }
    }
  }
  return bret;
}

// handle lobs before process_fuse_row
// 1. if query flag is skip_read_lob do nothing (LocalScan)
// 2. if use lob locator v2, fill lob header
// 3. if use lob locator v1, read full lob data (the same as 4.0)
int ObMultipleMerge::handle_lob_before_fuse_row()
{
  int ret = OB_SUCCESS;
  // reuse lob locator every row because output filter shared common expr is already fixed
  reuse_lob_locator();
  // Do not change this behavior dynamically while a scan is running;
  // otherwise the locator helper may not match the selected compatibility mode.
  // but lob_locator_helper is not initialized.
  if (OB_NOT_NULL(access_ctx_->lob_locator_helper_)
            && access_ctx_->lob_locator_helper_->enable_lob_locator_v2()) {
    if (OB_FAIL(fill_lob_locator(unprojected_row_))) {
    }
  } else {
    // no lob locator v2, read full lob data without header
    if (OB_FAIL(read_lob_columns_full_data(unprojected_row_))) {
    }
  }
  return ret;
}

int ObMultipleMerge::fuse_lob_default(ObObj &def_cell, const uint64_t col_id)
{
  // Do not change this behavior dynamically while a scan is running;
  // otherwise the locator helper may not match the selected compatibility mode.
  // but lob_locator_helper is not initialized.
  int ret = OB_SUCCESS;
  ObLobLocatorHelper *lob_locator_helper = access_ctx_->lob_locator_helper_;
  if (access_ctx_->query_flag_.is_skip_read_lob()) { // skip means skip read full lob data
    if (OB_FAIL(lob_reader_.fuse_disk_lob_header(def_cell))) {
    }
  } else if (OB_NOT_NULL(lob_locator_helper)) {
    if (nullptr == access_param_->output_exprs_
        || !is_sys_table(access_param_->iter_param_.table_id_)) {
      if (OB_FAIL(lob_reader_.fuse_disk_lob_header(def_cell))) {
      }
    } else { // fuse memory locator
      if (!lob_locator_helper->is_valid()) {
        ret = OB_ERR_UNEXPECTED;
        STORAGE_LOG(WARN, "Unexpected lob locator helper", K(ret),
                    KPC(access_ctx_->lob_locator_helper_));
      } else if (access_ctx_->lob_locator_helper_->fuse_mem_lob_header(def_cell,
                  col_id, is_sys_table(access_param_->iter_param_.table_id_))) {
        STORAGE_LOG(WARN, "fuse lob default with locator v2 failed", K(ret));
      }
    }
  } else {
    // not skip read lob, no lob locator helper, the result is full default value without header
  }
  return ret;
}

void ObMultipleMerge::reuse_lob_locator()
{
  if (NULL != access_ctx_->lob_locator_helper_) {
    access_ctx_->lob_locator_helper_->reuse();
  }
  lob_reader_.reuse();
}

int ObMultipleMerge::handle_4377(const char* func)
{
  int ret = OB_ERR_DEFENSIVE_CHECK;
  ObString func_name = ObString::make_string(func);
  LOG_USER_ERROR(OB_ERR_DEFENSIVE_CHECK, func_name.length(), func_name.ptr());
  LOG_ERROR_RET(OB_ERR_DEFENSIVE_CHECK,
                "Fatal Error!!! Catch a defensive error! index lookup: row not found in data-table",
                K(ret), KPC(access_ctx_->store_ctx_));
  LOG_DBA_ERROR_V2(OB_STORAGE_DEFENSIVE_CHECK_FAIL,
                   OB_ERR_DEFENSIVE_CHECK,
                   "msg", "Fatal Error!!! Catch a defensive error!",
                   "index lookup: row not found in data-table");
  dump_table_statistic_for_4377();
  return ret;
}

void ObMultipleMerge::dump_table_statistic_for_4377()
{
  int ret = OB_SUCCESS;
  int64_t table_idx = -1;

  LOG_ERROR("==================== Start table info ====================");
  for (table_idx = tables_.count() - 1; table_idx >= 0; --table_idx) {
    ObITable *table = tables_.at(table_idx);
    LOG_ERROR("Dump table info", K(ret), KPC(table));
  }
  LOG_ERROR("==================== End table info ====================");
}

void ObMultipleMerge::set_base_version() const {
  // When the major table is currently being processed, the snapshot version is taken and placed
  // in the current context for base version to filter unnecessary rows in the mini or minor sstable
  if (is_scan()) {
    const ObTablet *tablet = get_table_param_->tablet_iter_.get_tablet();
    access_ctx_->trans_version_range_.base_version_ =
        nullptr != tablet && tablet->get_tablet_meta().has_readable_transaction_row_coverage()
        ? major_physical_write_upper_ : major_table_version_;
  }
}

int64_t ObMultipleMerge::generate_read_tables_version() const
{
  return get_table_param_->sample_info_.is_no_sample() ?
         access_ctx_->store_ctx_->get_snapshot_version().get_val_for_tx() : INT64_MAX;
}

bool ObMultipleMerge::check_table_need_read(const ObITable &table, int64_t &major_version) const
{
  UNUSEDx(table, major_version);
  return true;
}

int ObMultipleMerge::prepare_truncate_filter()
{
  int ret = OB_SUCCESS;
  // An empty major can still supply the truncate boundary for the Rust lease.
  if (nullptr != access_param_ && nullptr != access_ctx_ &&
      access_param_->iter_param_.need_truncate_filter() &&
      (tables_.count() > 0 || major_table_version_ > 0)) {
    ObVersionRange read_version_range(major_table_version_, access_ctx_->trans_version_range_.snapshot_version_);
    if (OB_FAIL(ObTruncatePartitionFilterFactory::build_truncate_partition_filter(
          *get_table_param_->tablet_iter_.get_tablet(),
          access_param_->iter_param_.get_read_info()->get_columns_desc(),
          access_param_->iter_param_.get_read_info()->get_columns(),
          read_version_range,
          access_ctx_->stmt_allocator_,
          access_ctx_->truncate_part_filter_))) {
    }
  }
  return ret;
}

}
}
