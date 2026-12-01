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
#include "query/das/ob_block_max_spec_access.h"
#include "ob_das_ir_define.h"

namespace oceanbase
{
namespace sql
{

namespace
{
constexpr int64_t INV_IDX_ROWKEY_COL_CNT = 2;
}

int ObDASIRScanCtDef::build_inv_idx_token_range(
    common::ObArenaAllocator &ctx_alloc,
    const common::ObString &query_token,
    common::ObNewRange &scan_range) const
{
  int ret = OB_SUCCESS;
  void *buf = nullptr;
  common::ObObj *obj_ptr = nullptr;
  constexpr int64_t obj_cnt = INV_IDX_ROWKEY_COL_CNT * 2;
  common::ObObj tmp_obj;
  tmp_obj.set_string(common::ObVarcharType, query_token);
  // We need to ensure collation type / level between query text and token column is compatible
  tmp_obj.set_meta_type(search_text_->obj_meta_);

  if (OB_ISNULL(buf = ctx_alloc.alloc(sizeof(common::ObObj) * obj_cnt))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_ISNULL(obj_ptr = new (buf) common::ObObj[obj_cnt])) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ob_write_obj(ctx_alloc, tmp_obj, obj_ptr[0]))) {
  } else if (OB_FAIL(ob_write_obj(ctx_alloc, tmp_obj, obj_ptr[2]))) {
  } else {
    obj_ptr[1].set_min_value();
    obj_ptr[3].set_max_value();
    common::ObRowkey start_key(obj_ptr, INV_IDX_ROWKEY_COL_CNT);
    common::ObRowkey end_key(&obj_ptr[2], INV_IDX_ROWKEY_COL_CNT);
    common::ObTableID inv_table_id = get_inv_idx_scan_ctdef()->ref_table_id_;
    scan_range.table_id_ = inv_table_id;
    scan_range.start_key_.assign(obj_ptr, INV_IDX_ROWKEY_COL_CNT);
    scan_range.end_key_.assign(&obj_ptr[2], INV_IDX_ROWKEY_COL_CNT);
    scan_range.border_flag_.set_inclusive_start();
    scan_range.border_flag_.set_inclusive_end();
  }
  return ret;
}

int ObDASIRScanCtDef::build_inv_idx_doc_range(
    common::ObArenaAllocator &ctx_alloc,
    const common::ObString &query_token,
    const ObDocIdExt &doc_id,
    common::ObNewRange &scan_range) const
{
  int ret = OB_SUCCESS;
  void *buf = nullptr;
  common::ObObj *obj_ptr = nullptr;
  constexpr int64_t obj_cnt = INV_IDX_ROWKEY_COL_CNT;
  common::ObObj tmp_obj;
  tmp_obj.set_string(common::ObVarcharType, query_token);
  // We need to ensure collation type / level between query text and token column is compatible
  tmp_obj.set_meta_type(search_text_->obj_meta_);

  if (OB_ISNULL(buf = ctx_alloc.alloc(sizeof(common::ObObj) * obj_cnt))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_ISNULL(obj_ptr = new (buf) common::ObObj[obj_cnt])) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ob_write_obj(ctx_alloc, tmp_obj, obj_ptr[0]))) {
  } else if (OB_FAIL(doc_id.get_datum().to_obj(obj_ptr[1], inv_scan_domain_id_col_->obj_meta_))) {
  } else {
    common::ObRowkey row_key(obj_ptr, obj_cnt);
    common::ObTableID inv_table_id = get_inv_idx_scan_ctdef()->ref_table_id_;
    if (OB_FAIL(scan_range.build_range(inv_table_id, row_key))) {
    }
  }
  return ret;
}

ObTextBlockMaxSpec::ObTextBlockMaxSpec(common::ObIAllocator &alloc)
  : col_types_(alloc),
    col_store_idxes_(alloc),
    scan_col_proj_(alloc),
    min_id_idx_(-1),
    max_id_idx_(-1),
    token_freq_idx_(-1),
    doc_length_idx_(-1) {}

OB_SERIALIZE_MEMBER(ObTextBlockMaxSpec,
    col_types_,
    col_store_idxes_,
    scan_col_proj_,
    min_id_idx_,
    max_id_idx_,
    token_freq_idx_,
    doc_length_idx_);

bool ObTextBlockMaxSpec::is_valid() const
{
  return 4 == col_types_.count()
      && 4 == col_store_idxes_.count()
      && 4 == scan_col_proj_.count()
      && 0 == min_id_idx_
      && 1 == max_id_idx_
      && 2 == token_freq_idx_
      && 3 == doc_length_idx_;
}

