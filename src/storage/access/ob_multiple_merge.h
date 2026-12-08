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

#ifndef OCEANBASE_STORAGE_OB_MULTIPLE_MERGE_
#define OCEANBASE_STORAGE_OB_MULTIPLE_MERGE_

#include <memory>
#include <span>

#include "lib/utility/ob_tracepoint.h"
#include "lib/allocator/ob_allocator.h"
#include "lib/container/ob_se_array.h"
#include "storage/ob_i_store.h"
#include "storage/ob_row_fuse.h"
#include "ob_store_row_iterator.h"
#include "storage/access/ob_table_param.h"
#include "ob_table_scan_range.h"
#include "storage/tablet/ob_table_store_util.h"
#include "ob_table_access_context.h"
#include "storage/meta_mem/ob_tablet_handle.h"
#include "storage/lob/ob_lob_data_reader.h"

namespace oceanbase
{
namespace data_plane
{
struct LocalPointChange;
class ILocalPhysicalRead;
class ILocalReadView;
class ILocalRowSource;
}
namespace storage
{
class ObBlockRowStore;
class ObMultipleMerge : public ObQueryRowIterator
{
public:
  typedef common::ObSEArray<ObStoreRowIterator *, 8> MergeIterators;
protected:
  enum ScanState
  {
    NONE,
    SINGLE_ROW,
    BATCH,
  };
public:

  ObMultipleMerge();
  virtual ~ObMultipleMerge();
  virtual int init(
      ObTableAccessParam &param,
      ObTableAccessContext &context,
      ObGetTableParam &get_table_param);
  virtual int switch_param(
      ObTableAccessParam &param,
      ObTableAccessContext &context,
      ObGetTableParam &get_table_param);
  virtual int switch_table(
      ObTableAccessParam &param,
      ObTableAccessContext &context,
      ObGetTableParam &get_table_param);
  virtual int get_next_row(blocksstable::ObDatumRow *&row);
  virtual int get_next_rows(int64_t &count, int64_t capacity) override;
  virtual void reset();
  virtual void reuse();
  // used for global cached query iterator
  virtual void reclaim();
  virtual int open(ObTableScanRange &table_scan_range) { return OB_NOT_SUPPORTED; }

