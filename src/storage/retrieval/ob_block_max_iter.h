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

#ifndef OB_BLOCK_MAX_ITER_H_
#define OB_BLOCK_MAX_ITER_H_

#include "query/das/ob_das_id_protocol.h"
#include "ob_block_stat_iter.h"
#include "ob_sparse_retrieval_util.h"

namespace oceanbase
{
namespace sql
{
struct ObDASIRScanCtDef;
struct ObDASVecAuxScanCtDef;
}
namespace storage
{
using sql::ObDocIdExt;

enum ObMaxScoreRankingType : uint8_t
{
  OB_MAX_SCORE_BM_25 = 0,
  OB_MAX_SCORE_INNER_PRODUCT,
  OB_MAX_MAX_SCORE_RANKING_TYPE,
};

struct ObBlockMaxIPRankingParam
{
  int64_t score_col_idx_;
  double query_value_;
  TO_STRING_KV(K_(score_col_idx));
};

struct ObBlockMaxScoreIterParam
{
  ObBlockMaxScoreIterParam();
  ~ObBlockMaxScoreIterParam() = default;

  int init(const sql::ObDASIRScanCtDef &ir_ctdef, ObIAllocator &alloc);
  int init(const sql::ObDASVecAuxScanCtDef &vec_aux_ctdef, ObIAllocator &alloc);
  void reset();
  bool is_valid() const;
  TO_STRING_KV(K_(stat_cols), K_(stat_projectors), K_(min_domain_id_col_idx),
      K_(max_domain_id_col_idx), K_(domain_id_idx_in_rowkey), K_(dim_col_idx_in_rowkey),
      K_(domain_id_obj_meta), K_(dim_obj_meta), K_(ranking_type));
  ObFixedArray<ObSkipIndexColMeta, ObIAllocator> stat_cols_;
  ObFixedArray<uint32_t, ObIAllocator> stat_projectors_;
  int64_t min_domain_id_col_idx_;
  int64_t max_domain_id_col_idx_;
  int64_t token_freq_col_idx_;
  int64_t doc_length_col_idx_;
  int64_t score_col_idx_;
  int64_t domain_id_idx_in_rowkey_;
  int64_t dim_col_idx_in_rowkey_;
  ObObjMeta domain_id_obj_meta_;
  ObObjMeta dim_obj_meta_;
  ObIAllocator *scan_allocator_; // should reuse on reuse / rescan
  ObMaxScoreRankingType ranking_type_;
};

class ObMaxScoreTuple
{
public:
  ObMaxScoreTuple();
  ~ObMaxScoreTuple() = default;
  void reset();
  bool is_valid() const { return nullptr != min_domain_id_ && nullptr != max_domain_id_; }
  double max_score_;
  uint64_t reference_token_frequency_;
  uint64_t reference_document_length_;
  const ObDatum *min_domain_id_;
  const ObDatum *max_domain_id_;
};

// Iterator to scan inverted index meta data and generate Block Max MaxScore triplet
class ObBlockMaxScoreIterator
{
public:
  ObBlockMaxScoreIterator();
  virtual ~ObBlockMaxScoreIterator() { reset(); }
  void reset();
  bool is_inited() const { return is_inited_; }
  TO_STRING_KV(K_(is_inited));
  int init_text_stats(const ObBlockMaxScoreIterParam &param, ObTableScanParam &scan_param);
  int init(
      const ObBlockMaxIPRankingParam &ranking_param,
      const ObBlockMaxScoreIterParam &block_max_scan_param,
      ObTableScanParam &scan_param);
  /*
   * Return tuple that describes max score upper bound between min/max domain id
   * for a sparse retrieval dimension query.
   */
  int get_next(const ObMaxScoreTuple *&max_score_tuple);
  int get_curr_max_score_tuple(const ObMaxScoreTuple *&max_score_tuple);
  int advance_to(const ObDatum &domin_id, const bool inclusive);
private:
  // TableScanParam as input param currently for:
  // 1. reuse essential input parameter for accessing data in tablet
  // 2. There is no skip index on memtable, need to scan corresponding column
  int inner_init(
      const ObBlockMaxScoreIterParam &block_max_scan_param,
      ObTableScanParam &scan_param);
  int init_advance_rowkey(const ObBlockMaxScoreIterParam &iter_param, ObTableScanParam &scan_param);
  int init_cmp_funcs(const ObBlockMaxScoreIterParam &block_max_scan_param);
  int calc_domain_id_range(const ObDatumRow &agg_row, const ObDatumRowkey &endkey);
private:
  ObMaxScoreTuple max_score_tuple_;
  ObBlockStatIterator stat_iter_;
  ObDatumRowkey advance_rowkey_;
  ObDocIdExt advance_doc_id_;
  const ObBlockMaxScoreIterParam *block_max_scan_param_;
  ObBlockStatScanParam block_stat_scan_param_;
  ObDomainIdCmp domain_id_cmp_;
  ObDatumCmpFuncType dim_cmp_;
  ObBlockMaxIPRankingParam ip_ranking_;
  ObStorageDatum scan_dim_datum_;
  bool has_been_advanced_;
  bool is_inited_;
  DISALLOW_COPY_AND_ASSIGN(ObBlockMaxScoreIterator);
};

} // namespace storage
} // namespace oceanbase

#endif