ObTextAvgDocLenEstSpec::ObTextAvgDocLenEstSpec(common::ObIAllocator &alloc)
  : col_types_(alloc),
    col_store_idxes_(alloc),
    scan_col_proj_(alloc),
    can_est_by_sum_skip_index_(false) {}

bool ObTextAvgDocLenEstSpec::is_valid() const
{
  const bool col_valid = 1 == col_types_.count()
      && 1 == col_store_idxes_.count()
      && 1 == scan_col_proj_.count();
  return col_valid || !can_est_by_sum_skip_index_;
}

OB_SERIALIZE_MEMBER(ObTextAvgDocLenEstSpec,
    col_types_,
    col_store_idxes_,
    scan_col_proj_,
    can_est_by_sum_skip_index_);

ObDASIRScanCtDef::~ObDASIRScanCtDef()
{
  parser_config_.reset(*result_output_.get_allocator());
}

OB_DEF_SERIALIZE(ObDASIRScanCtDef)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObDASAttachCtDef::serialize(buf, buf_len, pos))) {
  }
  LST_DO_CODE(OB_UNIS_ENCODE,
    flags_,
    search_text_,
    inv_scan_domain_id_col_, // FARM COMPAT WHITELIST
    inv_scan_doc_length_col_,
    match_filter_,
    relevance_expr_,
    relevance_proj_col_,
    estimated_total_doc_cnt_,
    mode_flag_,
    topk_limit_expr_,
    topk_offset_expr_,
    token_col_,
    field_boost_expr_);
  if (OB_SUCC(ret) && has_block_max_scan_) {
    OB_UNIS_ENCODE(block_max_spec_);
  }
  if (OB_SUCC(ret) && has_avg_doc_len_est_) {
    OB_UNIS_ENCODE(avg_doc_len_est_spec_);
  }
  LST_DO_CODE(OB_UNIS_ENCODE,
    avg_doc_token_cnt_expr_, parser_config_.name_, parser_config_.properties_);
  return ret;
}

OB_DEF_DESERIALIZE(ObDASIRScanCtDef)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObDASAttachCtDef::deserialize(buf, data_len, pos))) {
  }
  LST_DO_CODE(OB_UNIS_DECODE,
    flags_,
    search_text_,
    inv_scan_domain_id_col_, // FARM COMPAT WHITELIST 
    inv_scan_doc_length_col_,
    match_filter_,
    relevance_expr_,
    relevance_proj_col_,
    estimated_total_doc_cnt_,
    mode_flag_,
    topk_limit_expr_,
    topk_offset_expr_,
    token_col_,
    field_boost_expr_);
  if (OB_SUCC(ret) && has_block_max_scan_) {
    OB_UNIS_DECODE(block_max_spec_);
  }
  if (OB_SUCC(ret) && has_avg_doc_len_est_) {
    OB_UNIS_DECODE(avg_doc_len_est_spec_);
  }
  ObString parser_name;
  ObString parser_properties;
  LST_DO_CODE(OB_UNIS_DECODE, avg_doc_token_cnt_expr_, parser_name, parser_properties);
  if (OB_SUCC(ret) && OB_FAIL(parser_config_.assign(
      *result_output_.get_allocator(), parser_name, parser_properties))) {
  }
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObDASIRScanCtDef)
{
  int64_t len = 0;
  len += ObDASAttachCtDef::get_serialize_size();
  LST_DO_CODE(OB_UNIS_ADD_LEN,
    flags_,
    search_text_,
    inv_scan_domain_id_col_, // FARM COMPAT WHITELIST
    inv_scan_doc_length_col_,
    match_filter_,
    relevance_expr_,
    relevance_proj_col_,
    estimated_total_doc_cnt_,
    mode_flag_,
    topk_limit_expr_,
    topk_offset_expr_,
    token_col_,
    field_boost_expr_);
  if (has_block_max_scan_) {
    OB_UNIS_ADD_LEN(block_max_spec_);
  }
  if (has_avg_doc_len_est_) {
    OB_UNIS_ADD_LEN(avg_doc_len_est_spec_);
  }
  LST_DO_CODE(OB_UNIS_ADD_LEN,
    avg_doc_token_cnt_expr_, parser_config_.name_, parser_config_.properties_);
  return len;
}