  void disable_padding() { need_padding_ = false; }
  void disable_fill_default() { need_fill_default_ = false; }
  void disable_fill_virtual_column() { need_fill_virtual_columns_ = false; }
  void disable_output_row_with_nop() { need_output_row_with_nop_ = false; }
  OB_INLINE bool is_inited() { return inited_; }
  OB_INLINE bool is_read_memtable_only() const { return read_memtable_only_; }
  OB_INLINE ObNopPos &get_nop_pos() { return nop_pos_; }
  OB_INLINE void set_iter_del_row(const bool iter_del_row) { iter_del_row_ = iter_del_row; }
  OB_INLINE bool need_iter_del_row() const { return iter_del_row_; }
  OB_INLINE blocksstable::ObDatumRow &get_unprojected_row() { return unprojected_row_; }
  int check_local_physical_range(const blocksstable::ObDatumRange &range) const;
  const data_plane::ILocalPhysicalRead *local_physical_read() const { return local_physical_read_.get(); }
  const data_plane::ILocalRowSource *local_row_source() const { return local_physical_read_.rows(); }
  bool has_native_rows() const { return local_physical_read_.has_native_rows(); }
  bool has_pending_rows() const { return has_pending_rows_; }
  int pin_local_read(const data_plane::ILocalReadView &view, TabletPhysicalRead &read) const;
protected:
  int open(const data_plane::ILocalReadView *view = nullptr,
           std::span<const blocksstable::ObDatumRange> physical_ranges = {},
           bool *needs_overlay = nullptr, bool allow_overlay = true);
  virtual int calc_scan_range() = 0;
  virtual int construct_iters() = 0;
  virtual int is_range_valid() const = 0;
  virtual OB_INLINE int prepare() { return common::OB_SUCCESS; }
  virtual int inner_get_next_row(blocksstable::ObDatumRow &row) = 0;
  virtual int inner_get_next_rows() { return OB_SUCCESS; };
  virtual int can_batch_scan(bool &can_batch) { can_batch = false; return OB_SUCCESS; }
  virtual int64_t generate_read_tables_version() const;
  virtual bool check_table_need_read(const ObITable &table, int64_t &major_version) const;
  virtual int alloc_row_store(ObTableAccessContext &context, const ObTableAccessParam &param);
  const ObTableIterParam * get_actual_iter_param(const ObITable *table) const;
  int project_row(const blocksstable::ObDatumRow &unprojected_row,
      const common::ObIArray<int32_t> *projector,
      const int64_t range_idx_delta,
      blocksstable::ObDatumRow &projected_row);
  void reset_iter_array(const bool can_reuse = false);
  void reuse_iter_array();
  void reclaim_iter_array();
  int handle_4377(const char* func);
  void dump_table_statistic_for_4377();
  void set_base_version() const;
  int save_curr_rowkey();
  virtual int get_range_count() const { return 1; }
  int build_extra_access_ctx();
  int get_access_ctx(ObTabletID tablet_id, ObTableAccessContext *&access_ctx);
  int select_local_change(bool found, bool own_write, uint64_t version,
                          const blocksstable::ObDatumRowkey *physical_key, bool &use_local,
                          bool is_delta = false, uint64_t base_version = 0, uint64_t base_sequence = 0);
  int apply_local_change(bool deleted, bool own_write, uint64_t version, std::string_view value,
                         bool borrow, blocksstable::ObDatumRow &row, bool is_delta = false);
private:
  int probe_local_minor_version(const blocksstable::ObDatumRowkey &key,
                                uint64_t &version, bool &deleted, bool &resolved_pending,
                                uint64_t *sequence = nullptr);
  int get_next_normal_row(blocksstable::ObDatumRow *&row);
  int get_next_normal_rows(int64_t &count, int64_t capacity);
  int get_next_aggregate_row(blocksstable::ObDatumRow *&row);
  int fuse_default(blocksstable::ObDatumRow &row);
  int fill_lob_locator(blocksstable::ObDatumRow &row);
  int fuse_lob_default(ObObj &def_cell, const uint64_t col_id);
  int pad_columns(blocksstable::ObDatumRow &row);
  int fill_virtual_columns(blocksstable::ObDatumRow &row);
  int project_row(const blocksstable::ObDatumRow &unprojected_row, blocksstable::ObDatumRow &projected_row);
  // project to output expressions
  int project2output_exprs(blocksstable::ObDatumRow &unprojected_row, blocksstable::ObDatumRow &cur_row);
  int prepare_read_tables(bool refresh = false);
  int prepare_mds_tables(bool refresh);
  int prepare_tables_from_iterator(
      ObTableStoreIterator &table_iter,
      const common::SampleInfo *sample_info = nullptr);
  int refresh_table_on_demand();
  int refresh_tablet_iter();
  OB_INLINE int check_need_refresh_table(bool &need_refresh);
  int reset_tables();
  int check_filtered(const blocksstable::ObDatumRow &row, bool &filtered);
  int process_fuse_row(const bool not_using_static_engine,
                       blocksstable::ObDatumRow &in_row,
                       blocksstable::ObDatumRow *&out_row);
  int fill_group_idx_if_need(blocksstable::ObDatumRow &row);
  int init_lob_reader(const ObTableIterParam &iter_param,
                     ObTableAccessContext &access_ctx);
  int read_lob_columns_full_data(blocksstable::ObDatumRow &row);
  bool need_handle_lob_columns(const blocksstable::ObDatumRow &row);
  int handle_lob_before_fuse_row();
  void reuse_lob_locator();
  void report_tablet_stat();
  int update_and_report_tablet_stat();
  void inner_reset();
  int prepare_truncate_filter();
  void reset_extra_access_ctx();

protected:
  common::ObArenaAllocator padding_allocator_;
  common::ObArenaAllocator local_row_allocator_;
  TabletPhysicalRead local_physical_read_;
  MergeIterators iters_;
  ObTableAccessParam *access_param_;
  ObTableAccessContext *access_ctx_;
  hash::ObHashMap<ObTabletID, ObTableAccessContext*> extra_access_ctx_;
  common::ObSEArray<storage::ObITable *, common::DEFAULT_STORE_CNT_IN_STORAGE> tables_;
  blocksstable::ObDatumRow cur_row_;
  blocksstable::ObDatumRow unprojected_row_;
  blocksstable::ObDatumRowkey curr_rowkey_;
  ObNopPos nop_pos_;
  int64_t scan_cnt_;
  int64_t range_idx_delta_;
  int64_t curr_scan_index_;
  int64_t major_table_version_;
  int64_t major_physical_write_upper_;
  bool need_padding_;
  bool need_fill_default_;
  bool need_fill_virtual_columns_;
  bool need_output_row_with_nop_; // for sampling increment data
  bool inited_;
  bool iter_del_row_;
  bool read_memtable_only_;
  bool uses_native_storage_ = false;
  bool has_pending_rows_ = false;
  bool is_unprojected_row_valid_; // whether unprojected_row_ is ready for refresh_table_on_demand currently
  ObGetTableParam *get_table_param_;
  ObBlockRowStore *block_row_store_;
  ObGroupByCell *group_by_cell_;
  sql::ObBitVector *skip_bit_;
  ObIAllocator *long_life_allocator_; // used for memory which will be chached in ObGlobalIterPool
  ObStoreRowIterPool<ObStoreRowIterator> *stmt_iter_pool_;
  ObLobDataReader lob_reader_;
  ScanState scan_state_;
private:
  // disallow copy
  DISALLOW_COPY_AND_ASSIGN(ObMultipleMerge);
};

OB_INLINE int ObMultipleMerge::check_need_refresh_table(bool &need_refresh)
{
  int ret = OB_SUCCESS;
  if (get_table_param_->pin_tables_) {
    need_refresh = false;
    return OB_SUCCESS;
  }

  if (access_param_->iter_param_.is_mds_query_) {
    need_refresh = false;
  } else {
    need_refresh = get_table_param_->tablet_iter_.table_iter()->check_store_expire();
  }

  return ret;
}

}
}

#endif // OCEANBASE_STORAGE_OB_MULTIPLE_MERGE_
