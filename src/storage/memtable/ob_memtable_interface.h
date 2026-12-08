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

#ifndef OCEANBASE_MEMTABLE_OB_MEMTABLE_INTERFACE_
#define OCEANBASE_MEMTABLE_OB_MEMTABLE_INTERFACE_

#include "lib/atomic/ob_atomic.h"
#include "lib/container/ob_iarray.h"
#include "lib/container/ob_id_map.h"
#include "lib/allocator/ob_lf_fifo_allocator.h"

#include "common/row/ob_row.h" //for ObNewRow
#include "storage/access/ob_table_access_context.h"
#include "storage/ob_i_table.h"
#include "storage/memtable/mvcc/ob_mvcc_ctx.h"
#include "storage/tx/ob_trans_define.h"
#include "storage/checkpoint/ob_common_checkpoint.h"

namespace oceanbase
{
namespace common
{
class ObVersion;
}

namespace memtable
{
class ObTxFillRedoCtx;
class ObMemtableCtxCbAllocator;

class ObIMemtableCtx : public ObIMvccCtx
{
public:
  ObIMemtableCtx() : ObIMvccCtx() {}
  virtual ~ObIMemtableCtx() {}
public:
  virtual void set_read_only() = 0;
  virtual void inc_ref() = 0;
  virtual void dec_ref() = 0;
  virtual int trans_begin() = 0;
  virtual int trans_end(const bool commit, const share::SCN trans_version, const share::SCN final_scn) = 0;
  virtual int trans_clear() = 0;
  virtual int elr_trans_preparing() = 0;
  virtual int trans_kill() = 0;
  virtual int trans_publish() = 0;
  virtual int trans_replay_begin() = 0;
  virtual int trans_replay_end(const bool commit,
                               const share::SCN trans_version,
                               const share::SCN final_scn,
                               const uint64_t checksum = 0) = 0;
  virtual void print_callbacks() = 0;
  //method called when leader takeover
  virtual int replay_to_commit(const bool is_resume) = 0;
  //method called when leader revoke
  virtual int commit_to_replay() = 0;
  virtual void set_trans_ctx(transaction::ObTxCtx *ctx) = 0;
  
  VIRTUAL_TO_STRING_KV("", "");
public:
  // return OB_AGAIN/OB_SUCCESS
  virtual int fill_redo_log(ObTxFillRedoCtx &ctx) = 0;
};

}  // namespace memtable

namespace storage {

struct CreateMemtableArg {
  int64_t schema_version_;
  share::SCN clog_checkpoint_scn_;
  share::SCN new_clog_checkpoint_scn_;
  bool for_replay_;

  CreateMemtableArg() { reset(); }

  void reset() {
    schema_version_ = 0;
    clog_checkpoint_scn_.set_min();
    new_clog_checkpoint_scn_.set_min();
    for_replay_ = false;
  }

  TO_STRING_KV(K(schema_version_),
               K(clog_checkpoint_scn_),
               K(new_clog_checkpoint_scn_),
               K(for_replay_));
};

class ObIMemtable : public storage::ObITable {
public:
  ObIMemtable()
    : snapshot_version_(share::SCN::max_scn())
  {}
  virtual ~ObIMemtable() {}
  void reset()
  {
    ObITable::reset();
    snapshot_version_.set_max();
  }
  virtual ObTabletID get_tablet_id() const = 0;
  virtual int get(const storage::ObTableIterParam &, storage::ObTableAccessContext &,
                  const blocksstable::ObDatumRowkey &, blocksstable::ObDatumRow &)
  { return common::OB_NOT_SUPPORTED; }
  int get(const storage::ObTableIterParam &, storage::ObTableAccessContext &,
          const blocksstable::ObDatumRowkey &, ObStoreRowIterator *&) override
  { return common::OB_NOT_SUPPORTED; }
  int multi_get(const storage::ObTableIterParam &, storage::ObTableAccessContext &,
                const common::ObIArray<blocksstable::ObDatumRowkey> &, ObStoreRowIterator *&) override
  { return common::OB_NOT_SUPPORTED; }
  int multi_scan(const storage::ObTableIterParam &, storage::ObTableAccessContext &,
                 const common::ObIArray<blocksstable::ObDatumRange> &, ObStoreRowIterator *&) override
  { return common::OB_NOT_SUPPORTED; }
  int get_frozen_schema_version(int64_t &) const override
  { return common::OB_NOT_SUPPORTED; }
  virtual int64_t get_frozen_trans_version() { return 0; }
  virtual int major_freeze(const common::ObVersion &version)
  {
    UNUSED(version);
    return common::OB_SUCCESS;
  }
  virtual int minor_freeze(const common::ObVersion &version)
  {
    UNUSED(version);
    return common::OB_SUCCESS;
  }
  virtual void inc_pending_lob_count() {}
  virtual void dec_pending_lob_count() {}
  virtual int on_memtable_flushed() { return common::OB_SUCCESS; }
  virtual bool can_be_minor_merged() { return false; }
  void set_snapshot_version(const share::SCN snapshot_version) { snapshot_version_ = snapshot_version; }
  virtual int64_t get_snapshot_version() const override { return snapshot_version_.get_val_for_tx(); }
  virtual share::SCN get_snapshot_version_scn() const { return snapshot_version_; }
  virtual int64_t get_upper_trans_version() const override { return OB_NOT_SUPPORTED; }
  virtual int64_t get_max_merged_trans_version() const override { return OB_NOT_SUPPORTED; }

  virtual int64_t get_serialize_size() const override { return OB_NOT_SUPPORTED; }

  virtual int serialize(char *buf, const int64_t buf_len, int64_t &pos) const override { return OB_NOT_SUPPORTED; }

  virtual int deserialize(const char *buf, const int64_t data_len, int64_t &pos) override { return OB_NOT_SUPPORTED; }

  virtual int64_t inc_write_ref() { return OB_INVALID_COUNT; }
  virtual int64_t dec_write_ref() { return OB_INVALID_COUNT; }
  virtual int64_t get_write_ref() const { return OB_INVALID_COUNT; }
  virtual uint32_t get_freeze_flag() { return 0; }
  virtual int64_t get_occupied_size() const { return 0; }
  virtual int estimate_phy_size(const ObStoreRowkey *start_key,
                                const ObStoreRowkey *end_key,
                                int64_t &total_bytes,
                                int64_t &total_rows)
  {
    UNUSEDx(start_key, end_key);
    total_bytes = 0;
    total_rows = 0;
    return OB_SUCCESS;
  }

  virtual int get_split_ranges(const ObStoreRange &input_range,
                               const int64_t part_cnt,
                               ObIArray<ObStoreRange> &range_array)
  {
    UNUSEDx(input_range);
    int ret = OB_SUCCESS;
    if (OB_UNLIKELY(part_cnt != 1)) {
      ret = OB_NOT_SUPPORTED;
      STORAGE_LOG(WARN, "split a single range is not supported", KR(ret), K(input_range), K(part_cnt));
    } else if (OB_FAIL(range_array.push_back(input_range))) {
    }
    return ret;
  }

  virtual bool is_empty() const override { return false; }

  virtual int64_t dec_ref() { return ObITable::dec_ref(); }
protected:
  share::SCN snapshot_version_;
};
}  // namespace storage

}  // namespace oceanbase

#endif //OCEANBASE_MEMTABLE_OB_MEMTABLE_INTERFACE_