OB_SERIALIZE_MEMBER((ObDASIRAuxLookupCtDef, ObDASAttachCtDef),
                    relevance_proj_col_);

OB_SERIALIZE_MEMBER((ObDASFuncLookupCtDef, ObDASAttachCtDef),
    main_lookup_cnt_,
    doc_id_lookup_cnt_,
    func_lookup_cnt_,
    lookup_domain_id_expr_);

OB_SERIALIZE_MEMBER((ObDASIREsMatchCtDef, ObDASAttachCtDef),
                    relevance_proj_col_,
                    inv_scan_domain_id_col_,
                    es_param_text_expr_);

OB_SERIALIZE_MEMBER((ObDASIREsScoreCtDef, ObDASAttachCtDef));

ObDocIdExt::ObDocIdExt()
  : buf_{}, datum_(buf_, 0, false)
{
}

ObDocIdExt::ObDocIdExt(const ObDocIdExt &other)
  : buf_{}, datum_(other.datum_)
{
  MEMCPY(buf_, other.buf_, OB_DOC_ID_EXT_SIZE);
  datum_.ptr_ = buf_;
}

void ObDocIdExt::reset()
{
  MEMSET(buf_, 0, OB_DOC_ID_EXT_SIZE);
  datum_ = ObDatum(buf_, 0, false);
}

int ObDocIdExt::hash(uint64_t &hash_val) const
{
  int ret = common::OB_SUCCESS;
  if (OB_ISNULL(datum_.ptr_)) {
    ret = common::OB_ERR_UNEXPECTED;
  } else {
    hash_val = murmurhash(datum_.ptr_, datum_.len_, 0);
  }
  return ret;
}

const ObDatum &ObDocIdExt::get_datum() const
{
  return datum_;
}

int ObDocIdExt::from_obj(const ObObj &obj)
{
  int ret = common::OB_SUCCESS;
  if (OB_FAIL(datum_.from_obj(obj))) {
  }
  return ret;
}

int ObDocIdExt::from_datum(const ObDatum &datum)
{
  int ret = common::OB_SUCCESS;
  int64_t dummy_pos = 0;
  if (OB_FAIL(datum_.deep_copy(datum, buf_, OB_DOC_ID_EXT_SIZE, dummy_pos))) {
  }
  return ret;
}

ObDocIdExt &ObDocIdExt::operator=(const ObDocIdExt &other)
{
  if (this != &other) {
    MEMCPY(buf_, other.buf_, OB_DOC_ID_EXT_SIZE);
    datum_ = other.datum_;
    datum_.ptr_ = buf_;
  }
  return *this;
}

bool ObDocIdExt::operator==(const ObDocIdExt &other) const
{
  return ObDatum::binary_equal(datum_, other.datum_);
}

bool ObDocIdExt::operator!=(const ObDocIdExt &other) const
{
  return !(*this == other);
}

} // sql

namespace query
{

int get_text_block_max_spec(
    const sql::ObDASIRScanCtDef &ctdef,
    ObTextBlockMaxSpecView &view)
{
  int ret = common::OB_SUCCESS;
  if (!ctdef.is_block_scan_valid()) {
    ret = common::OB_INVALID_ARGUMENT;
  } else {
    const sql::ObTextBlockMaxSpec &spec = ctdef.block_max_spec_;
    view.column_count_ = spec.col_types_.count();
    view.min_domain_id_index_ = spec.min_id_idx_;
    view.max_domain_id_index_ = spec.max_id_idx_;
    view.token_frequency_index_ = spec.token_freq_idx_;
    view.document_length_index_ = spec.doc_length_idx_;
    view.domain_id_meta_ = ctdef.inv_scan_domain_id_col_->obj_meta_;
    view.dimension_meta_ = ctdef.token_col_->obj_meta_;
  }
  return ret;
}

int get_text_block_max_column(
    const sql::ObDASIRScanCtDef &ctdef,
    const int64_t index,
    ObBlockMaxColumnView &view)
{
  int ret = common::OB_SUCCESS;
  const sql::ObTextBlockMaxSpec &spec = ctdef.block_max_spec_;
  if (index < 0 || index >= spec.col_types_.count()) {
    ret = common::OB_INVALID_ARGUMENT;
  } else {
    view.store_index_ = spec.col_store_idxes_.at(index);
    view.statistic_type_ = static_cast<uint8_t>(spec.col_types_.at(index));
    view.projector_ = spec.scan_col_proj_.at(index);
  }
  return ret;
}

} // namespace query
} // oceanbase
