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
#include "observer/composition/retrieval/text_retrieval_scan.h"
#include "observer/composition/retrieval/retrieval_registration.h"
#include "sql/das/iter/ob_das_scan_iter.h"
#include "sql/das/iter/sparse_retrieval/ob_das_text_retrieval_engine.h"
#include "sql/das/ob_das_ir_define.h"
#include "storage/access/ob_table_scan_range.h"
#include "share/rc/ob_server_runtime.h"
#include "share/ob_est_row_count_record.h"
#include "share/ob_simple_batch.h"

#include <algorithm>
#include <limits>

namespace oceanbase
{
using namespace share;
namespace sql
{

using namespace storage;

TextRetrievalScan::TextRetrievalScan()
  : ObDASIter(ObDASIterType::DAS_ITER_TEXT_RETRIEVAL_MERGE),
    mem_context_(nullptr),
    myself_allocator_(lib::ObMemAttr("SRMergeIterSelf"), OB_MALLOC_NORMAL_BLOCK_SIZE),
    ir_ctdef_(nullptr),
    ir_rtdef_(nullptr),
    tx_desc_(nullptr),
    snapshot_(nullptr),
    query_tokens_(),
    dim_weights_(),
    ranking_(),
    lookup_keys_(),
    boolean_program_(),
    lookup_ranges_(),
    estimator_(),
    estimator_initialized_(false),
    block_iters_(),
    seek_keys_(nullptr),
    hits_(nullptr),
    max_batch_size_(0),
    token_frequency_(nullptr),
    total_doc_cnt_scan_param_(nullptr),
    inv_scan_params_(),
    inv_agg_params_(),
    block_max_scan_params_(),
    block_max_iter_param_(),
    doc_length_est_param_(),
    doc_length_est_stat_cols_(),
    topk_limit_(0),
    total_doc_cnt_tablet_id_(),
    inv_idx_tablet_id_(),
    flags_(0),
    check_rangekey_inited_(false),
    inv_idx_tablet_switched_(false),
    is_inited_(false)
{
}

int TextRetrievalScan::inner_init(ObDASIterParam &param)
{
  int ret = OB_SUCCESS;
  if (IS_INIT) {
    ret = OB_INIT_TWICE;
  } else if (OB_UNLIKELY(ObDASIterType::DAS_ITER_TEXT_RETRIEVAL_MERGE != param.type_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObDASTRMergeIterParam &merge_param = static_cast<ObDASTRMergeIterParam &>(param);
    ir_ctdef_ = merge_param.ir_ctdef_;
    ir_rtdef_ = merge_param.ir_rtdef_;
    tx_desc_ = merge_param.tx_desc_;
    snapshot_ = merge_param.snapshot_;
    flags_ = merge_param.flags_;
    for (int64_t i = 0; OB_SUCC(ret) && i < merge_param.query_tokens_.count(); ++i) {
      if (OB_FAIL(query_tokens_.push_back(merge_param.query_tokens_.at(i)))) {
      }
    }
    for (const auto &node : merge_param.boolean_nodes_) {
      boolean_program_.push_back({node.term, node.children, node.occurrence});
    }
    if (merge_param.dim_weights_.count() >= 1) {
      for (int64_t i = 0; OB_SUCC(ret) && i < merge_param.dim_weights_.count(); ++i) {
        if (OB_FAIL(dim_weights_.push_back(merge_param.dim_weights_.at(i)))) {
        }
      }
    }
    if (OB_FAIL(ret)) {
    } else if (OB_ISNULL(ir_ctdef_) || OB_ISNULL(ir_rtdef_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (topk_mode_ && OB_FAIL(init_topk_limit())) {
    } else if (OB_ISNULL(mem_context_)) {
      lib::ContextParam mem_param;
      mem_param.set_mem_attr("TextMergeIter", ObCtxIds::DEFAULT_CTX_ID);
      if (OB_FAIL(CURRENT_CONTEXT->CREATE_CONTEXT(mem_context_, mem_param))) {
      }
    }
    if (OB_SUCC(ret)) {
      max_batch_size_ = merge_param.max_batch_size_;
      block_iters_.set_allocator(&myself_allocator_);
      token_frequency_ = ir_ctdef_->inv_scan_token_frequency_col_;
      if (max_batch_size_ <= 0) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_ISNULL(hits_ = OB_NEW_ARRAY(fulltext::Hit, &myself_allocator_, max_batch_size_))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        is_inited_ = true;
      }
    }
  }
  return ret;
}

int TextRetrievalScan::init_das_iter_scan_params()
{
  int ret = OB_SUCCESS;
  const int64_t dim_iter_cnt = taat_mode_ ? 1 : query_tokens_.count();
  if (!ir_ctdef_->need_estimate_total_doc_cnt() && 0 != dim_iter_cnt) {
    void *buf = nullptr;
    if (OB_ISNULL(buf = myself_allocator_.alloc(sizeof(ObTableScanParam)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      total_doc_cnt_scan_param_ = new (buf) ObTableScanParam();
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(init_das_iter_scan_param(
        total_doc_cnt_tablet_id_,
        ir_ctdef_->get_doc_agg_ctdef(),
        ir_rtdef_->get_doc_agg_rtdef(),
        tx_desc_, snapshot_, mem_context_->get_arena_allocator(),
        *total_doc_cnt_scan_param_))) {
    } else {
      static_cast<ObDASScanIter*>(children_[children_cnt_ - 1])->set_scan_param(*total_doc_cnt_scan_param_);
    }
  }

  if (OB_SUCC(ret) && 0 != dim_iter_cnt) {
    if (OB_ISNULL(seek_keys_ = OB_NEW_ARRAY(fulltext::DocKey, &myself_allocator_, dim_iter_cnt))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (FALSE_IT(inv_scan_params_.set_allocator(&myself_allocator_))) {
    } else if (OB_FAIL(inv_scan_params_.init(dim_iter_cnt))) {
    } else if (OB_FAIL(inv_scan_params_.prepare_allocate(dim_iter_cnt))) {
    }

    if (OB_FAIL(ret) || !ir_ctdef_->need_inv_idx_agg()) {
    } else if (FALSE_IT(inv_agg_params_.set_allocator(&myself_allocator_))) {
    } else if (OB_FAIL(inv_agg_params_.init(dim_iter_cnt))) {
    } else if (OB_FAIL(inv_agg_params_.prepare_allocate(dim_iter_cnt))) {
    }

    if (OB_SUCC(ret)) {
      void *inv_buf = nullptr;
      if (OB_ISNULL(inv_buf = myself_allocator_.alloc(sizeof(ObTableScanParam) * dim_iter_cnt))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        ObTableScanParam *scan_params = static_cast<ObTableScanParam*>(inv_buf);
        for (int64_t i = 0; OB_SUCC(ret) && i < dim_iter_cnt; ++i) {
          inv_scan_params_[i] = new (&scan_params[i]) ObTableScanParam();
          if (OB_FAIL(init_das_iter_scan_param(
              inv_idx_tablet_id_,
              ir_ctdef_->get_inv_idx_scan_ctdef(), ir_rtdef_->get_inv_idx_scan_rtdef(),
              tx_desc_, snapshot_, mem_context_->get_arena_allocator(),
              *inv_scan_params_[i]))) {
          } else {
            inv_scan_params_[i]->scan_flag_.scan_order_ = ObQueryFlag::Forward;
            static_cast<ObDASScanIter*>(children_[i])->set_scan_param(*inv_scan_params_[i]);
          }
        }
      }

      if (OB_SUCC(ret) && ir_ctdef_->need_inv_idx_agg()) {
        void *agg_buf = nullptr;
        if (OB_ISNULL(agg_buf = myself_allocator_.alloc(sizeof(ObTableScanParam) * dim_iter_cnt))) {
          ret = OB_ALLOCATE_MEMORY_FAILED;
        } else {
          ObTableScanParam *agg_params = static_cast<ObTableScanParam*>(agg_buf);
          for (int64_t i = 0; OB_SUCC(ret) && i < dim_iter_cnt; ++i) {
            inv_agg_params_[i] = new (&agg_params[i]) ObTableScanParam();
            if (OB_FAIL(init_das_iter_scan_param(
                inv_idx_tablet_id_,
                ir_ctdef_->get_inv_idx_agg_ctdef(),
                ir_rtdef_->get_inv_idx_agg_rtdef(),
                tx_desc_, snapshot_, mem_context_->get_arena_allocator(),
                *inv_agg_params_[i]))) {
            } else {
              static_cast<ObDASScanIter*>(children_[i + dim_iter_cnt])->set_scan_param(*inv_agg_params_[i]);
            }
            inv_scan_params_[i]->scan_flag_.scan_order_ = ObQueryFlag::Forward;
          }
        }
      }

    }
  }
  return ret;
}

int TextRetrievalScan::init_block_max_iter_param()
{
  int ret = OB_SUCCESS;
  const int64_t token_cnt = query_tokens_.count();
  block_max_scan_params_.set_allocator(&myself_allocator_);
  if (0 == token_cnt) {
    // do nothing
  } else if (OB_FAIL(block_max_iter_param_.init(*ir_ctdef_, myself_allocator_))) {
  } else if (OB_FAIL(block_max_scan_params_.init(token_cnt))) {
  } else if (OB_FAIL(block_max_scan_params_.prepare_allocate(token_cnt))) {
  } else if (OB_FAIL(block_iters_.init(token_cnt))) {
  } else if (OB_FAIL(block_iters_.prepare_allocate(token_cnt))) {
  } else {
    ObTableScanParam *scan_params = nullptr;
    if (OB_ISNULL(scan_params = static_cast<ObTableScanParam *>(myself_allocator_.alloc(sizeof(ObTableScanParam) * token_cnt)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < token_cnt; ++i) {
      block_max_scan_params_[i] = new (&scan_params[i]) ObTableScanParam();
      if (OB_ISNULL(block_iters_[i] = OB_NEWx(storage::ObBlockMaxScoreIterator, &myself_allocator_))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_FAIL(init_das_iter_scan_param(
          inv_idx_tablet_id_,
          ir_ctdef_->get_block_max_scan_ctdef(),
          ir_rtdef_->get_block_max_scan_rtdef(),
          tx_desc_, snapshot_, mem_context_->get_arena_allocator(),
          *block_max_scan_params_[i]))) {
      }
    }
  }
  return ret;
}

int TextRetrievalScan::init_doc_length_est_param()
{
  int ret = OB_SUCCESS;
  const ObTextAvgDocLenEstSpec &doc_len_est_spec = ir_ctdef_->avg_doc_len_est_spec_;
  doc_length_est_stat_cols_.set_allocator(&myself_allocator_);
  if (!ir_ctdef_->need_avg_doc_len_est() || !doc_len_est_spec.can_est_by_sum_skip_index_) {
    // skip
  } else if (OB_UNLIKELY(!doc_len_est_spec.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(doc_length_est_stat_cols_.init(doc_len_est_spec.col_types_.count()))) {
  } else if (OB_FAIL(doc_length_est_stat_cols_.push_back(
      ObSkipIndexColMeta(doc_len_est_spec.col_store_idxes_.at(0), doc_len_est_spec.col_types_.at(0))))) {
  } else if (OB_FAIL(doc_length_est_param_.init(
      doc_length_est_stat_cols_,
      doc_len_est_spec.scan_col_proj_,
      *inv_scan_params_[0], // TODO: use independent param with whole scan range
      true,
      true,
      true))) {
  }
  return ret;
}

int TextRetrievalScan::init_das_iter_scan_param(const ObTabletID &tablet_id,
                                               const ObDASScanCtDef *ctdef,
                                               ObDASScanRtDef *rtdef,
                                               transaction::ObTxDesc *tx_desc,
                                               transaction::ObTxReadSnapshot *snapshot,
                                               common::ObArenaAllocator &allocator,
                                               ObTableScanParam &scan_param)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(ctdef) || OB_ISNULL(rtdef)) {
    ret = OB_INVALID_ARGUMENT;
  } else {


    scan_param.key_ranges_.set_attr(ObMemAttr("ScanParamKR"));
    scan_param.tx_lock_timeout_ = rtdef->tx_lock_timeout_;
    scan_param.index_id_ = ctdef->ref_table_id_;
    scan_param.is_get_ = false; // scan
    scan_param.is_for_foreign_check_ = false;
    scan_param.timeout_ = rtdef->timeout_ts_;
    scan_param.scan_flag_ = rtdef->scan_flag_;
    scan_param.reserved_cell_count_ = ctdef->access_column_ids_.count();
    scan_param.allocator_ = &rtdef->stmt_allocator_;
    scan_param.scan_allocator_ = &allocator;
    scan_param.sql_mode_ = rtdef->sql_mode_;
    scan_param.frozen_version_ = rtdef->frozen_version_;
    scan_param.output_exprs_ = &(ctdef->pd_expr_spec_.access_exprs_);
    scan_param.calc_exprs_ = &(ctdef->pd_expr_spec_.calc_exprs_);
    scan_param.aggregate_exprs_ = &(ctdef->pd_expr_spec_.pd_storage_aggregate_output_);
    scan_param.table_param_ = &(ctdef->table_param_);
    scan_param.op_ = rtdef->p_pd_expr_op_;
    scan_param.row2exprs_projector_ = rtdef->p_row2exprs_projector_;
    scan_param.schema_version_ = ctdef->schema_version_;
    scan_param.runtime_schema_version_ = rtdef->runtime_schema_version_;
    scan_param.limit_param_ = rtdef->limit_param_;
    scan_param.need_scn_ = rtdef->need_scn_;
    scan_param.pd_storage_flag_ = ctdef->pd_expr_spec_.pd_storage_flag_.pd_flag_;
    scan_param.fb_snapshot_ = rtdef->fb_snapshot_;
    scan_param.tablet_id_ = tablet_id;
    if (!ctdef->pd_expr_spec_.pushdown_filters_.empty()) {
      scan_param.op_filters_ = &ctdef->pd_expr_spec_.pushdown_filters_;
    }
    scan_param.pd_storage_filters_ = rtdef->p_pd_expr_op_->pd_storage_filters_;
    if (OB_NOT_NULL(tx_desc)) {
      scan_param.tx_id_ = tx_desc->get_tx_id();
    } else {
      scan_param.tx_id_.reset();
    }

    if (OB_NOT_NULL(snapshot)) {
      if (OB_FAIL(scan_param.snapshot_.assign(*snapshot))) {
      }
    } else {
      ret = OB_ERR_UNEXPECTED;
      LOG_ERROR("null snapshot", K(ret), KP(snapshot));
    }

    if (FAILEDx(scan_param.column_ids_.assign(ctdef->access_column_ids_))) {
    }
  }
  return ret;
}

namespace
{
int rank_status(const fulltext::RankStatus &status)
{
  switch (status.code) {
    case fulltext::RankCode::Ok: return OB_SUCCESS;
    case fulltext::RankCode::Invalid: return OB_ERR_UNEXPECTED;
    case fulltext::RankCode::NoMemory: return OB_ALLOCATE_MEMORY_FAILED;
    case fulltext::RankCode::Source: return status.source_error;
  }
  return OB_ERR_UNEXPECTED;
}

uint64_t decode_numeric_id(const fulltext::DocKey &key)
{
  uint64_t id = 0;
  for (size_t i = 0; i < sizeof(id); ++i) {
    id = (id << 8) | key.bytes[8 + i];
  }
  return id;
}

} // namespace

int TextRetrievalScan::init_ranking()
{
  int ret = OB_SUCCESS;
  const auto &limit = ir_rtdef_->get_inv_idx_scan_rtdef()->limit_param_;
  fulltext::RankOptions options;
  options.mode = topk_mode_ ? fulltext::RankMode::TopK
      : (taat_mode_ ? fulltext::RankMode::Accumulate : fulltext::RankMode::Ordered);
  options.scored = ir_ctdef_->need_proj_relevance_score() || topk_mode_;
  options.lookup = function_lookup_mode_;
  options.top_k = topk_limit_;
  options.field_boost = 1.0;
  options.minimum_match = OB_MAX(1, ir_rtdef_->minimum_should_match_);
  options.offset = !topk_mode_ && !function_lookup_mode_ ? OB_MAX(0, limit.offset_) : 0;
  options.has_limit = !topk_mode_ && !function_lookup_mode_ && limit.is_valid();
  options.limit = options.has_limit ? limit.limit_ : 0;

  if (OB_NOT_NULL(ir_ctdef_->field_boost_expr_)) {
    ObDatum *boost = nullptr;
    if (OB_FAIL(ir_ctdef_->field_boost_expr_->eval(*ir_rtdef_->eval_ctx_, boost))) {
    } else if (OB_ISNULL(boost) || boost->is_null()) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "null field boost is");
    } else if (boost->get_double() <= 0.0) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "field boost < 0 is");
    } else {
      options.field_boost = boost->get_double();
    }
  }

  if (OB_SUCC(ret)) {
    rust::Vec<double> boosts;
    for (int64_t i = 0; i < query_tokens_.count(); ++i) {
      boosts.push_back(dim_weights_.empty() ? 1.0 : dim_weights_.at(i));
    }
    fulltext::RankStatus status;
    auto ranker = fulltext::new_ranking(options,
        rust::Slice<const double>(boosts.data(), boosts.size()),
        rust::Slice<const fulltext::BooleanNode>(boolean_program_.data(), boolean_program_.size()),
        rust::Slice<const fulltext::DocKey>(lookup_keys_.data(), lookup_keys_.size()), status);
    if (OB_FAIL(rank_status(status))) {
    } else {
      ranking_.emplace(std::move(ranker));
    }
  }
  return ret;
}

int TextRetrievalScan::encode_doc_key(const ObDatum &datum, fulltext::DocKey &id) const
{
  int ret = OB_SUCCESS;
  const ObDatumMeta &meta = ir_ctdef_->inv_scan_domain_id_col_->datum_meta_;
  if (datum.is_null()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (meta.type_ == ObUInt64Type) {
    uint64_t number = datum.get_uint();
    id.bytes.fill(0);
    for (size_t i = 0; i < sizeof(number); ++i) {
      id.bytes[id.bytes.size() - i - 1] = static_cast<uint8_t>(number);
      number >>= 8;
    }
  } else if (meta.type_ != ObVarcharType || meta.cs_type_ != CS_TYPE_BINARY
      || datum.len_ != id.bytes.size()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    MEMCPY(id.bytes.data(), datum.ptr_, id.bytes.size());
  }
  return ret;
}

int TextRetrievalScan::get_query_max_score(double &score)
{
  int ret = OB_SUCCESS;
  if (!ranking_) {
    ret = OB_NOT_INIT;
  } else {
    fulltext::PostingSource source(*this);
    ret = rank_status((*ranking_)->max_query_score(source, score));
  }
  return ret;
}

int TextRetrievalScan::set_children_iter_rangekey()
{
  int ret = OB_SUCCESS;
  check_rangekey_inited_ = true;
  if (OB_UNLIKELY(function_lookup_mode_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(0 == query_tokens_.count())) {
    // do nothing
  } else if (OB_UNLIKELY(inv_scan_params_.empty()
      || (ir_ctdef_->need_inv_idx_agg() && inv_agg_params_.empty()))) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const ExprFixedArray *exprs = &(ir_ctdef_->get_inv_idx_scan_ctdef()->pd_expr_spec_.access_exprs_);
    int64 group_id = 0;
    for (int64_t i = 0; i < exprs->count(); ++i) {
      if (T_PSEUDO_GROUP_ID == exprs->at(i)->type_) {
        group_id = exprs->at(i)->locate_expr_datum(*eval_ctx_).get_int();
      }
    }
    int64_t group_idx = ObNewRange::get_group_idx(group_id);
    ObNewRange inv_idx_scan_range;
    const int64_t dim_iter_cnt = taat_mode_ ? 1 : query_tokens_.count();
    for (int64_t i = 0; OB_SUCC(ret) && i < dim_iter_cnt; ++i) {
      if (OB_FAIL(ir_ctdef_->build_inv_idx_token_range(
          mem_context_->get_arena_allocator(), query_tokens_[i], inv_idx_scan_range))) {
      } else if (ir_ctdef_->need_inv_idx_agg()
          && OB_FAIL(inv_agg_params_[i]->key_ranges_.push_back(inv_idx_scan_range))) {
      } else if (FALSE_IT(inv_idx_scan_range.group_idx_ = group_idx)) {
      } else if (OB_FAIL(inv_scan_params_[i]->key_ranges_.push_back(inv_idx_scan_range))) {
      } else if (topk_mode_ && ir_ctdef_->need_block_max_scan()
          && OB_FAIL(block_max_scan_params_[i]->key_ranges_.push_back(inv_idx_scan_range))) {
      }
    }
  }
  return ret;
}

int TextRetrievalScan::set_children_iter_rangekey(
    const ObIArray<std::pair<ObDocIdExt, int>> &ranges, const int64_t count)
{
  int ret = OB_SUCCESS;
  if (!function_lookup_mode_ || count < 0 || count > ranges.count()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!lookup_ranges_.empty()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (inv_scan_params_.empty() && !query_tokens_.empty() && OB_FAIL(init_das_iter_scan_params())) {
  } else {
    const auto *exprs = &ir_ctdef_->get_inv_idx_scan_ctdef()->pd_expr_spec_.access_exprs_;
    int64_t group_id = 0;
    for (int64_t i = 0; i < exprs->count(); ++i) {
      if (T_PSEUDO_GROUP_ID == exprs->at(i)->type_) {
        group_id = exprs->at(i)->locate_expr_datum(*eval_ctx_).get_int();
      }
    }
    const int64_t group_idx = ObNewRange::get_group_idx(group_id);
    lookup_keys_ = rust::Vec<fulltext::DocKey>();
    lookup_keys_.reserve(count);
    for (int64_t i = 0; i < count; ++i) {
      lookup_keys_.push_back({});
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < count; ++i) {
      const auto &range = ranges.at(i);
      if (range.second < 0 || range.second >= count) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(encode_doc_key(range.first.get_datum(), lookup_keys_[range.second]))) {
      } else if (i == 0 || range.first != ranges.at(i - 1).first) {
        ret = lookup_ranges_.push_back(range.first);
      }
    }

    for (int64_t i = 0; OB_SUCC(ret) && i < inv_scan_params_.count(); ++i) {
      auto &arena = mem_context_->get_arena_allocator();
      auto &scan = *inv_scan_params_[i];
      for (int64_t j = 0; OB_SUCC(ret) && j < lookup_ranges_.count(); ++j) {
        ObNewRange range;
        if (OB_FAIL(ir_ctdef_->build_inv_idx_doc_range(arena, query_tokens_[i], lookup_ranges_.at(j), range))) {
        } else {
          range.group_idx_ = group_idx;
          ret = scan.key_ranges_.push_back(range);
        }
      }
      if (OB_SUCC(ret) && ir_ctdef_->need_inv_idx_agg()) {
        ObNewRange range;
        if (OB_FAIL(ir_ctdef_->build_inv_idx_token_range(arena, query_tokens_[i], range))) {
        } else {
          ret = inv_agg_params_[i]->key_ranges_.push_back(range);
        }
      }
    }
    if (OB_SUCC(ret)) {
      check_rangekey_inited_ = true;
    }
  }
  return ret;
}

int TextRetrievalScan::do_table_scan()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (!function_lookup_mode_ && OB_FAIL(init_das_iter_scan_params())) {
  } else if (topk_mode_ && ir_ctdef_->need_block_max_scan() && OB_FAIL(init_block_max_iter_param())) {
  } else if (!function_lookup_mode_ && OB_FAIL(set_children_iter_rangekey())) {
  } else if (OB_UNLIKELY(!check_rangekey_inited_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!query_tokens_.empty() && OB_FAIL(init_doc_length_est_param())) {
  } else if (OB_FAIL(init_ranking())) {
  } else {
    // Snapshot/scan setup belongs to DAS. Rust requests posting batches on demand.
    for (int64_t i = 0; OB_SUCC(ret) && i < children_cnt_; ++i) {
      ret = children_[i]->do_table_scan();
    }
  }
  return ret;
}

int TextRetrievalScan::reuse_das_iter_scan_param(const ObTabletID &tablet_id,
                                                ObTableScanParam &scan_param)
{
  int ret = OB_SUCCESS;
  const ObTabletID &old_tablet_id = scan_param.tablet_id_;
  scan_param.need_switch_param_ = scan_param.need_switch_param_
      || (old_tablet_id.is_valid() && old_tablet_id != tablet_id);
  if (!scan_param.key_ranges_.empty()) {
    scan_param.key_ranges_.reuse();
  }
  scan_param.tablet_id_ = tablet_id;
  return ret;
}

int TextRetrievalScan::inner_reuse()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (query_tokens_.count() > 0) {
    reset_blocks();
    if (OB_NOT_NULL(total_doc_cnt_scan_param_)) {
      if (OB_FAIL(reuse_das_iter_scan_param(total_doc_cnt_tablet_id_, *total_doc_cnt_scan_param_))) {
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < inv_scan_params_.count(); ++i) {
      if (OB_FAIL(reuse_das_iter_scan_param(inv_idx_tablet_id_, *inv_scan_params_[i]))) {
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < inv_agg_params_.count(); ++i) {
      if (OB_FAIL(reuse_das_iter_scan_param(inv_idx_tablet_id_, *inv_agg_params_[i]))) {
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < block_max_scan_params_.count(); ++i) {
      if (OB_FAIL(reuse_das_iter_scan_param(inv_idx_tablet_id_, *block_max_scan_params_[i]))) {
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < children_cnt_; ++i) {
      if (OB_FAIL(children_[i]->reuse())) {
      }
    }
  }

  if (OB_SUCC(ret)) {
    ranking_.reset();
    lookup_ranges_.reuse();
    estimator_.reuse(inv_idx_tablet_switched_);
    inv_idx_tablet_switched_ = false;
  }

  if (OB_NOT_NULL(mem_context_)) {
    mem_context_->reset_remain_one_page();
  }
  check_rangekey_inited_ = false;
  return ret;
}

int TextRetrievalScan::rescan()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (!function_lookup_mode_ && OB_FAIL(set_children_iter_rangekey())) {
  } else if (OB_UNLIKELY(!check_rangekey_inited_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(init_ranking())) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < children_cnt_; ++i) {
      ret = children_[i]->rescan();
    }
  }
  return ret;
}

void TextRetrievalScan::reset_blocks()
{
  for (int64_t i = 0; i < block_iters_.count(); ++i) {
    if (nullptr != block_iters_[i]) {
      block_iters_[i]->reset();
    }
  }
}

int TextRetrievalScan::inner_release()
{
  int ret = OB_SUCCESS;
  ranking_.reset();
  lookup_keys_ = rust::Vec<fulltext::DocKey>();
  boolean_program_ = rust::Vec<fulltext::BooleanNode>();
  lookup_ranges_.reset();
  estimator_.reset();
  for (int64_t i = 0; i < block_iters_.count(); ++i) {
    if (nullptr != block_iters_[i]) {
      block_iters_[i]->~ObBlockMaxScoreIterator();
    }
  }
  block_iters_.reset();
  seek_keys_ = nullptr;
  block_max_iter_param_.reset();
  doc_length_est_param_.reset();
  doc_length_est_stat_cols_.reset();
  if (OB_NOT_NULL(total_doc_cnt_scan_param_)) {
    total_doc_cnt_scan_param_->destroy_schema_guard();
    total_doc_cnt_scan_param_->snapshot_.reset();
    total_doc_cnt_scan_param_->destroy();
    total_doc_cnt_scan_param_ = nullptr;
  }

  for (int64_t i = 0; i < inv_scan_params_.count(); ++i) {
    if (OB_NOT_NULL(inv_scan_params_[i])) {
      inv_scan_params_[i]->destroy_schema_guard();
      inv_scan_params_[i]->snapshot_.reset();
      inv_scan_params_[i]->destroy();
    }
  }
  inv_scan_params_.reset();

  for (int64_t i = 0; i < inv_agg_params_.count(); ++i) {
    if (OB_NOT_NULL(inv_agg_params_[i])) {
      inv_agg_params_[i]->destroy_schema_guard();
      inv_agg_params_[i]->snapshot_.reset();
      inv_agg_params_[i]->destroy();
    }
  }
  inv_agg_params_.reset();

  for (int64_t i = 0; i < block_max_scan_params_.count(); ++i) {
    if (OB_NOT_NULL(block_max_scan_params_[i])) {
      block_max_scan_params_[i]->destroy_schema_guard();
      block_max_scan_params_[i]->snapshot_.reset();
      block_max_scan_params_[i]->destroy();
    }
  }
  block_max_scan_params_.reset();


  if (nullptr != mem_context_) {
    mem_context_->reset_remain_one_page();
    DESTROY_CONTEXT(mem_context_);
    mem_context_ = nullptr;
  }
  query_tokens_.reset();
  dim_weights_.reset();
  myself_allocator_.reset();
  ir_ctdef_ = nullptr;
  ir_rtdef_ = nullptr;
  tx_desc_ = nullptr;
  snapshot_ = nullptr;
  topk_limit_ = 0;
  inv_idx_tablet_switched_ = false;
  is_inited_ = false;
  return ret;
}

int TextRetrievalScan::inner_get_next_row()
{
  int64_t count = 0;
  return inner_get_next_rows(count, 1);
}

int TextRetrievalScan::inner_get_next_rows(int64_t &count, int64_t capacity)
{
  int ret = OB_SUCCESS;
  count = 0;
  if (IS_NOT_INIT || !ranking_) {
    ret = OB_NOT_INIT;
  } else if (capacity > 0) {
    fulltext::PostingSource source(*this);
    size_t size = 0;
    auto rows = rust::Slice<fulltext::Hit>(hits_, OB_MIN(capacity, max_batch_size_));
    if (OB_FAIL(rank_status((*ranking_)->pull_ranking(source, rows, size)))) {
    } else if (size == 0) {
      ret = OB_ITER_END;
    } else {
      const ObExpr &id = *ir_ctdef_->inv_scan_domain_id_col_;
      ObExpr *relevance = ir_ctdef_->relevance_proj_col_;
      ObEvalCtx::BatchInfoScopeGuard guard(*eval_ctx_);
      for (size_t i = 0; i < size; ++i) {
        guard.set_batch_idx(i);
        ObDatum &output = id.locate_datum_for_write(*eval_ctx_);
        if (id.datum_meta_.type_ == ObUInt64Type) {
          output.set_uint(decode_numeric_id(hits_[i].id));
        } else {
          const auto &bytes = hits_[i].id.bytes;
          output.set_string(reinterpret_cast<const char *>(bytes.data()), bytes.size());
        }
        if (eval_ctx_->is_vectorized()) {
          id.get_evaluated_flags(*eval_ctx_).set(i);
        }
        if (nullptr != relevance) {
          relevance->locate_datum_for_write(*eval_ctx_).set_double(hits_[i].score);
          if (eval_ctx_->is_vectorized()) {
            relevance->get_evaluated_flags(*eval_ctx_).set(i);
          }
        }
      }
      id.set_evaluated_projected(*eval_ctx_);
      if (nullptr != relevance) {
        relevance->set_evaluated_projected(*eval_ctx_);
      }
      count = size;
    }
  }
  return ret;
}

int TextRetrievalScan::corpus_stats(fulltext::Corpus &out)
{
  int ret = OB_SUCCESS;
  if (!estimator_initialized_) {
    ObBM25ParamEstCtx ctx;
    ctx.total_doc_cnt_expr_ = ir_ctdef_->get_doc_agg_ctdef()->pd_expr_spec_.pd_storage_aggregate_output_.at(0);
    ctx.estimated_total_doc_cnt_ = ir_ctdef_->estimated_total_doc_cnt_;
    ctx.need_est_avg_doc_token_cnt_ = ir_ctdef_->need_avg_doc_len_est();
    ctx.can_est_by_sum_skip_index_ = ir_ctdef_->avg_doc_len_est_spec_.can_est_by_sum_skip_index_;
    ctx.doc_length_est_param_ = &doc_length_est_param_;
    if (!ir_ctdef_->need_estimate_total_doc_cnt()) {
      ctx.total_doc_cnt_iter_ = static_cast<ObDASScanIter *>(children_[children_cnt_ - 1]);
    }
    if (OB_FAIL(estimator_.init(ctx))) {
    } else {
      estimator_initialized_ = true;
    }
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(estimator_.do_estimation(*eval_ctx_))) {
  } else {
    out.count = estimator_.get_total_doc_cnt();
    out.count_exact = !ir_ctdef_->need_estimate_total_doc_cnt();
    out.average_length = estimator_.get_avg_doc_token_cnt();
    out.average_estimated =
        ir_ctdef_->need_avg_doc_len_est() && ir_ctdef_->avg_doc_len_est_spec_.can_est_by_sum_skip_index_;
  }
  return ret;
}

int TextRetrievalScan::document_frequency(size_t term, fulltext::Count &out)
{
  int ret = OB_SUCCESS;
  const int64_t dim = taat_mode_ ? 0 : term;
  if (term >= query_tokens_.count() || dim >= inv_agg_params_.count()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    // Preserve the existing logical row-count estimator for term frequency.
    // Its storage metadata view may differ from the posting read snapshot.
    auto &source = *inv_agg_params_[dim];
    ObArenaAllocator arena;
    ObNewRange range;
    const ObNewRange *estimate_range = &source.key_ranges_.at(0);
    if (taat_mode_ && term != 0) {
      if (OB_FAIL(ir_ctdef_->build_inv_idx_token_range(arena, query_tokens_[term], range))) {
      } else {
        estimate_range = &range;
      }
    }
    ObSimpleBatch batch;
    batch.type_ = ObSimpleBatch::T_SCAN;
    batch.range_ = estimate_range;
    ObTableScanParam estimate;
    estimate.index_id_ = source.index_id_;
    estimate.scan_flag_ = source.scan_flag_;
    estimate.tablet_id_ = source.tablet_id_;
    estimate.tx_id_ = source.tx_id_;
    estimate.schema_version_ = source.schema_version_;
    estimate.frozen_version_ = GET_BATCH_ROWS_READ_SNAPSHOT_VERSION;
    ObTableScanRange scan_range;
    int64_t logical_rows = 0;
    int64_t physical_rows = 0;
    ObSEArray<ObEstRowCountRecord, 1> records;
    auto *access = share::server_service<ObAccessService>();
    if (OB_FAIL(ret)) {
    } else if (OB_ISNULL(access)) {
      ret = OB_NOT_INIT;
    } else if (OB_FAIL(scan_range.init(source, batch, arena))) {
    } else if (OB_FAIL(access->estimate_row_count(estimate, scan_range,
        THIS_WORKER.get_timeout_remain(), records, logical_rows, physical_rows))) {
    } else {
      out.value = OB_MAX(0, logical_rows);
      out.exact = false;
    }
  }
  return ret;
}

int TextRetrievalScan::set_posting_range(
    const int64_t term, const fulltext::DocKey *after, ObTableScanParam &param)
{
  int ret = OB_SUCCESS;
  auto retarget = [&](ObObj &token) {
    const ObObjMeta meta = token.meta_;
    token.set_string(ObVarcharType, query_tokens_[term]);
    token.set_meta_type(meta);
  };
  if (function_lookup_mode_) {
    // Lookup batches already contain a bounded sorted set of requested keys.
    // Rust consumes one range window for the entire batch.
    if (nullptr != after) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      for (int64_t i = 0; i < param.key_ranges_.count(); ++i) {
        retarget(param.key_ranges_.at(i).start_key_.get_obj_ptr()[0]);
      }
    }
  } else if (param.key_ranges_.count() != 1) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObNewRange &range = param.key_ranges_.at(0);
    ObObj *lower = range.start_key_.get_obj_ptr();
    ObObj *upper = range.end_key_.get_obj_ptr();
    retarget(lower[0]);
    retarget(upper[0]);
    if (nullptr == after) {
      lower[1].set_min_value();
      range.border_flag_.set_inclusive_start();
    } else {
      const auto &meta = ir_ctdef_->inv_scan_domain_id_col_->obj_meta_;
      if (meta.get_type() == ObUInt64Type) {
        lower[1].set_uint64(decode_numeric_id(*after));
      } else {
        lower[1].set_string(ObVarcharType,
            ObString(after->bytes.size(), reinterpret_cast<const char *>(after->bytes.data())));
      }
      lower[1].set_meta_type(meta);
      range.border_flag_.unset_inclusive_start();
    }
  }
  return ret;
}

int TextRetrievalScan::prepare_postings(
    int64_t term, fulltext::ScanStart start, const fulltext::DocKey &after)
{
  const int64_t dim = taat_mode_ ? 0 : term;
  auto &scan = *static_cast<ObDASScanIter *>(children_[dim]);
  auto &param = *inv_scan_params_[dim];
  int ret = OB_SUCCESS;
  if (start == fulltext::ScanStart::Continue) {
    return ret;
  }

  const bool have_target = start == fulltext::ScanStart::RestartAfter || start == fulltext::ScanStart::After;
  const bool advance = start == fulltext::ScanStart::After;
  if (!advance && OB_FAIL(scan.reuse_result_for_rescan())) {
  } else {
    seek_keys_[dim] = after;
    if (OB_FAIL(set_posting_range(term, have_target ? &seek_keys_[dim] : nullptr, param))) {
    } else if (advance) {
      ret = scan.advance_scan();
    } else {
      ret = scan.rescan();
    }
  }
  return ret;
}

int TextRetrievalScan::read_postings(
    size_t term, fulltext::ScanStart start, const fulltext::DocKey &after,
    rust::Slice<fulltext::Posting> out, fulltext::ReadResult &result)
{
  int ret = OB_SUCCESS;
  const int64_t dim = taat_mode_ ? 0 : term;
  result.count = 0;
  result.end = false;
  if (term >= query_tokens_.count() || dim >= inv_scan_params_.count() || out.empty()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(prepare_postings(term, start, after))) {
  } else {
    ObDASIter &scan = *children_[dim];
    auto &ctx = *eval_ctx_;
    const ObExpr &id = *ir_ctdef_->inv_scan_domain_id_col_;
    const bool scored = ir_ctdef_->need_proj_relevance_score() || topk_mode_;
    auto copy_posting = [&](int64_t row, fulltext::Posting &posting) -> int {
      int ret = OB_SUCCESS;
      if (OB_FAIL(encode_doc_key(id.locate_expr_datum(ctx, row), posting.id))) {
      } else if (scored) {
        const auto &frequency = token_frequency_->locate_expr_datum(ctx, row);
        const auto &length = ir_ctdef_->inv_scan_doc_length_col_->locate_expr_datum(ctx, row);
        if (frequency.is_null() || length.is_null()) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          posting.frequency = frequency.get_uint();
          posting.length = length.get_uint();
        }
      } else {
        posting.frequency = 0;
        posting.length = 0;
      }
      return ret;
    };
    if (ctx.is_vectorized()) {
      const int64_t capacity = OB_MIN(out.size(), ctx.max_batch_size_);
      int64_t count = 0;
      ret = scan.get_next_rows(count, capacity);
      if (OB_ITER_END == ret) {
        result.end = true;
        ret = OB_SUCCESS;
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < count; ++i) {
        ret = copy_posting(i, out[i]);
      }
      result.count = count;
      result.end = result.end || count == 0;
    } else {
      while (OB_SUCC(ret) && result.count < out.size()) {
        if (OB_FAIL(scan.get_next_row())) {
        } else if (OB_FAIL(copy_posting(0, out[result.count]))) {
        } else {
          ++result.count;
        }
      }
    }
  }
  if (OB_ITER_END == ret) {
    ret = OB_SUCCESS;
    result.end = true;
  }
  return ret;
}

int TextRetrievalScan::read_block(
    size_t term, const fulltext::DocKey &id, fulltext::Block &out)
{
  int ret = OB_SUCCESS;
  out.available = false;
  if (!ir_ctdef_->need_block_max_scan()) {
    // Absence of a proven upper bound falls back to scoring the postings.
  } else if (term >= block_iters_.count()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    auto &blocks = *block_iters_[term];
    ObDatum datum;
    uint64_t numeric_id = decode_numeric_id(id);
    if (ir_ctdef_->inv_scan_domain_id_col_->datum_meta_.type_ == ObUInt64Type) {
      datum.set_string(reinterpret_cast<const char *>(&numeric_id), sizeof(numeric_id));
    } else {
      datum.set_string(reinterpret_cast<const char *>(id.bytes.data()), id.bytes.size());
    }
    const ObMaxScoreTuple *tuple = nullptr;
    if (!blocks.is_inited() && OB_FAIL(blocks.init_text_stats(block_max_iter_param_, *block_max_scan_params_[term]))) {
    } else if (OB_FAIL(blocks.advance_to(datum, true))) {
    } else if (OB_FAIL(blocks.get_curr_max_score_tuple(tuple))) {
    } else if (OB_FAIL(encode_doc_key(*tuple->min_domain_id_, out.first))) {
    } else if (OB_FAIL(encode_doc_key(*tuple->max_domain_id_, out.last))) {
    } else {
      out.reference_frequency = tuple->reference_token_frequency_;
      out.reference_length = tuple->reference_document_length_;
      out.available = true;
    }
  }
  return OB_ITER_END == ret ? OB_SUCCESS : ret;
}

int TextRetrievalScan::filter_hits(rust::Slice<const fulltext::Hit> hits, rust::Slice<uint8_t> passed)
{
  int ret = OB_SUCCESS;
  ObExpr *filter = ir_ctdef_->match_filter_;
  ObExpr *relevance = ir_ctdef_->relevance_proj_col_;
  if (nullptr == filter || !eval_ctx_->is_vectorized()) {
    std::fill(passed.begin(), passed.end(), 1);
  } else if (nullptr == relevance || passed.size() != hits.size()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    // The existing pushed filter consumes the projected SQL score. Evaluate
    // candidates before applying the Rust limit or admitting them to top-k.
    ObEvalCtx::BatchInfoScopeGuard guard(*eval_ctx_);
    guard.set_batch_idx(0);
    for (size_t i = 0; OB_SUCC(ret) && i < hits.size(); ++i) {
      relevance->locate_datum_for_write(*eval_ctx_).set_double(hits[i].score);
      relevance->get_evaluated_flags(*eval_ctx_).set(0);
      relevance->set_evaluated_projected(*eval_ctx_);
      filter->clear_evaluated_flag(*eval_ctx_);
      ObDatum *value = nullptr;
      if (OB_FAIL(filter->eval(*eval_ctx_, value))) {
      } else {
        passed[i] = !value->is_null() && value->get_int() != 0;
      }
    }
  }
  return ret;
}

int TextRetrievalScan::init_topk_limit()
{
  int ret = OB_SUCCESS;
  topk_limit_ = 0;
  ObExpr *topk_limit_expr = ir_ctdef_->topk_limit_expr_;
  ObExpr *topk_offset_expr = ir_ctdef_->topk_offset_expr_;
  if (OB_UNLIKELY(!topk_mode_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    int64_t limit = 0;
    int64_t offset = 0;
    ObDatum *topk_limit_datum = nullptr;
    ObDatum *topk_offset_datum = nullptr;
    if (OB_FAIL(topk_limit_expr->eval(*ir_rtdef_->eval_ctx_, topk_limit_datum))) {
    } else if (nullptr != topk_offset_expr && OB_FAIL(topk_offset_expr->eval(*ir_rtdef_->eval_ctx_, topk_offset_datum))) {
    } else {
      limit = (topk_limit_datum->is_null() || topk_limit_datum->get_int() < 0) ? 0 : topk_limit_datum->get_int();
      if (nullptr != topk_offset_datum) {
        offset = (topk_offset_datum->is_null() || topk_offset_datum->get_int() < 0) ? 0 : topk_offset_datum->get_int();
      }
      const uint64_t requested = static_cast<uint64_t>(limit) + static_cast<uint64_t>(offset);
      const uint64_t capacity = std::min<uint64_t>(
          std::numeric_limits<int64_t>::max(), std::numeric_limits<size_t>::max());
      topk_limit_ = std::min(requested, capacity);
    }
  }
  return ret;
}

namespace
{

class TextRetrievalEngine final
    : public ObIDASTextRetrievalEngine
{
public:
  explicit TextRetrievalEngine(common::ObIAllocator &allocator)
    : allocator_(&allocator), iter_(nullptr)
  {}
  ~TextRetrievalEngine() override = default;

  int init(ObDASTRMergeIterParam &param) override
  {
    int ret = OB_SUCCESS;
    void *buffer = nullptr;
    if (OB_NOT_NULL(iter_)) {
      ret = OB_INIT_TWICE;
    } else if (OB_ISNULL(buffer = allocator_->alloc(
        sizeof(TextRetrievalScan)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      iter_ = new (buffer) TextRetrievalScan();
      if (OB_FAIL(iter_->init(param))) {
      }
    }
    return ret;
  }

  int bind_source_tree(
      ObDASIter **children,
      const uint32_t child_count) override
  {
    int ret = OB_SUCCESS;
    if (OB_ISNULL(iter_)
        || (0 == child_count && nullptr != children)
        || (child_count > 0 && nullptr == children)) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      iter_->get_children() = children;
      iter_->set_children_cnt(child_count);
    }
    return ret;
  }

  int set_related_tablet_ids(
      const ObDASFTSTabletID &related_tablet_ids) override
  {
    return OB_ISNULL(iter_)
        ? OB_NOT_INIT
        : iter_->set_related_tablet_ids(related_tablet_ids);
  }

  int do_table_scan() override
  {
    return OB_ISNULL(iter_) ? OB_NOT_INIT : iter_->do_table_scan();
  }

  int reuse() override
  {
    return OB_ISNULL(iter_) ? OB_NOT_INIT : iter_->reuse();
  }

  int rescan() override
  {
    return OB_ISNULL(iter_) ? OB_NOT_INIT : iter_->rescan();
  }

  int get_next_row() override
  {
    return OB_ISNULL(iter_) ? OB_NOT_INIT : iter_->get_next_row();
  }

  int get_next_rows(int64_t &count, const int64_t capacity) override
  {
    count = 0;
    return OB_ISNULL(iter_)
        ? OB_NOT_INIT : iter_->get_next_rows(count, capacity);
  }

  int set_lookup_keys(
      const common::ObIArray<std::pair<ObDocIdExt, int>> &virtual_rangekeys,
      const int64_t batch_size) override
  {
    return OB_ISNULL(iter_)
        ? OB_NOT_INIT
        : iter_->set_children_iter_rangekey(
            virtual_rangekeys, batch_size);
  }

  bool is_taat_mode() const override
  {
    return OB_NOT_NULL(iter_) && iter_->is_taat_mode();
  }

  int get_query_max_score(double &score) override
  {
    score = 0.0;
    return OB_ISNULL(iter_)
        ? OB_NOT_INIT : iter_->get_query_max_score(score);
  }

  void destroy() override
  {
    common::ObIAllocator *allocator = allocator_;
    if (OB_NOT_NULL(iter_)) {
      // The facade owns the DAS tree.  Release physical state while dynamic
      // dispatch still sees the scan type, but never recurse into
      // or destruct the borrowed children.
      iter_->set_children_cnt(0);
      iter_->get_children() = nullptr;
      const int ret = iter_->release();
      if (OB_SUCCESS != ret) {
      }
      allocator->free(iter_);
      iter_ = nullptr;
    }
    this->~TextRetrievalEngine();
    allocator->free(this);
  }

private:
  common::ObIAllocator *allocator_;
  TextRetrievalScan *iter_;
  DISALLOW_COPY_AND_ASSIGN(TextRetrievalEngine);
};

int create_text_retrieval_engine(
    common::ObIAllocator &allocator,
    ObIDASTextRetrievalEngine *&engine)
{
  int ret = OB_SUCCESS;
  void *buffer = nullptr;
  engine = nullptr;
  if (OB_ISNULL(buffer = allocator.alloc(
      sizeof(TextRetrievalEngine)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    engine = new (buffer) TextRetrievalEngine(allocator);
  }
  return ret;
}

struct TextRetrievalRegistration
{
  TextRetrievalRegistration()
    : ret_(install_text_retrieval_engine())
  {}

  int ret_;
};

// This object is force-retained by the final composition target.  If it is
// absent, the query dispatcher fails closed with OB_NOT_INIT.
TextRetrievalRegistration g_text_retrieval_registration;

} // namespace

int install_text_retrieval_engine()
{
  return install_das_text_retrieval_engine_factory(create_text_retrieval_engine);
}

} // namespace sql

namespace fulltext
{
int32_t PostingSource::corpus_stats(Corpus &out) { return iter_.corpus_stats(out); }
int32_t PostingSource::document_frequency(size_t term, Count &out)
{
  return iter_.document_frequency(term, out);
}
int32_t PostingSource::read_postings(size_t term, ScanStart start, DocKey after,
    rust::Slice<Posting> out, ReadResult &result)
{
  return iter_.read_postings(term, start, after, out, result);
}
int32_t PostingSource::read_block(size_t term, DocKey id, Block &out)
{
  return iter_.read_block(term, id, out);
}
int32_t PostingSource::filter_hits(rust::Slice<const Hit> hits, rust::Slice<uint8_t> passed)
{
  return iter_.filter_hits(hits, passed);
}
} // namespace fulltext
} // namespace oceanbase
