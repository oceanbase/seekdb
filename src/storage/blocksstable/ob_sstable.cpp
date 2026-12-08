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

#include "ob_sstable.h"
#include "share/io_request.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/access/ob_sstable_multi_version_row_iterator.h"
#include "storage/access/ob_sstable_row_lock_checker.h"
#include "storage/access/ob_sstable_row_whole_scanner.h"
#include "storage/access/ob_sstable_row_getter.h"
#include "storage/access/ob_sstable_row_multi_getter.h"
#include "storage/ob_all_micro_block_range_iterator.h"
#include "storage/blocksstable/ob_shared_macro_block_manager.h"
#include "storage/blocksstable/index_block/ob_sstable_index_scanner.h"
#include "storage/ddl/ob_tablet_ddl_kv.h"

namespace oceanbase
{
using namespace common::hash;
using namespace storage;
using namespace share;
namespace blocksstable
{

const char *DDL_EMPTY_SSTABLE_DUMMY_INDEX_DATA_BUF = "DO_NOT_VISIT";
const int64_t DDL_EMPTY_SSTABLE_DUMMY_INDEX_DATA_SIZE = 13;
void ObSSTableMetaHandle::reset()
{
  handle_.reset();
  meta_ = nullptr;
}

int ObSSTableMetaHandle::get_sstable_meta(const ObSSTableMeta *&sstable_meta) const
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(meta_)) {
    ret = OB_NOT_INIT;
  } else {
    sstable_meta = meta_;
  }
  return ret;
}

ObSSTableMetaCache::ObSSTableMetaCache()
  : header_(0),
    data_macro_block_count_(0),
    nested_size_(0),
    nested_offset_(0),
    total_macro_block_count_(0),
    total_use_old_macro_block_count_(0),
    row_count_(0),
    occupy_size_(0),
    max_merged_trans_version_(0),
    data_checksum_(0),
    upper_trans_version_(0),
    filled_tx_scn_(share::SCN::min_scn()),
    contain_uncommitted_row_(false)
{
}

void ObSSTableMetaCache::reset()
{
  header_ = 0;
  data_macro_block_count_ = 0;
  nested_size_ = 0;
  nested_offset_ = 0;
  total_macro_block_count_ = 0;
  total_use_old_macro_block_count_ = 0;
  row_count_ = 0;
  occupy_size_ = 0;
  max_merged_trans_version_ = 0;
  data_checksum_ = 0;
  upper_trans_version_ = 0;
  filled_tx_scn_.set_min();
  contain_uncommitted_row_ = false;
}

