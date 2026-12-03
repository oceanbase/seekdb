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

#ifndef OCEANBASE_STORAGE_OB_MULTIPLE_SCAN_MERGE_
#define OCEANBASE_STORAGE_OB_MULTIPLE_SCAN_MERGE_

#include "lib/container/ob_loser_tree.h"
#include "storage/ob_i_store.h"
#include "storage/ob_row_fuse.h"
#include "ob_multiple_merge.h"
#include "ob_scan_merge_loser_tree.h"
#include "ob_simple_rows_merger.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "storage/ob_i_store.h"

namespace oceanbase
{
namespace storage
{
class ObMultipleScanMerge : public ObMultipleMerge
{
public:
  ObMultipleScanMerge();
  virtual ~ObMultipleScanMerge();
public:
  int open(const blocksstable::ObDatumRange &range,
           const data_plane::ILocalReadView *local_view = nullptr,
                             bool check_physical_coverage = false, bool allow_overlay = true);
  int count_visible_rows(int64_t row_budget, int64_t &row_count);
  int prepare_in_memory_block_sample();
  virtual int init(
    ObTableAccessParam &param,
    ObTableAccessContext &context,
    ObGetTableParam &get_table_param);
  virtual int switch_table(
    ObTableAccessParam &param,
    ObTableAccessContext &context,
    ObGetTableParam &get_table_param) override;
  virtual void reset() override;
  virtual void reuse() override;
  virtual void reclaim() override;
  virtual int advance_scan(const blocksstable::ObDatumRange &range) override;
protected:
  virtual int calc_scan_range() override;
  virtual int construct_iters() override;
  virtual int inner_get_next_row(blocksstable::ObDatumRow &row);
  virtual int inner_get_next_rows() override;
  virtual int can_batch_scan(bool &can_batch) override;
  virtual int is_range_valid() const override;
  virtual int prepare() override;
  virtual int supply_consume();
  virtual int inner_merge_row(blocksstable::ObDatumRow &row);
  int set_rows_merger(const int64_t table_cnt);
  int locate_blockscan_border();
  virtual int pause(bool& do_pause) override;
  virtual int get_current_range(ObDatumRange& current_range) const;
  void set_local_ranges(const data_plane::ILocalReadView *view,
                        const common::ObIArray<blocksstable::ObDatumRange> *ranges);
private:
  int prepare_blockscan(ObStoreRowIterator &iter);
  int load_local_page(const blocksstable::ObDatumRange &range);
  int next_local_merge_row(blocksstable::ObDatumRow &row);
  int encode_local_key(const blocksstable::ObStorageDatum *datums, common::ObSqlString &encoded) const;
  void reset_local_cursor();
  void reset_local_page();
protected:
  ObScanMergeLoserTreeCmp tree_cmp_;
  ObScanSimpleMerger *simple_merge_;
  ObScanMergeLoserTree *loser_tree_;
  common::ObRowsMerger<ObScanMergeLoserTreeItem, ObScanMergeLoserTreeCmp> *rows_merger_;
  int64_t consumers_[2*common::MAX_TABLE_CNT_IN_STORAGE];
  int64_t consumer_cnt_;
private:
  int64_t filt_del_count_;
  const blocksstable::ObDatumRange *range_;
  blocksstable::ObDatumRange cow_range_;
  const data_plane::ILocalReadView *local_view_ = nullptr;
  const common::ObIArray<blocksstable::ObDatumRange> *local_ranges_ = nullptr;
  int64_t local_range_index_ = 0;
  std::unique_ptr<data_plane::ILocalScanPage> local_page_;
  std::vector<std::unique_ptr<data_plane::ILocalScanPage>> retired_local_pages_;
  size_t local_index_ = 0;
  bool local_end_ = false;
  bool physical_end_ = false;
  common::ObSqlString local_key_;

  // disallow copy
  DISALLOW_COPY_AND_ASSIGN(ObMultipleScanMerge);
};

} // namespace storage
} // namespace oceanbase

#endif // OCEANBASE_STORAGE_OB_MULTIPLE_SCAN_MERGE_
