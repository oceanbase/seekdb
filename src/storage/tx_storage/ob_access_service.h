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

#ifndef OCEANBASE_STORAGE_OB_DATA_ACCESS_SERVICE_
#define OCEANBASE_STORAGE_OB_DATA_ACCESS_SERVICE_

#include "data_plane/access/ob_tablet_scan.h"
#include "share/ob_est_row_count_record.h"
#include "data_plane/ob_i_optimizer_storage_service.h"
#include "data_plane/ob_i_range_service.h"
#include "data_plane/ob_i_storage_estimator.h"
#include "storage/ls/ob_ls_tablet_service.h"
#include "storage/access/ob_table_scan_range.h"

namespace oceanbase::storage_io { struct BlockOwner; }

namespace oceanbase
{
namespace common {
class ObTabletID;
class ObNewRowIterator;
}
namespace transaction
{
class ObTxReadSnapshot;
}
namespace storage
{
struct ObDMLBaseParam;
class ObLSService;
class ObStoreCtx;

class ObStoreCtxGuard
{
public:
  ObStoreCtxGuard() : is_inited_(false), ls_(nullptr), init_ts_(0)
  {
  }
  ~ObStoreCtxGuard()
  {
    reset();
  }
  int init(ObLS *ls);
  void reset();
  ObStoreCtx &get_store_ctx() { return ctx_; }
  ObLS *get_ls() const { return ls_; }
private:
  bool is_inited_;
  ObStoreCtx ctx_;
  ObLS *ls_;
  int64_t init_ts_;

  DISALLOW_COPY_AND_ASSIGN(ObStoreCtxGuard);
};

class ObAccessService : public common::ObITabletScan,
                        public data_plane::ObIOptimizerStorageService,
                        public data_plane::ObIRangeService,
                        public data_plane::ObIStorageEstimator
{
public:
  ObAccessService();
  virtual ~ObAccessService();
  int init(ObLSService *ls_service, storage_io::BlockOwner &blocks);

  void destroy();

  int probe_insert_base(const common::ObTabletID &tablet_id,
                        const transaction::ObTxReadSnapshot &snapshot,
                        int64_t deadline_us,
                        const common::ObIArray<blocksstable::ObDatumRowkey> &keys,
                        const common::ObIArray<share::schema::ObColDesc> &columns,
                        bool unique_keys_reserved,
                        ObTabletTableIterator &pinned,
                        TabletPhysicalRead &read,
                        uint64_t &upper_version,
                        uint64_t &physical_after, uint64_t &physical_through,
                        common::ObIArray<uint8_t> &present,
                        bool &needs_unique_key_reservation, bool base_row_inserted = false);
public:
  // ObITabletScan interface
  int count_tablet_rows(const ObTableScanParam &param, int64_t &rows) override;
  virtual int table_scan(
      ObVTableScanParam &vparam,
      ObNewRowIterator *&result) override;
  virtual int table_rescan(
      ObVTableScanParam &vparam,
      ObNewRowIterator *result) override;
  virtual int table_advance_scan(ObVTableScanParam &vparam, ObNewRowIterator *result) override;
  virtual int reuse_scan_iter(const bool switch_param, common::ObNewRowIterator *iter) override;
  virtual int revert_scan_iter(common::ObNewRowIterator *iter) override;
  virtual int get_multi_ranges_cost(
      const common::ObTabletID &tablet_id,
      const int64_t timeout_us,
      const common::ObIArray<common::ObStoreRange> &ranges,
      int64_t &total_size) override;
  virtual int split_multi_ranges(
      const common::ObTabletID &tablet_id,
      const int64_t timeout_us,
      const common::ObIArray<ObStoreRange> &ranges,
      const int64_t expected_task_count,
      common::ObIAllocator &allocator,
      common::ObArrayArray<ObStoreRange> &multi_range_split_array) override;
  int estimate_row_count(
      const ObTableScanParam &param,
      const ObTableScanRange &scan_range,
      const int64_t timeout_us,
      ObIArray<ObEstRowCountRecord> &est_records,
      int64_t &logical_row_count,
      int64_t &physical_row_count,
      bool *lower_bound = nullptr) const;
  int estimate_row_count_for_batch(
      ObTableScanParam &param,
      const common::ObSimpleBatch &batch,
      common::ObIAllocator &allocator,
      const int64_t timeout_us,
      common::ObIArray<common::ObEstRowCountRecord> &est_records,
      int64_t &logical_row_count,
      int64_t &physical_row_count,
      bool &lower_bound) const override;
  int estimate_block_count_and_row_count(
      const common::ObTabletID &tablet_id,
      const int64_t timeout_us,
      int64_t &macro_block_count,
      int64_t &micro_block_count,
      int64_t &sstable_row_count,
      int64_t &memtable_row_count) const override;
  int get_latest_tablet_row_count_delta(
      const common::ObTabletID &tablet_id,
      int64_t &row_count_delta) const override;
  int run_io_benchmark(
      int64_t &disk_random_read_speed,
      int64_t &disk_sequential_read_speed) const override;



  int scan_block_stat(ObBlockStatScanParam &scan_param, ObBlockStatIterator &iter);

protected:
  int check_read_allowed_(
      const common::ObTabletID &tablet_id,
      const ObTableScanParam &scan_param,
      ObTabletHandle &tablet_handle,
      ObStoreCtxGuard &ctx_guard);
  int construct_store_ctx_other_variables_(
      ObLS &ls,
      const common::ObTabletID &tablet_id,
      const int64_t timeout,
      const share::SCN &snapshot,
      ObTabletHandle &tablet_handle,
      ObStoreCtxGuard &ctx_guard);

private:
  int do_table_scan_(
      const common::ObTabletID &data_tablet_id,
      ObTableScanParam &param,
      ObNewRowIterator *&result);

private:
  storage_io::BlockOwner *blocks_ = nullptr;
  bool is_inited_;
  ObLSService *ls_svr_;
};

}
}
#endif