int ObSSTableMetaCache::init(
    const blocksstable::ObSSTableMeta *meta,
    const bool has_multi_version_row)
{
  int ret = OB_SUCCESS;

  if (OB_UNLIKELY(NULL == meta || !meta->is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    reset();
    version_ = SSTABLE_META_CACHE_VERSION;
    has_multi_version_row_ = has_multi_version_row;
    status_ = NORMAL;

    data_macro_block_count_ = (int32_t) meta->get_data_macro_block_count();
    nested_size_ = (int32_t) meta->get_macro_info().get_nested_size();
    nested_offset_ = (int32_t) meta->get_macro_info().get_nested_offset();
    total_macro_block_count_ = (int32_t) meta->get_total_macro_block_count();
    total_use_old_macro_block_count_ = (int32_t) meta->get_total_use_old_macro_block_count();
    row_count_ = meta->get_row_count();
    occupy_size_ = meta->get_occupy_size();
    max_merged_trans_version_ = meta->get_max_merged_trans_version();
    data_checksum_ = meta->get_data_checksum();
    upper_trans_version_ = meta->get_upper_trans_version();
    filled_tx_scn_ = meta->get_filled_tx_scn();
    contain_uncommitted_row_ = meta->contain_uncommitted_row();
  }
  return ret;
}

void ObSSTableMetaCache::set_upper_trans_version(const int64_t upper_trans_version)
{
  upper_trans_version_ = ObSSTableBasicMeta::calculate_upper_trans_version(
      upper_trans_version, max_merged_trans_version_);
}

OB_DEF_SERIALIZE_SIMPLE(ObSSTableMetaCache)
{
  int ret = OB_SUCCESS;
  LST_DO_CODE(OB_UNIS_ENCODE,
      header_,
      data_macro_block_count_,
      nested_size_,
      nested_offset_,
      total_macro_block_count_,
      total_use_old_macro_block_count_,
      row_count_,
      occupy_size_,
      max_merged_trans_version_);

  if (has_multi_version_row_) {
    LST_DO_CODE(OB_UNIS_ENCODE,
      upper_trans_version_,
      filled_tx_scn_,
      contain_uncommitted_row_);
  } else {
    LST_DO_CODE(OB_UNIS_ENCODE, data_checksum_);
  }
  return ret;
}

OB_DEF_DESERIALIZE_SIMPLE(ObSSTableMetaCache)
{
  int ret = OB_SUCCESS;
  LST_DO_CODE(OB_UNIS_DECODE,
      header_,
      data_macro_block_count_,
      nested_size_,
      nested_offset_,
      total_macro_block_count_,
      total_use_old_macro_block_count_,
      row_count_,
      occupy_size_,
      max_merged_trans_version_);

  if (has_multi_version_row_) {
    LST_DO_CODE(OB_UNIS_DECODE,
      upper_trans_version_,
      filled_tx_scn_,
      contain_uncommitted_row_);
  } else {
    LST_DO_CODE(OB_UNIS_DECODE, data_checksum_);
  }
  return ret;
}

OB_DEF_SERIALIZE_SIZE_SIMPLE(ObSSTableMetaCache)
{
  int64_t len = 0;
  LST_DO_CODE(OB_UNIS_ADD_LEN,
      header_,
      data_macro_block_count_,
      nested_size_,
      nested_offset_,
      total_macro_block_count_,
      total_use_old_macro_block_count_,
      row_count_,
      occupy_size_,
      max_merged_trans_version_);

  if (has_multi_version_row_) {
    LST_DO_CODE(OB_UNIS_ADD_LEN,
      upper_trans_version_,
      filled_tx_scn_,
      contain_uncommitted_row_);
  } else {
    LST_DO_CODE(OB_UNIS_ADD_LEN, data_checksum_);
  }
  return len;
}

class SSTableBlockHold final
{
public:
  SSTableBlockHold() : physical_(storage_io::new_block_group()) {}
  ~SSTableBlockHold()
  {
    if (shared_bytes_ > 0) {
      if (auto *manager = server_service<ObSharedMacroBlockMgr>()) {
        // One charge comes from SSTable creation and one from the packed writer.
        for (int i = 0; i < 2; ++i) {
          const int ret = manager->free_block(shared_id_, shared_bytes_);
          if (ret != OB_SUCCESS) {
            LOG_ERROR_RET(ret, "failed to release SSTable shared block occupancy", K_(shared_id), K_(shared_bytes));
          }
        }
      }
    }
  }

  int hold(const storage_io::BlockOwner &block_file, rust::Slice<const storage_io::BlockMember> members)
  {
    return convert_block_status(block_file.hold_blocks(members, *physical_));
  }

  int track_shared_block(const MacroBlockId &id, int64_t bytes)
  {
    int ret = OB_SUCCESS;
    auto *manager = server_service<ObSharedMacroBlockMgr>();
    if (OB_UNLIKELY(bytes <= 0)) {
      ret = OB_INVALID_DATA;
    } else if (OB_ISNULL(manager)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(manager->add_block(id, bytes))) {
    } else {
      shared_id_ = id;
      shared_bytes_ = bytes;
    }
    return ret;
  }

private:
  rust::Box<storage_io::BlockGroupHandle> physical_;
  MacroBlockId shared_id_;
  int64_t shared_bytes_ = 0;
};

ObSSTable::ObSSTable()
  : addr_(),
    meta_cache_(),
    valid_for_reading_(false),
    is_tmp_sstable_(false),
    block_hold_(),
    meta_(nullptr)
{
#if defined(__x86_64__)
  static_assert(sizeof(ObSSTable) <= 272, "The size of ObSSTable will affect the meta memory manager, and the necessity of adding new fields needs to be considered.");
#endif
}

ObSSTable::~ObSSTable()
{
  reset();
}

int ObSSTable::init(
    const ObTabletCreateSSTableParam &param,
    common::ObArenaAllocator *allocator)
{
  if (OB_UNLIKELY(valid_for_reading_)) {
    return OB_STATE_NOT_MATCH;
  }
  if (OB_UNLIKELY(!param.is_valid()) || OB_ISNULL(allocator)) {
    return OB_INVALID_ARGUMENT;
  }
  if (OB_NOT_NULL(meta_)) {
    return OB_INIT_TWICE;
  }

  int ret = OB_SUCCESS;
  if (OB_FAIL(ObITable::init(param.table_key()))) {
  } else if (OB_FAIL(init_sstable_meta(param, allocator))) {
  } else if (FALSE_IT(addr_.set_mem_addr(0, sizeof(ObSSTable)))) {
  } else if (OB_FAIL(hold_blocks(param))) {
  } else if (param.is_ready_for_read() && OB_FAIL(check_valid_for_reading())) {
  } else if (OB_UNLIKELY(!(SSTABLE_READY_FOR_READ == meta_->get_basic_meta().status_
                        || SSTABLE_WRITE_BUILDING == meta_->get_basic_meta().status_))) {
    ret = OB_STATE_NOT_MATCH;
  }

  if (OB_FAIL(ret)) {
    reset();
  } else {
    is_tmp_sstable_ = true;
    if (!lib::is_log_reduction()) {
      FLOG_INFO("succeeded to init sstable", K(ret), KPC(this));
    }
  }
  return ret;
}

void ObSSTable::reset()
{
  block_hold_.reset();
  if (nullptr != meta_) {
    meta_->reset();
  }
  addr_.reset();
  meta_cache_.reset();
  meta_ = nullptr;
  valid_for_reading_ = false;
  is_tmp_sstable_ = false;
  ObITable::reset();
}

int ObSSTable::scan(
    const ObTableIterParam &param,
    ObTableAccessContext &context,
    const ObDatumRange &key_range,
    ObStoreRowIterator *&row_iter)
{
  int ret = OB_SUCCESS;

  if (OB_UNLIKELY(!is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(
      !param.is_valid()
      || !context.is_valid()
      || !key_range.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObStoreRowIterator *row_scanner = nullptr;
    if (context.query_flag_.is_whole_macro_scan()) {
      ALLOCATE_TABLE_STORE_ROW_IETRATOR(context,
          ObSSTableRowWholeScanner,
          row_scanner);
    } else if (is_multi_version_minor_sstable()) {
      ALLOCATE_TABLE_STORE_ROW_IETRATOR(context,
          ObSSTableMultiVersionRowScanner,
          row_scanner);
    } else {
      ALLOCATE_TABLE_STORE_ROW_IETRATOR(context,
          ObSSTableRowScanner<>,
          row_scanner);
    }

    if (OB_SUCC(ret)) {
      if (OB_ISNULL(row_scanner)) {
        ret = OB_ERR_UNEXPECTED;
        STORAGE_LOG(WARN, "unexpected error, row_scanner is nullptr", K(ret), KP(row_scanner));
      } else if (OB_FAIL(row_scanner->init(param, context, this, &key_range))) {
      }
    }

    if (OB_FAIL(ret)) {
      if (nullptr != row_scanner) {
        row_scanner->~ObStoreRowIterator();
        FREE_TABLE_STORE_ROW_IETRATOR(context, row_scanner);
        row_scanner = nullptr;
      }
    } else {
      row_iter = row_scanner;
    }
  }

  return ret;
}

int ObSSTable::get(
    const storage::ObTableIterParam &param,
    storage::ObTableAccessContext &context,
    const ObDatumRowkey &rowkey,
    ObStoreRowIterator *&row_iter)
{
  int ret = OB_SUCCESS;

  if (OB_UNLIKELY(!is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(
      !param.is_valid()
      || !context.is_valid()
      || !rowkey.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObStoreRowIterator *row_getter = nullptr;
    if (is_multi_version_minor_sstable()
        && (context.is_multi_version_read(get_upper_trans_version())
          || contain_uncommitted_row())) {
      ALLOCATE_TABLE_STORE_ROW_IETRATOR(context,
          ObSSTableMultiVersionRowGetter,
          row_getter);
    } else {
      ALLOCATE_TABLE_STORE_ROW_IETRATOR(context,
          ObSSTableRowGetter,
          row_getter);
    }

    if (OB_SUCC(ret)) {
      if (OB_ISNULL(row_getter)) {
        ret = OB_ERR_UNEXPECTED;
        STORAGE_LOG(WARN, "unexpected error, row_getter is nullptr", K(ret), KP(row_getter));
      } else if (OB_FAIL(row_getter->init(param, context, this, &rowkey))) {
      }
    }

    if (OB_FAIL(ret)) {
      if (nullptr != row_getter) {
        row_getter->~ObStoreRowIterator();
        FREE_TABLE_STORE_ROW_IETRATOR(context, row_getter);
        row_getter = nullptr;
      }
    } else {
      row_iter = row_getter;
    }
  }

  return ret;
}

int ObSSTable::multi_scan(
    const ObTableIterParam &param,
    ObTableAccessContext &context,
    const common::ObIArray<ObDatumRange> &ranges,
    ObStoreRowIterator *&row_iter)
{
  int ret = OB_SUCCESS;

  if (OB_UNLIKELY(!is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(
      !param.is_valid()
      || !context.is_valid()
      || 0 >= ranges.count())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    void *buf = nullptr;
    ObStoreRowIterator *row_scanner = nullptr;
    if (is_multi_version_minor_sstable()) {
      ALLOCATE_TABLE_STORE_ROW_IETRATOR(context,
          ObSSTableMultiVersionRowMultiScanner,
          row_scanner);
    } else {
      ALLOCATE_TABLE_STORE_ROW_IETRATOR(context,
          ObSSTableRowMultiScanner<>,
          row_scanner);
    }

    if (OB_SUCC(ret)) {
      if (OB_ISNULL(row_scanner)) {
        ret = OB_ERR_UNEXPECTED;
        STORAGE_LOG(WARN, "unexpected error, row_scanner is nullptr", K(ret), KP(row_scanner));
      } else if (OB_FAIL(row_scanner->init(param, context, this, &ranges))) {
      }
    }

    if (OB_FAIL(ret)) {
      if (nullptr != row_scanner) {
        row_scanner->~ObStoreRowIterator();
        FREE_TABLE_STORE_ROW_IETRATOR(context, row_scanner);
        row_scanner = nullptr;
      }
    } else {
      row_iter = row_scanner;
    }
  }

  return ret;
}

int ObSSTable::multi_get(
    const ObTableIterParam &param,
    ObTableAccessContext &context,
    const common::ObIArray<ObDatumRowkey> &rowkeys,
    ObStoreRowIterator *&row_iter)
{
  int ret = OB_SUCCESS;

  if (OB_UNLIKELY(!is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(
      !param.is_valid()
      || !context.is_valid()
      || 0 >= rowkeys.count())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < rowkeys.count(); ++i) {
      if (OB_UNLIKELY(!rowkeys.at(i).is_valid())) {
        ret = OB_INVALID_ARGUMENT;
      }
    }
    if (OB_SUCC(ret)) {
      void *buf = nullptr;
      ObStoreRowIterator *row_getter = nullptr;
      if (is_multi_version_minor_sstable()
          && (context.is_multi_version_read(get_upper_trans_version())
            || contain_uncommitted_row())) {
        ALLOCATE_TABLE_STORE_ROW_IETRATOR(context,
            ObSSTableMultiVersionRowMultiGetter,
            row_getter);
      } else {
        ALLOCATE_TABLE_STORE_ROW_IETRATOR(context,
            ObSSTableRowMultiGetter,
            row_getter);
      }

      if (OB_SUCC(ret)) {
        if (OB_ISNULL(row_getter)) {
          ret = OB_ERR_UNEXPECTED;
          STORAGE_LOG(WARN, "unexpected error, row_getter is nullptr", K(ret), KP(row_getter));
        } else if (OB_FAIL(row_getter->init(param, context, this, &rowkeys))) {
        }
      }

      if (OB_FAIL(ret)) {
        if (nullptr != row_getter) {
          row_getter->~ObStoreRowIterator();
          FREE_TABLE_STORE_ROW_IETRATOR(context, row_getter);
          row_getter = nullptr;
        }
      } else {
        row_iter = row_getter;
      }
    }
  }

  return ret;
}

int ObSSTable::scan_macro_block(
    const ObDatumRange &range,
    const ObITableReadInfo &rowkey_read_info,
    ObIAllocator &allocator,
    ObIMacroBlockIterator *&macro_block_iter,
    const bool is_reverse_scan,
    const bool need_record_micro_info,
    const bool need_scan_sec_meta)
{
  int ret = OB_SUCCESS;
  ObIMacroBlockIterator *iter = nullptr;
  void *buf = nullptr;
  if (OB_UNLIKELY(!is_valid())) {
    ret = OB_NOT_INIT;
  } else {
    if (need_scan_sec_meta) {
      if (OB_ISNULL(buf = allocator.alloc(sizeof(ObDualMacroMetaIterator)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_ISNULL(iter = new (buf) ObDualMacroMetaIterator())) {
        ret = OB_ERR_UNEXPECTED;
      }
    } else {
      if (OB_ISNULL(buf = allocator.alloc(sizeof(ObIndexBlockMacroIterator)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_ISNULL(iter = new (buf) ObIndexBlockMacroIterator())) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }

  if (OB_SUCC(ret)) {
    if (OB_FAIL(iter->open(
        *this, range, rowkey_read_info, allocator, is_reverse_scan, need_record_micro_info))) {
    }
  }

  if (OB_FAIL(ret)) {
    if (nullptr != iter) {
      iter->~ObIMacroBlockIterator();
    }
    if (nullptr != buf) {
      allocator.free(buf);
    }
  } else {
    macro_block_iter = iter;
  }
  return ret;
}


int ObSSTable::scan_secondary_meta(
    ObIAllocator &allocator,
    const ObDatumRange &query_range,
    const ObITableReadInfo &rowkey_read_info,
    const blocksstable::ObMacroBlockMetaType meta_type,
    blocksstable::ObSSTableSecMetaIterator *&meta_iter,
    const bool is_reverse_scan,
    const int64_t sample_step) const
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    void *buf = nullptr;
    ObSSTableSecMetaIterator *iter = nullptr;
    if (OB_ISNULL(buf = allocator.alloc(sizeof(ObSSTableSecMetaIterator)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_ISNULL(iter = new (buf) ObSSTableSecMetaIterator())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(iter->open(
        query_range, meta_type, *this, rowkey_read_info, allocator, is_reverse_scan, sample_step))) {
    } else {
      meta_iter = iter;
    }

    if (OB_FAIL(ret)) {
      if (OB_NOT_NULL(iter)) {
        iter->~ObSSTableSecMetaIterator();
      }
      if (OB_NOT_NULL(buf)) {
        allocator.free(buf);
      }
    }
  }
  return ret;
}

int ObSSTable::scan_index(
    const ObDatumRange &range,
    const ObSSTableIndexScanParam &scan_param,
    ObIAllocator &allocator,
    ObSSTableIndexScanner *&index_scanner)
{
  int ret = OB_SUCCESS;
  void *buf = nullptr;
  ObSSTableIndexScanner *iter = nullptr;
  if (OB_UNLIKELY(!is_valid())) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(buf = allocator.alloc(sizeof(ObSSTableIndexScanner)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_ISNULL(iter = new (buf) ObSSTableIndexScanner)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(iter->init(range, scan_param, *this, allocator))) {
  } else {
    index_scanner = iter;
  }

  if (OB_FAIL(ret)) {
    if (OB_NOT_NULL(iter)) {
      iter->~ObSSTableIndexScanner();
    }
    if (OB_NOT_NULL(buf)) {
      allocator.free(buf);
    }
  }

  return ret;
}

int ObSSTable::check_rows_locked(
    const bool check_exist,
    storage::ObTableAccessContext &context,
    share::SCN &max_trans_version,
    ObRowsInfo &rows_info)
{
  int ret = OB_SUCCESS;
  const ObDatumRowkey *sstable_endkey = nullptr;
  ObSSTableRowLockMultiChecker *multi_checker = nullptr;
  bool may_exist = true;
  const share::SCN snapshot_version = context.store_ctx_->mvcc_acc_ctx_.get_snapshot_version();
  if (OB_UNLIKELY(rows_info.all_rows_found())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(!is_valid())) {
    ret = OB_NOT_INIT;
  } else if (no_data_to_read() || (is_major_sstable() && !check_exist)) {
  } else if (!check_exist && get_upper_trans_version() <= snapshot_version.get_val_for_tx()) {
    if (max_trans_version.get_val_for_tx() < get_upper_trans_version()) {
      if (OB_FAIL(max_trans_version.convert_for_tx(get_upper_trans_version()))) {
      }
    }
  } else if (!rows_info.is_sorted() && OB_FAIL(rows_info.sort_keys())) {
  } else if (OB_FAIL(get_last_rowkey(sstable_endkey))) {
  } else if (OB_ISNULL(sstable_endkey)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(rows_info.check_min_rowkey_boundary(*sstable_endkey, may_exist))) {
  } else if (may_exist) {
    // TODO(hanling): Do we need to optimize for the mini/minor sstable which does not have uncommitted row?
    if (is_major_sstable()) {
      rows_info.set_all_rows_lock_checked(check_exist);
    }
    if (OB_FAIL(rows_info.refine_rowkeys())) {
    } else if (rows_info.all_rows_found()) {
    } else if (OB_FAIL(build_multi_row_lock_checker(rows_info, multi_checker))) {
    } else {
      if (OB_FAIL(multi_checker->check_row_locked(check_exist, snapshot_version))) {
      }
    }
    destroy_multi_row_lock_checker(rows_info, multi_checker);
  }
  return ret;
}

int ObSSTable::check_row_locked(
    const ObTableIterParam &param,
    const blocksstable::ObDatumRowkey &rowkey,
    ObTableAccessContext &context,
    ObStoreRowLockState &lock_state,
    bool check_exist)
{
  int ret = OB_SUCCESS;
  void *buf = nullptr;
  ObSSTableRowLockChecker *row_checker = nullptr;
  const ObDatumRowkey *sstable_endkey = nullptr;
  const blocksstable::ObStorageDatumUtils &datum_utils = param.get_read_info()->get_datum_utils();
  int cmp_ret = 0;
  lock_state.trans_version_ = SCN::min_scn();
  lock_state.is_locked_ = false;
  lock_state.lock_dml_flag_ = blocksstable::ObDmlFlag::DF_NOT_EXIST;
  if (OB_UNLIKELY(!is_valid())) {
    ret = OB_NOT_INIT;
  } else if (no_data_to_read()) {
  } else if (OB_FAIL(get_last_rowkey(sstable_endkey))) {
  } else if (OB_ISNULL(sstable_endkey)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(rowkey.compare(*sstable_endkey, datum_utils, cmp_ret))) {
  } else if (cmp_ret > 0) {
  } else if (!check_exist && !is_multi_version_minor_sstable()) {
    // return false if not multi version minor sstable
  } else if (!check_exist && get_upper_trans_version() <= context.store_ctx_->mvcc_acc_ctx_.get_snapshot_version().get_val_for_tx()) {
    // there is no lock at this sstable
    if (OB_FAIL(lock_state.trans_version_.convert_for_tx(get_upper_trans_version()))) {
    }
  } else {
    ObSSTableRowLockChecker row_checker;
    row_checker.set_iter_type(check_exist);
    share::SCN snapshot_version = context.store_ctx_->mvcc_acc_ctx_.get_snapshot_version();
    if (OB_FAIL(row_checker.init(param, context, this, &rowkey))) {
    } else if (OB_FAIL(row_checker.check_row_locked(check_exist, snapshot_version, lock_state))) {
    }
  }
  return ret;
}

int ObSSTable::set_upper_trans_version(
    common::ObArenaAllocator &allocator,
    const int64_t upper_trans_version)
{
  int ret = OB_SUCCESS;
  const int64_t old_val = meta_cache_.upper_trans_version_;
  // make sure meta_ is loaded, otherwise make meta and shell inconsistency.
  if (!is_loaded() && OB_FAIL(bypass_load_meta(allocator))) {
    LOG_ERROR("failed to load sstable meta", K(ret), K(key_));
  }
  if (OB_SUCC(ret) && is_loaded()) {
    (void) meta_->basic_meta_.set_upper_trans_version(upper_trans_version);
    (void) meta_cache_.set_upper_trans_version(upper_trans_version);
  }

  LOG_INFO("finish set upper trans version", K(ret), K(key_), K_(meta),
      K(old_val), K(upper_trans_version), K_(meta_cache));
  return ret;
}

int ObSSTable::set_addr(const ObMetaDiskAddr &addr)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!addr.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
    LOG_WARN("invalid meta disk address", K(ret), K(addr));
  } else {
    addr_ = addr;
  }
  return ret;
}

int ObSSTable::get_frozen_schema_version(int64_t &schema_version) const
{
  int ret = OB_SUCCESS;
  ObSSTableMetaHandle meta_handle;
  if (OB_UNLIKELY(!is_valid())) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(get_meta(meta_handle))) {
  } else {
    schema_version = meta_handle.get_sstable_meta().get_schema_version();
  }
  return ret;
}

int ObSSTable::get_last_rowkey(
    ObIAllocator &allocator,
    ObDatumRowkey &endkey)
{
  int ret = OB_SUCCESS;
  const ObDatumRowkey *last_rowkey;

  if (OB_FAIL(get_last_rowkey(last_rowkey))) {
  } else if (OB_ISNULL(last_rowkey)) {
    ret = OB_ERR_UNEXPECTED;
    STORAGE_LOG(WARN, "Unexpected null datum rowkey", K(ret));
  } else if (OB_FAIL(last_rowkey->deep_copy(endkey, allocator))) {
  }

  return ret;
}

int ObSSTable::deep_copy(ObIAllocator &allocator, ObSSTable *&dst) const
{
  int ret = OB_SUCCESS;
  const int64_t deep_copy_size = get_deep_copy_size();
  char *buf = nullptr;
  ObIStorageMetaObj *meta_obj = nullptr;
  if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(deep_copy_size)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(deep_copy(buf, deep_copy_size, meta_obj))) {
  } else {
    dst = static_cast<ObSSTable *>(meta_obj);
  }
  return ret;
}

int ObSSTable::deep_copy(char *buf, const int64_t buf_len, ObIStorageMetaObj *&value) const
{
  int ret = OB_SUCCESS;
  value = nullptr;
  const int64_t deep_copy_size = get_deep_copy_size();
  if (OB_ISNULL(buf) || OB_UNLIKELY(buf_len < deep_copy_size)) {
    ret = OB_INVALID_ARGUMENT;
#if defined(__aarch64__) || defined(__EMSCRIPTEN__)
  } else if (OB_UNLIKELY(0 != (reinterpret_cast<int64_t>(buf) % AARCH64_CP_BUF_ALIGN))) {
    ret = OB_ERR_UNEXPECTED;
#endif
  } else {
    ObSSTable *pvalue = new (buf) ObSSTable();
    int64_t pos = sizeof(ObSSTable);
    pvalue->key_ = key_;
    pvalue->addr_ = addr_;
    pvalue->block_file_ = block_file_;
    pvalue->meta_cache_ = meta_cache_;
    pvalue->valid_for_reading_ = valid_for_reading_;
    if (is_loaded()) {
      if (OB_FAIL(meta_->deep_copy(buf, buf_len, pos, pvalue->meta_))) {
      }
    }
    if (OB_SUCC(ret)) {
      value = static_cast<ObIStorageMetaObj *>(pvalue);
    }
  }
  return ret;
}

int ObSSTable::check_valid_for_reading()
{
  int ret = OB_SUCCESS;
  valid_for_reading_ = key_.is_valid()
                       && nullptr != meta_
                       && meta_->is_valid()
                       && (SSTABLE_READY_FOR_READ == meta_->get_basic_meta().status_
                           || SSTABLE_READY_FOR_REMOTE_PHYTSICAL_READ == meta_->get_basic_meta().status_
                           || SSTABLE_READY_FOR_REMOTE_LOGICAL_READ == meta_->get_basic_meta().status_);
  if (OB_UNLIKELY(!valid_for_reading_)) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObSSTable::serialize_full_table(char *buf, const int64_t buf_len, int64_t &pos) const
{
  int ret = OB_SUCCESS;
  ObSSTableMetaHandle meta_handle;
  ObSSTable::StatusForSerialize status;
  const int64_t old_pos = pos;

  if (OB_ISNULL(buf) || OB_UNLIKELY(buf_len <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(get_meta(meta_handle))) {
  } else if (OB_UNLIKELY(!is_valid()
      && SSTABLE_WRITE_BUILDING != meta_handle.get_sstable_meta().get_status())) {
    ret = OB_STATE_NOT_MATCH;
  } else if (FALSE_IT(status.set_with_meta())) {
  } else if (OB_FAIL(ObITable::serialize(buf, buf_len, pos))) {
  } else {
    OB_UNIS_ENCODE(status.payload_type_);
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(meta_handle.get_sstable_meta().serialize(buf, buf_len, pos))) {
    }
  }
  return ret;
}

int64_t ObSSTable::get_full_serialize_size() const
{
  int64_t len = 0;
  int ret = OB_SUCCESS;
  ObSSTableMetaHandle meta_handle;
  ObSSTable::StatusForSerialize status;
  int64_t sstable_meta_serialize_size = 0;

  if (OB_FAIL(get_meta(meta_handle))) {
  } else {
    sstable_meta_serialize_size = meta_handle.get_sstable_meta().get_serialize_size();
  }

  if (OB_SUCC(ret)) {
    status.set_with_meta();
    OB_UNIS_ADD_LEN(status.payload_type_);
    len += ObITable::get_serialize_size() + sstable_meta_serialize_size;
  } else {
    len = -1;
  }
  return len;
}


int ObSSTable::serialize(char *buf, const int64_t buf_len, int64_t &pos) const
{
  int ret = OB_SUCCESS;
  ObSSTableMetaHandle meta_handle;
  const int64_t old_pos = pos;

  if (OB_FAIL(get_meta(meta_handle))) {
  } else if (OB_UNLIKELY(!is_valid()
      && SSTABLE_WRITE_BUILDING != meta_handle.get_sstable_meta().get_status())) {
    ret = OB_STATE_NOT_MATCH;
  } else if (OB_ISNULL(buf) || OB_UNLIKELY(buf_len <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(!addr_.is_valid() || (!addr_.is_memory() && !addr_.is_block()))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObITable::serialize(buf, buf_len, pos))) {
  } else {
    ObSSTable::StatusForSerialize status;
    if (!addr_.is_memory()) {
      status.set_with_fixed_struct();
    } else {
      status.set_with_meta();
    }
    OB_UNIS_ENCODE(status.payload_type_);
    if (OB_FAIL(ret)) {
    } else if (status.with_fixed_struct() && OB_FAIL(serialize_fixed_struct(buf, buf_len, pos))) {
    } else if (status.with_meta() && OB_FAIL(meta_->serialize(buf, buf_len, pos))) {
    } else if (!lib::is_log_reduction()) {
      LOG_INFO("succeed to serialize sstable", K(status.payload_type_), KPC(this), K(lbt()));
    }
  }
  return ret;
}

int ObSSTable::deserialize(common::ObArenaAllocator &allocator,
                           const char *buf,
                           const int64_t data_len,
                           int64_t &pos)
{
  int ret = OB_SUCCESS;
  ObSSTable::StatusForSerialize status;
  int64_t orig_pos = pos;
  char *meta_buf = nullptr;
  if (OB_ISNULL(buf) || OB_UNLIKELY(data_len <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObITable::deserialize(buf, data_len, pos))) {
  } else {
    OB_UNIS_DECODE(status.payload_type_);
    if (OB_FAIL(ret)) {
    } else if (OB_UNLIKELY(!status.is_valid())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (status.with_fixed_struct() && OB_FAIL(deserialize_fixed_struct(buf, data_len, pos))) {
    } else if (status.with_meta()) {
      addr_.set_mem_addr(0, sizeof(ObSSTable));
      if (OB_ISNULL(meta_buf = static_cast<char *>(allocator.alloc(sizeof(ObSSTableMeta))))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (FALSE_IT(meta_ = new (meta_buf) ObSSTableMeta())) {
      } else if (OB_FAIL(meta_->deserialize(block_file(), allocator, buf, data_len, pos))) {
      } else if (OB_UNLIKELY(!meta_->is_valid())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(ObSSTableMetaCompactUtil::fix_filled_tx_scn_value_for_compact(key_, meta_->get_basic_meta().filled_tx_scn_))) {
      } else if (OB_FAIL(meta_->transform_root_block_extra_buf(allocator))) {
      } else if (OB_FAIL(check_valid_for_reading())) {
      } else if (OB_FAIL(meta_cache_.init(meta_, is_multi_version_table()))) {
      }
    } else {
      valid_for_reading_ = key_.is_valid();
    }
  }

  if (OB_SUCC(ret)) {
  } else {
    pos = orig_pos;
    reset();
  }
  return ret;
}

int64_t ObSSTable::get_serialize_size() const
{
  int ret = OB_SUCCESS;
  int64_t len = 0; // invalid
  int64_t sstable_meta_serialize_size = 0;
  int64_t fixed_struct_serialize_size = 0;
  ObSSTable::StatusForSerialize status;
  if (OB_UNLIKELY(!addr_.is_valid() || (!addr_.is_memory() && !addr_.is_block()))) {
    len = -1;
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("sstable's addr_ is invalid", K(ret), K(addr_), KPC(this));
  } else if (!addr_.is_memory()) {
    status.set_with_fixed_struct();
    fixed_struct_serialize_size = get_sstable_fix_serialize_size();
  } else {
    status.set_with_meta();
    sstable_meta_serialize_size = meta_->get_serialize_size();
  }
  if (OB_SUCC(ret)) {
    OB_UNIS_ADD_LEN(status.payload_type_);
    len += ObITable::get_serialize_size() + fixed_struct_serialize_size + sstable_meta_serialize_size;
  }
  return len;
}
int64_t ObSSTable::get_sstable_fix_serialize_payload_size() const
{
  int64_t len = 0;
  LST_DO_CODE(OB_UNIS_ADD_LEN,
      addr_,
      meta_cache_);
  return len;
}

int64_t ObSSTable::get_sstable_fix_serialize_size() const
{
  int64_t len = 0;
  const int64_t payload_size = get_sstable_fix_serialize_payload_size();
  LST_DO_CODE(OB_UNIS_ADD_LEN,
      SSTABLE_VERSION,
      payload_size,
      addr_,
      meta_cache_);
  return len;
}

int ObSSTable::serialize_fixed_struct(char *buf, const int64_t buf_len, int64_t &pos) const
{
  int ret = OB_SUCCESS;
  const int64_t len = get_sstable_fix_serialize_size();
  const int64_t payload_size = get_sstable_fix_serialize_payload_size();
  if (OB_ISNULL(buf) || OB_UNLIKELY(buf_len < 0 || pos + len > buf_len)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    LST_DO_CODE(OB_UNIS_ENCODE,
        SSTABLE_VERSION,
        payload_size,
        addr_,
        meta_cache_);
  }
  return ret;
}

int ObSSTable::deserialize_fixed_struct(const char *buf, const int64_t data_len, int64_t &pos)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(buf) || OB_UNLIKELY(data_len < 0 || data_len < pos)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    int64_t version = 0;
    int64_t payload_size = 0;
    int64_t payload_end = 0;
    OB_UNIS_DECODE(version);
    OB_UNIS_DECODE(payload_size);
    if (OB_FAIL(ret)) {
    } else if (OB_UNLIKELY(version != SSTABLE_VERSION)) {
      ret = OB_NOT_SUPPORTED;
    } else if (OB_UNLIKELY(payload_size < 0 || payload_size > data_len - pos)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (FALSE_IT(payload_end = pos + payload_size)) {
    } else {
      LST_DO_CODE(OB_UNIS_DECODE, addr_);
    }

    if (OB_FAIL(ret)) {
    } else {
      LST_DO_CODE(OB_UNIS_DECODE, meta_cache_);
    }

    if (OB_SUCC(ret)) {
      if (OB_UNLIKELY(!meta_cache_.is_valid() || pos != payload_end)) {
        ret = OB_NOT_SUPPORTED;
      } else if (FALSE_IT(valid_for_reading_ = key_.is_valid())) {
      } else if (OB_FAIL(ObSSTableMetaCompactUtil::fix_filled_tx_scn_value_for_compact(key_, meta_cache_.filled_tx_scn_))) {
      }
    }
  }
  return ret;
}

int ObSSTable::assign_meta(ObSSTableMeta *meta) {
  int ret = OB_SUCCESS;
  if (OB_ISNULL(meta) || OB_UNLIKELY(!meta->is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_NOT_NULL(meta_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (FALSE_IT(meta_ = meta)) {
  } else if (has_padding_meta_cache() && OB_FAIL(meta_cache_.init(meta_, is_multi_version_table()))) {
  } else if (OB_FAIL(check_valid_for_reading())) {
  }
  return ret;
}

void ObSSTable::inc_ref()
{
  if (is_tmp_sstable_) {
    ObITable::inc_ref();
  }
}

int64_t ObSSTable::dec_ref()
{
  int64_t cnt = -1;
  if (is_tmp_sstable_) {
    cnt = ObITable::dec_ref();
  }
  return cnt;
}

int64_t ObSSTable::get_ref() const
{
  int64_t cnt = 0;
  if (is_tmp_sstable_) {
    cnt = ObITable::get_ref();
  }
  return cnt;
}

int ObSSTable::hold_blocks(const ObTabletCreateSSTableParam &param)
{
  int ret = OB_SUCCESS;
  ObSEArray<storage_io::BlockMember, 16> members;
  const auto append = [&](const ObIArray<MacroBlockId> &ids, storage_io::BlockKind kind) {
    int result = OB_SUCCESS;
    for (int64_t i = 0; result == OB_SUCCESS && i < ids.count(); ++i) {
      const auto &id = ids.at(i);
      if (OB_UNLIKELY(!id.is_valid() || id.block_index() <= 0)) {
        result = OB_INVALID_DATA;
      } else {
        result = members.push_back({{static_cast<uint64_t>(id.block_index()), id.write_seq()}, kind});
      }
    }
    return result;
  };
  const bool shared = is_small_sstable() && get_data_macro_block_count() != 0;
  if (shared && OB_UNLIKELY(param.data_block_ids_.count() != 1 || get_data_macro_block_count() != 1)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(append(param.data_block_ids_, storage_io::BlockKind::Data))) {
  } else if (OB_FAIL(append(param.other_block_ids_, storage_io::BlockKind::Metadata))) {
  } else if (!members.empty()) {
    std::unique_ptr<SSTableBlockHold> hold(new (std::nothrow) SSTableBlockHold());
    if (!hold) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(hold->hold(block_file(), {members.get_data(), static_cast<size_t>(members.count())}))) {
    } else if (shared && OB_FAIL(hold->track_shared_block(param.data_block_ids_.at(0), get_macro_read_size()))) {
    }
    if (OB_SUCC(ret)) {
      block_hold_ = std::move(hold);
    }
  }
  return ret;
}

int ObSSTable::get_index_tree_root(
    blocksstable::ObMicroBlockData &index_data,
    const bool need_transform)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_valid())) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(no_data_to_read())) {
    index_data.reset();
    ret = OB_ENTRY_NOT_EXIST;
  } else if (OB_UNLIKELY(!is_loaded())) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("can not get index tree rot from an unloaded sstable", K(ret));
  } else if (OB_UNLIKELY(!meta_->get_root_info().get_addr().is_valid()
                      || !meta_->get_root_info().get_block_data().is_valid())) {
    ret = OB_STATE_NOT_MATCH;
  } else if (!need_transform || ObMicroBlockData::DDL_BLOCK_TREE == meta_->get_root_info().get_block_data().type_) {
    // do not need transform
    index_data = meta_->get_root_info().get_block_data();
  } else if (OB_NOT_NULL(meta_->get_root_info().get_block_data().get_extra_buf())) {
    // block is already transformed
    index_data = meta_->get_root_info().get_block_data();
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObSSTable::build_multi_row_lock_checker(
    ObRowsInfo &rows_info,
    ObSSTableRowLockMultiChecker *&iter)
{
  int ret = OB_SUCCESS;
  ObStoreRowIterator *tmp_iter = nullptr;
  ObTableAccessContext &context = rows_info.exist_helper_.table_access_context_;
  iter = nullptr;
  ALLOCATE_TABLE_STORE_ROW_IETRATOR(context, ObSSTableRowLockMultiChecker, tmp_iter);
  if (OB_SUCC(ret)) {
    if (OB_UNLIKELY(!rows_info.is_sorted())) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(tmp_iter->init(rows_info.exist_helper_.table_iter_param_, context, this, &rows_info))) {
    } else {
      iter = static_cast<ObSSTableRowLockMultiChecker *>(tmp_iter);
    }
  }
  if (OB_FAIL(ret) && OB_NOT_NULL(tmp_iter)) {
    tmp_iter->~ObStoreRowIterator();
    FREE_TABLE_STORE_ROW_IETRATOR(context, tmp_iter);
  }
  return ret;
}

void ObSSTable::destroy_multi_row_lock_checker(
    ObRowsInfo &rows_info,
    ObSSTableRowLockMultiChecker *iter)
{
  if (OB_NOT_NULL(iter)) {
    rows_info.return_exist_iter(iter);
    rows_info.exist_helper_.table_access_context_.allocator_->reuse();
  }
}

int ObSSTable::get_last_rowkey(const ObDatumRowkey *&sstable_endkey)
{
  int ret = OB_SUCCESS;
  ObMicroBlockData root_block;
  const ObIndexBlockDataHeader *idx_data_header = nullptr;
  if (is_empty()) {
    sstable_endkey = &ObDatumRowkey::MAX_ROWKEY;
  } else if (OB_FAIL(get_index_tree_root(root_block))) {
  } else {
    if (ObMicroBlockData::DDL_BLOCK_TREE == root_block.type_) {
      ObBlockMetaTree *block_meta_tree = reinterpret_cast<ObBlockMetaTree *>(const_cast<char *>(root_block.buf_));
      if (OB_ISNULL(block_meta_tree)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(block_meta_tree->get_last_rowkey(sstable_endkey))) {
      }
    } else {
      if (OB_ISNULL(idx_data_header = reinterpret_cast<const ObIndexBlockDataHeader *>(
          root_block.get_extra_buf()))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_UNLIKELY(!idx_data_header->is_valid())) {
        ret = OB_ERR_UNEXPECTED;
        LOG_WARN("Invalid index data header", KP(idx_data_header));
      } else if (OB_ISNULL(sstable_endkey = idx_data_header->rowkey_vector_->get_last_rowkey())) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }
  return ret;
}

int ObSSTable::persist_linked_block_if_need(
    ObArenaAllocator &allocator,
    ObObjectsWriteCtx &linked_block_write_ctx)
{
  int ret = OB_SUCCESS;
  const int64_t block_cnt_threshold = ObSSTableMacroInfo::BLOCK_CNT_THRESHOLD;
  if (OB_FAIL(!is_loaded())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!meta_->macro_info_.entry_id_.is_empty_list_entry()) {
    // linked block had been persisted
  } else if (is_small_sstable()) {
    // A small SSTable has exactly one nested data range; persisting its macro IDs
    // into another linked block only adds metadata and loses the compact layout.
  } else if (meta_->macro_info_.get_data_block_count() + meta_->macro_info_.get_other_block_count()
              < block_cnt_threshold) {
    // need not persist linked_block
  } else if (OB_FAIL(meta_->macro_info_.persist_block_ids(allocator,
                                                          linked_block_write_ctx))) {
  }
  return ret;
}

int ObSSTable::get_meta(
    ObSSTableMetaHandle &meta_handle,
    common::ObSafeArenaAllocator *allocator) const
{
  int ret = OB_SUCCESS;
  meta_handle.reset();
  if (is_loaded()) {
    if (OB_UNLIKELY(!meta_->is_valid())) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      meta_handle.meta_ = meta_;
      meta_handle.handle_.reset();
    }
  } else if (OB_UNLIKELY(!addr_.is_valid() || !addr_.is_block())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObStorageMetaCache &meta_cache = OB_STORE_CACHE.get_storage_meta_cache();
    const ObStorageMetaValue *value = nullptr;
    const ObSSTable *sstable_ptr = nullptr;
    ObStorageMetaKey meta_key(addr_);
    ObStorageMetaValue::MetaType meta_type = ObStorageMetaValue::MetaType::SSTABLE;
    const bool bypass_cache = nullptr != allocator;
    if (!bypass_cache) {
      if (OB_FAIL(meta_cache.get_meta(block_file(), meta_type, meta_key, meta_handle.handle_, nullptr))) {
      }
    } else if (OB_FAIL(meta_cache.bypass_get_meta(block_file(), meta_type, meta_key, *allocator, meta_handle.handle_))) {
    }
    if (FAILEDx(meta_handle.handle_.get_value(value))) {
    } else if (OB_ISNULL(value)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(value->get_sstable(sstable_ptr))) {
    } else if (OB_ISNULL(sstable_ptr)
        || OB_UNLIKELY(!sstable_ptr->is_valid())
        || OB_ISNULL(sstable_ptr->meta_)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      meta_handle.meta_ = sstable_ptr->meta_;
    }
  }
  return ret;
}


int ObSSTable::bypass_load_meta(common::ObArenaAllocator &allocator)
{
  int ret = OB_SUCCESS;
  if (is_loaded()) {
    if (OB_UNLIKELY(!meta_->is_valid())) {
      ret = OB_ERR_UNEXPECTED;
    }
  } else if (OB_UNLIKELY(!addr_.is_valid() || !addr_.is_block())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    common::ObSafeArenaAllocator safe_allocator(allocator);
    ObSSTableMetaHandle meta_handle;
    ObStorageMetaCache &meta_cache = OB_STORE_CACHE.get_storage_meta_cache();
    const ObStorageMetaValue *value = nullptr;
    ObSSTable *sstable_ptr = nullptr;
    ObStorageMetaKey meta_key(addr_);
    ObStorageMetaValue::MetaType meta_type = ObStorageMetaValue::MetaType::SSTABLE;
    if (OB_FAIL(meta_cache.bypass_get_meta(block_file(), meta_type, meta_key, safe_allocator, meta_handle.handle_))) {
    } else if (OB_FAIL(meta_handle.handle_.get_value(value))) {
    } else if (OB_ISNULL(value)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(value->get_sstable(sstable_ptr))) {
    } else if (OB_ISNULL(sstable_ptr)
        || OB_UNLIKELY(!sstable_ptr->is_valid())
        || OB_ISNULL(sstable_ptr->meta_)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      // move the owner of new created sstable meta in memory to this
      meta_ = sstable_ptr->meta_;
      sstable_ptr->meta_ = nullptr;
    }
  }
  return ret;
}

int ObSSTable::init_sstable_meta(
    const ObTabletCreateSSTableParam &param,
    common::ObArenaAllocator *allocator)
{
  int ret = OB_SUCCESS;
  if (OB_NOT_NULL(meta_)) {
    ret = OB_INIT_TWICE;
  } else {
    char *buf = static_cast<char *>(allocator->alloc(sizeof(ObSSTableMeta)));
    if (OB_ISNULL(buf)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (FALSE_IT(meta_ = new (buf) ObSSTableMeta())) {
    } else if (OB_FAIL(meta_->init(block_file(), param, *allocator))) {
    } else if (OB_FAIL(meta_->transform_root_block_extra_buf(*allocator))) {
    } else if (OB_FAIL(meta_cache_.init(meta_, is_multi_version_table()))) {
    }
  }
  return ret;
}

int ObSSTable::fill_column_ckm_array(ObIArray<int64_t> &column_checksums) const
{
  int ret = OB_SUCCESS;
  ObSSTableMetaHandle main_major_meta_hdl;
  if (OB_FAIL(get_meta(main_major_meta_hdl))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < main_major_meta_hdl.get_sstable_meta().get_col_checksum_cnt(); ++i) {
    if (OB_FAIL(column_checksums.push_back(main_major_meta_hdl.get_sstable_meta().get_col_checksum()[i]))) {
    }
  }
  return ret;
}

} // namespace blocksstable
} // namespace oceanbase
