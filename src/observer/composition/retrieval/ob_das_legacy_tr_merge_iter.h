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

#ifndef OB_DAS_LEGACY_TR_MERGE_ITER_H_
#define OB_DAS_LEGACY_TR_MERGE_ITER_H_

#include "sql/das/iter/ob_das_iter.h"
#include "sql/das/ob_das_ir_define.h"
#include "sql/das/iter/sparse_retrieval/ob_das_tr_merge_iter.h"
#include <optional>
#include "rust/fulltext_ranking.h"
#include "storage/retrieval/ob_block_max_iter.h"
#include "storage/retrieval/ob_inv_idx_param_estimator.h"

namespace oceanbase
{
namespace sql
{
struct ObDASIRScanCtDef;
struct ObDASIRScanRtDef;
class ObDocIdExt;

class ObDASLegacyTRMergeIter : public ObDASIter
{
public:
  ObDASLegacyTRMergeIter();
  virtual ~ObDASLegacyTRMergeIter() {}
  virtual int do_table_scan() override;
  virtual int rescan() override;

  INHERIT_TO_STRING_KV("ObDASIter", ObDASIter, K_(ir_ctdef), K_(ir_rtdef), K_(tx_desc),
      K_(snapshot), K_(query_tokens),
      K_(total_doc_cnt_tablet_id), K_(inv_idx_tablet_id),
      K_(flags), K_(check_rangekey_inited), K_(is_inited));
protected:
  virtual int inner_init(ObDASIterParam &param) override;
  virtual int inner_reuse() override;
  virtual int inner_release() override;
  virtual int inner_get_next_row() override;
  virtual int inner_get_next_rows(int64_t &count, int64_t capacity) override;
public:
  int set_related_tablet_ids(
      const ObDASFTSTabletID &related_tablet_ids)
  {
    int ret = OB_SUCCESS;
    total_doc_cnt_tablet_id_ = related_tablet_ids.domain_id_idx_tablet_id_;
    if (inv_idx_tablet_id_.is_valid() && inv_idx_tablet_id_ != related_tablet_ids.inv_idx_tablet_id_) {
      inv_idx_tablet_switched_ = true;
    }
    inv_idx_tablet_id_ = related_tablet_ids.inv_idx_tablet_id_;
    return ret;
  }
  int set_children_iter_rangekey(const common::ObIArray<std::pair<ObDocIdExt, int>> &virtual_rangekeys, const int64_t batch_size);
  bool is_taat_mode() { return taat_mode_; }
  int get_query_max_score(double &score);
private:
  int init_das_iter_scan_params();
  static int init_das_iter_scan_param(
      const ObTabletID &tablet_id,
      const ObDASScanCtDef *ctdef,
      ObDASScanRtDef *rtdef,
      transaction::ObTxDesc *tx_desc,
      transaction::ObTxReadSnapshot *snapshot,
      common::ObArenaAllocator &allocator,
      ObTableScanParam &scan_param);
  static int reuse_das_iter_scan_param(
      const ObTabletID &tablet_id,
      ObTableScanParam &scan_param);
  friend class fulltext::PostingSource;
  int init_ranking();
  int encode_doc_key(const ObDatum &datum, fulltext::DocKey &id) const;
  int set_posting_range(const int64_t term, const fulltext::DocKey *after,
      ObTableScanParam &param);
  int prepare_postings(int64_t term, fulltext::ScanStart start, const fulltext::DocKey &after);
  int corpus_stats(fulltext::Corpus &out);
  int document_frequency(size_t term, fulltext::Count &out);
  int read_postings(size_t term, fulltext::ScanStart start, const fulltext::DocKey &after,
      rust::Slice<fulltext::Posting> out, fulltext::ReadResult &result);
  int read_block(size_t term, const fulltext::DocKey &id, fulltext::Block &out);
  int filter_hits(rust::Slice<const fulltext::Hit> hits, rust::Slice<uint8_t> passed);
  void reset_blocks();
  int set_children_iter_rangekey();
  int init_topk_limit();
  int init_block_max_iter_param();
  int init_doc_length_est_param();
private:
  lib::MemoryContext mem_context_;  // clean after release or reuse
  common::ObArenaAllocator myself_allocator_; // clean after release
  const ObDASIRScanCtDef *ir_ctdef_;
  ObDASIRScanRtDef *ir_rtdef_;
  transaction::ObTxDesc *tx_desc_;
  transaction::ObTxReadSnapshot *snapshot_;
  ObArray<ObString> query_tokens_;
  ObArray<double> dim_weights_;
  std::optional<rust::Box<fulltext::Ranking>> ranking_;
  rust::Vec<fulltext::DocKey> lookup_keys_;
  rust::Vec<fulltext::BooleanNode> boolean_program_;
  ObSEArray<ObDocIdExt, 4> lookup_ranges_;
  storage::ObBM25ParamEstimator estimator_;
  bool estimator_initialized_;
  ObFixedArray<storage::ObBlockMaxScoreIterator *, ObIAllocator> block_iters_;
  fulltext::DocKey *seek_keys_;
  fulltext::Hit *hits_;
  int64_t max_batch_size_;
  ObExpr *token_frequency_;
  ObTableScanParam *total_doc_cnt_scan_param_;
  ObFixedArray<ObTableScanParam *, ObIAllocator> inv_scan_params_;
  ObFixedArray<ObTableScanParam *, ObIAllocator> inv_agg_params_;
  ObFixedArray<ObTableScanParam *, ObIAllocator> block_max_scan_params_;
  ObBlockMaxScoreIterParam block_max_iter_param_;
  ObBlockStatScanParam doc_length_est_param_;
  ObFixedArray<ObSkipIndexColMeta, ObIAllocator> doc_length_est_stat_cols_;
  int64_t topk_limit_;
  ObTabletID total_doc_cnt_tablet_id_;
  ObTabletID inv_idx_tablet_id_;
  union {
    struct {
      uint32_t function_lookup_mode_  : 1;
      uint32_t topk_mode_             : 1;
      uint32_t daat_mode_             : 1;
      uint32_t taat_mode_             : 1;
      uint32_t reserve                : 28;
    };
    uint32_t flags_;
  };
  bool check_rangekey_inited_;
  bool inv_idx_tablet_switched_;
  bool is_inited_;
  DISALLOW_COPY_AND_ASSIGN(ObDASLegacyTRMergeIter);
};

} // namespace sql
} // namespace oceanbase

#endif // OB_DAS_LEGACY_TR_MERGE_ITER_H_
