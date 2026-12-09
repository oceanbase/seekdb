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

#include "storage/blocksstable/ob_storage_object_handle.h"
#include <new>
#include "ob_access_service.h"
#include <algorithm>

#include "data_plane/transaction/ob_tx_control.h"
#include "storage/tablelock/ob_table_lock_rpc_struct.h"
#include "share/rc/ob_server_runtime.h"
#include "share/io_request.h"
#include "storage/ob_tablet_stat_mgr.h"
#include "storage/ob_storage_schema.h"
#include "storage/ob_iter_cache.h"
#include "storage/access/ob_table_scan_iterator.h"
#include "storage/access/ob_dml_table_plan_access.h"
#include "storage/access/ob_store_row_iterator.h"
#include "storage/blocksstable/ob_sstable.h"
#include "storage/retrieval/ob_block_stat_iter.h"
#include "storage/tablet/ob_tablet_obj_load_helper.h"
#include "storage/truncate_info/ob_truncate_partition_filter.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "storage/tx_storage/ob_memstore_freezer.h"
#include "storage/ob_table_dml_param.h"
#include "storage/tablet/ob_tablet_create_delete_mds_user_data.h"
#include "storage/multi_data_source/mds_writer.h"
namespace oceanbase
{
using namespace common;
using namespace share;
namespace storage
{

namespace
{
ObTableScanIterator *alloc_table_scan_iterator()
{
  void *buffer = iter_alloc(
      ObIterCacheType::TABLE_SCAN_ITER, sizeof(ObTableScanIterator));
  return OB_ISNULL(buffer) ? nullptr : new (buffer) ObTableScanIterator();
}

void free_table_scan_iterator(ObTableScanIterator *iter)
{
  if (OB_NOT_NULL(iter)) {
    iter->~ObTableScanIterator();
    iter_free(ObIterCacheType::TABLE_SCAN_ITER, iter);
  }
}

}

void ObStoreCtxGuard::reset()
{
  static const int64_t WARN_TIME_US = 5 * 1000 * 1000;
  if (IS_INIT) {
    ls_ = nullptr;
    const int64_t guard_used_us = ObClockGenerator::getClock() - init_ts_;
    if (guard_used_us >= WARN_TIME_US) {
      LOG_WARN_RET(OB_ERR_TOO_MUCH_TIME, "guard used too much time", K(guard_used_us), K(lbt()));
    }
    ctx_.reset();
    is_inited_ = false;
  }
}

int ObStoreCtxGuard::init(ObLS *ls)
{
  int ret = OB_SUCCESS;
  if (IS_INIT) {
    ret = OB_INIT_TWICE;
  } else {
    ctx_.reset();
    ls_ = ls;
    is_inited_ = true;
    init_ts_ = ObClockGenerator::getClock();
  }
  return ret;
}

ObAccessService::ObAccessService()
  : is_inited_(false),
    ls_svr_(nullptr)
{}

ObAccessService::~ObAccessService()
{
  destroy();
}

int ObAccessService::init(
    ObLSService *ls_service, storage_io::BlockOwner &blocks)
{
  int ret = OB_SUCCESS;
  if (IS_INIT) {
    ret = OB_INIT_TWICE;
  } else if (OB_ISNULL(ls_service)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ls_svr_ = ls_service;
    blocks_ = &blocks;
    is_inited_ = true;
  }
  return ret;
}

void ObAccessService::destroy()
{
  if (IS_INIT) {
    ls_svr_ = nullptr;
    blocks_ = nullptr;
    is_inited_ = false;
  }
}

int ObAccessService::table_scan(
    ObVTableScanParam &vparam,
    ObNewRowIterator *&result)
{
  int ret = OB_SUCCESS;
  const common::ObTabletID &data_tablet_id = vparam.tablet_id_;
  ObTableScanIterator *iter = nullptr;
  ObTabletHandle tablet_handle;
  ObTableScanParam &param = static_cast<ObTableScanParam &>(vparam);
  NG_TRACE(storage_table_scan_begin);
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (!vparam.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_NOT_NULL(result)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("The result_ is already pointed to an valid object",
        K(ret), K(vparam), KPC(result), K(lbt()));
  } else if (OB_ISNULL(iter = alloc_table_scan_iterator())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (FALSE_IT(result = iter)) {
    // upper layer responsible for releasing iter object
  } else if (OB_FAIL(check_read_allowed_(data_tablet_id,
                                         param,
                                         tablet_handle,
                                         iter->get_ctx_guard()))) {
    if (OB_TABLET_NOT_EXIST != ret) {
    }
    // skip inner table, one key reason is to let tablet merge going
  } else if (OB_FAIL(iter->get_ctx_guard().get_ls()->get_tablet_svr()->table_scan(
                         tablet_handle, *iter, param))) {
    if (OB_TABLET_NOT_EXIST != ret) {
    }
  } else {
    NG_TRACE(storage_table_scan_end);
  }
  return ret;
}

int ObAccessService::probe_insert_base(
    const ObTabletID &tablet_id,
    const transaction::ObTxReadSnapshot &snapshot,
    const int64_t deadline_us,
    const ObIArray<blocksstable::ObDatumRowkey> &keys,
    const ObIArray<share::schema::ObColDesc> &columns,
    const bool unique_keys_reserved,
    ObTabletTableIterator &pinned,
    TabletPhysicalRead &physical_read,
    uint64_t &upper_version,
    uint64_t &physical_after, uint64_t &physical_through,
    ObIArray<uint8_t> &present,
    bool &needs_unique_key_reservation, const bool base_row_inserted)
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  const int64_t now = ObTimeUtility::current_time();
  int64_t version = 0;
  upper_version = 0;
  physical_after = 0;
  physical_through = 0;
  present.reuse();
  needs_unique_key_reservation = false;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (!tablet_id.is_valid() || tablet_id.is_ls_inner_tablet() || keys.empty()
      || !snapshot.is_valid() || snapshot.local_read_view() == nullptr) {
    ret = OB_INVALID_ARGUMENT;
  } else if (deadline_us <= now) {
    ret = OB_TIMEOUT;
  } else if (OB_FAIL(ls_svr_->get_ls(ls))) {
  } else if (FALSE_IT(version = snapshot.version().get_val_for_tx())) {
  } else if (OB_FAIL(ls->get_tablet_svr()->get_read_tables(
      tablet_id, deadline_us - now, version, INT64_MAX, pinned, false))) {
    const ObTablet *tablet = pinned.get_tablet();
    if (ret == OB_REPLICA_NOT_READABLE && tablet != nullptr) {
      ObArenaAllocator allocator("TxIndexSchema");
      ObStorageSchema *schema = nullptr;
      if (OB_FAIL(tablet->load_storage_schema(allocator, schema))) {
      } else {
        const auto type = schema->get_index_type();
        const bool ordinary = share::schema::is_index_support_empty_table_opt(type);
        const bool spatial = share::schema::ObSimpleTableSchemaV2::is_spatial_index(type);
        const bool unique = ordinary && share::schema::ObSimpleTableSchemaV2::is_unique_index(type);
        const bool fts_projection = type == share::schema::INDEX_TYPE_FTS_INDEX_LOCAL
            || type == share::schema::INDEX_TYPE_FTS_DOC_WORD_LOCAL
            || type == share::schema::INDEX_TYPE_ROWKEY_DOC_ID_LOCAL;
        // A unique multivalue key may already belong to a row in the
        // backfill snapshot. Wait for a readable major before checking it.
        const bool multivalue_projection = type == share::schema::INDEX_TYPE_NORMAL_MULTIVALUE_LOCAL;
        if ((ordinary && (!unique || unique_keys_reserved)) || spatial
            || fts_projection || multivalue_projection) {
          // Non-unique keys and rowkey-to-document mappings use the checked
          // base key. Full-text postings and document-word keys use the base
          // row's document ID. Unique keys may belong to another base row.
          ret = pinned.refresh_read_tables_from_tablet(INT64_MAX, true, false);
        } else {
          ret = OB_REPLICA_NOT_READABLE;
          needs_unique_key_reservation = unique;
        }
      }
      ObTabletObjLoadHelper::free(allocator, schema);
    }
  }
  if (OB_FAIL(ret)) {
  } else {
    struct PhysicalTable {
      ObITable *table;
      const ObForkTabletInfo *fork;
    };
    ObSEArray<PhysicalTable, 8> tables;
    ObSEArray<ObITable *, 8> selected_tables;
    const auto *forks = pinned.get_fork_infos();
    const auto fork_source = [forks](const ObTabletID &source) -> const ObForkTabletInfo * {
      if (forks != nullptr) {
        for (int64_t i = 0; i < forks->count(); ++i) {
          if (forks->at(i).get_fork_src_tablet_id() == source) {
            return &forks->at(i);
          }
        }
      }
      return nullptr;
    };
    const auto &meta = pinned.get_tablet()->get_tablet_meta();
    const auto &coverage = meta.transaction_row_coverage_;
    const bool has_coverage = meta.has_readable_transaction_row_coverage(true);
    bool covers_rust_rows = has_coverage && forks == nullptr;
    ObTableStoreIterator &iter = *pinned.table_iter();
    iter.resume();
    while (OB_SUCC(ret)) {
      ObITable *table = nullptr;
      if (OB_FAIL(iter.get_next(table))) {
      } else if (OB_ISNULL(table)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (table->is_memtable() && table->is_empty()) {
        continue;
      } else if (!table->is_sstable()) {
        ret = OB_NOT_SUPPORTED;
      } else {
        const bool empty = table->no_data_to_read();
        const auto &sstable = static_cast<const blocksstable::ObSSTable &>(*table);
        // An unresolved row is a Rust write. Its sentinel version cannot bound
        // independent writes; those are recorded by the ordinary committed rows.
        const int64_t upper = empty && !table->is_major_sstable() ? 0
            : sstable.contain_uncommitted_row() ? sstable.get_max_merged_trans_version()
            : sstable.get_physical_write_upper();
        const auto *fork = fork_source(table->get_key().get_tablet_id());
        const bool covered = fork == nullptr && has_coverage
            && (table->is_major_sstable() || table->is_minor_sstable())
            && upper >= 0 && static_cast<uint64_t>(upper) <= coverage.through_version_;
        covers_rust_rows = covers_rust_rows && covered;
        const int64_t independent_upper = fork != nullptr ? fork->get_fork_snapshot_version()
            : covered ? static_cast<int64_t>(coverage.from_version_) : upper;
        if (independent_upper < 0 || independent_upper > version) {
          ret = OB_NOT_SUPPORTED;
        } else if (covers_rust_rows && OB_FAIL(selected_tables.push_back(table))) {
        } else {
          upper_version = MAX(upper_version, static_cast<uint64_t>(independent_upper));
          if (!empty) {
            ret = tables.push_back({table, fork});
          }
        }
      }
    }
    if (ret == OB_ITER_END) {
      ret = OB_SUCCESS;
    }
    const auto &read_info = pinned.get_tablet()->get_rowkey_read_info();
    const auto &key_columns = read_info.get_columns_desc();
    const int64_t key_count = read_info.get_schema_rowkey_count();
    if (OB_SUCC(ret) && (key_count <= 0 || key_count > columns.count() || key_count > key_columns.count())) {
      ret = OB_NOT_SUPPORTED;
    }
    // Point keys are positional. The tablet descriptors carry storage ordinals,
    // while the DAS descriptors carry logical column IDs.
    ObSEArray<int64_t, 4> widened_key_columns;
    for (int64_t i = 0; OB_SUCC(ret) && i < key_count; ++i) {
      const auto &logical = columns.at(i);
      const auto &physical = key_columns.at(i);
      const auto change = classify_storage_key_type_change(physical.col_type_, logical.col_type_);
      if (logical.col_order_ != ObOrderType::ASC || physical.col_order_ != ObOrderType::ASC) {
        ret = OB_NOT_SUPPORTED;
      } else if (change == StorageKeyTypeChange::SAME) {
      } else if (change != StorageKeyTypeChange::INTEGER_WIDENING) {
        ret = OB_NOT_SUPPORTED;
      } else if (OB_FAIL(widened_key_columns.push_back(i))) {
      }
    }
    constexpr uint8_t unresolved = 2;
    ObSEArray<blocksstable::ObDatumRowkey, 16> physical_keys;
    ObSEArray<int64_t, 16> original_positions;
    for (int64_t k = 0; OB_SUCC(ret) && k < keys.count(); ++k) {
      const auto &key = keys.at(k);
      if (!key.is_valid() || key.get_datum_cnt() != key_count) {
        ret = OB_INVALID_ARGUMENT;
      } else {
        bool fits_physical_key = true;
        for (int64_t i = 0; OB_SUCC(ret) && fits_physical_key && i < widened_key_columns.count(); ++i) {
          const int64_t column = widened_key_columns.at(i);
          const auto &datum = key.get_datum(column);
          const auto &meta = key_columns.at(column).col_type_;
          const auto type = meta.get_type();
          if (datum.is_null()) {
          } else if (datum.is_ext() || datum.len_ != sizeof(uint64_t) || datum.ptr_ == nullptr) {
            ret = OB_INVALID_ARGUMENT;
          } else if (meta.is_unsigned_integer()) {
            uint64_t value = 0;
            MEMCPY(&value, datum.ptr_, sizeof(value));
            fits_physical_key = value <= UINT_MAX_VAL[type];
          } else {
            int64_t value = 0;
            MEMCPY(&value, datum.ptr_, sizeof(value));
            fits_physical_key = value >= INT_MIN_VAL[type] && value <= INT_MAX_VAL[type];
          }
        }
        // Integer datums keep their encoding when widened. Values in the
        // physical column's range can be used directly as lookup keys.
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(present.push_back(fits_physical_key ? unresolved : 0))) {
        } else if (fits_physical_key && !widened_key_columns.empty()) {
          if (OB_FAIL(physical_keys.push_back(key))) {
          } else if (OB_FAIL(original_positions.push_back(k))) {
          }
        }
      }
    }
    const ObIArray<blocksstable::ObDatumRowkey> &lookup_keys = widened_key_columns.empty() ? keys : physical_keys;
    ObStoreCtx store_ctx;
    ObArenaAllocator allocator("TxInsertBase");
    ObTableAccessContext access_ctx;
    ObTableIterParam param;
    ObQueryFlag flags;
    flags.set_not_use_row_cache();
    store_ctx.ls_ = ls;
    store_ctx.tablet_id_ = tablet_id;
    store_ctx.timeout_ = deadline_us;
    param.tablet_id_ = tablet_id;
    param.read_info_ = &read_info;
    param.rowkey_read_info_ = &read_info;
    param.set_tablet_handle(pinned.get_tablet_handle_ptr());
    const ObVersionRange range(0, version);
    auto &tablet = *pinned.get_tablet();
    const int64_t major = MAX(tablet.get_last_major_snapshot_version(), 0);
    // An older Rust snapshot can use a major whose physical writes precede it.
    const ObVersionRange truncate_range(major <= version ? major : 0, version);
    bool has_truncate_flag = false;
    bool may_have_truncate_info = false;
    tablet.check_truncate_info_state(truncate_range, has_truncate_flag, may_have_truncate_info);
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(store_ctx.init_committed_sstable_read(snapshot.version(), deadline_us))) {
    } else if (OB_FAIL(access_ctx.init(flags, store_ctx, allocator, range))) {
    }
    ObTableReadInfo full_projection;
    const bool needs_truncate_filter = has_truncate_flag || may_have_truncate_info;
    if (OB_SUCC(ret) && needs_truncate_filter) {
      // A truncate filter needs the original partition columns and the MVCC version.
      ObStorageSchema *schema = nullptr;
      ObSEArray<share::schema::ObColDesc, 16> full_columns;
      ObSEArray<int32_t, 16> column_indices;
      int64_t column_count = 0;
      if (OB_FAIL(tablet.load_storage_schema(allocator, schema))) {
      } else if (OB_FAIL(schema->get_multi_version_column_descs(full_columns))) {
      } else if (OB_FAIL(schema->get_store_column_count(column_count, true))) {
      } else {
        for (int64_t i = 0; OB_SUCC(ret) && i < full_columns.count(); ++i) {
          const int32_t index = i < key_count ? i : i < key_count + 2 ? -1 : i - 2;
          ret = column_indices.push_back(index);
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(full_projection.init(allocator, column_count, key_count,
          full_columns, &column_indices))) {
      } else if (OB_FAIL(ObTruncatePartitionFilterFactory::build_truncate_partition_filter(
          tablet, full_projection.get_columns_desc(), nullptr, truncate_range, &allocator,
          access_ctx.truncate_part_filter_))) {
      } else if (access_ctx.truncate_part_filter_ != nullptr
          && access_ctx.truncate_part_filter_->is_valid_filter()) {
        param.read_info_ = &full_projection;
      }
      ObTabletObjLoadHelper::free(allocator, schema);
    }
    // A successful truncate check with an empty filter also certifies
    // physical presence. Only an active filter needs the full projection.
    const auto proof = OB_SUCC(ret) && covers_rust_rows
        ? pinned.certify_transaction_rows(selected_tables, true /* applies_truncate_filter */)
        : TransactionRowCoverage{};
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(physical_read.open(*snapshot.local_read_view(), tablet_id, pinned, proof))) {
    } else {
      access_ctx.pending_row_read_ = physical_read.lease();
      if (proof.is_valid() && proof.from_version_ < static_cast<uint64_t>(version)) {
        physical_after = proof.from_version_;
        physical_through = MIN(proof.through_version_, static_cast<uint64_t>(version));
      }
      // A normal local index includes the base primary key. Its physical
      // presence is immaterial after the base insert validated that key.
      // Keep the snapshot coverage and the native writer conflict checks.
      int64_t need_lookup = base_row_inserted && forks == nullptr && !needs_truncate_filter
          ? 0 : lookup_keys.count();
      // The table store returns the base first, followed by newer SSTables.
      // A delete resolves the key as absent without consulting older tables.
      for (int64_t t = tables.count(); OB_SUCC(ret) && t > 0 && need_lookup > 0; --t) {
        ObStoreRowIterator *rows = nullptr;
        const auto &physical = tables.at(t - 1);
        if (lookup_keys.count() == 1 && physical.fork == nullptr
            && static_cast<blocksstable::ObSSTable *>(physical.table)->is_after_last_rowkey(
                   lookup_keys.at(0), read_info.get_datum_utils())) {
          continue;
        }
        ObStoreCtx fork_store;
        ObTableAccessContext fork_access;
        ObTableAccessContext *physical_access = &access_ctx;
        if (physical.fork != nullptr) {
          share::SCN fork_version;
          fork_store.ls_ = ls;
          fork_store.tablet_id_ = physical.fork->get_fork_src_tablet_id();
          fork_store.timeout_ = deadline_us;
          if (OB_FAIL(fork_version.convert_for_tx(physical.fork->get_fork_snapshot_version()))) {
          } else if (OB_FAIL(fork_store.init_committed_sstable_read(fork_version, deadline_us))) {
          } else if (OB_FAIL(fork_access.init_for_fork(access_ctx, &fork_store, *physical.fork))) {
          } else {
            physical_access = &fork_access;
          }
        }
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(physical.table->multi_get(param, *physical_access, lookup_keys, rows))) {
        } else {
          for (int64_t k = 0; OB_SUCC(ret) && k < lookup_keys.count(); ++k) {
            const blocksstable::ObDatumRow *row = nullptr;
            const int64_t original = widened_key_columns.empty() ? k : original_positions.at(k);
            if (OB_FAIL(rows->get_next_row(row))) {
              if (ret == OB_ITER_END) {
                ret = OB_ERR_UNEXPECTED;
              }
            } else if (OB_ISNULL(row) || row->scan_index_ != k || !row->row_flag_.is_valid()) {
              ret = OB_ERR_UNEXPECTED;
            } else if (present.at(original) == unresolved && !row->row_flag_.is_not_exist()) {
              bool filtered = false;
              auto *filter = physical_access->truncate_part_filter_;
              if (row->row_flag_.is_exist_without_delete() && filter != nullptr
                  && OB_FAIL(filter->filter(*row, filtered, true, true))) {
              } else {
                present.at(original) = row->row_flag_.is_exist_without_delete() && !filtered ? 1 : 0;
                --need_lookup;
              }
            }
          }
        }
        if (rows != nullptr) {
          rows->~ObStoreRowIterator();
          allocator.free(rows);
        }
      }
    }
    if (OB_SUCC(ret)) {
      for (int64_t k = 0; k < present.count(); ++k) {
        if (present.at(k) == unresolved) {
          present.at(k) = 0;
        }
      }
    }
  }

  if (OB_FAIL(ret)) {
    physical_read.reset();
    pinned.reset();
    present.reuse();
    upper_version = 0;
    physical_after = 0;
    physical_through = 0;
  }
  return ret;
}

int ObAccessService::table_rescan(
    ObVTableScanParam &vparam,
    ObNewRowIterator *result)
{
  int ret = OB_SUCCESS;
  ObTableScanParam &param = static_cast<ObTableScanParam &>(vparam);
  ObTabletHandle tablet_handle;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(result) || OB_UNLIKELY(!vparam.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(ObNewRowIterator::ObTableScanIterator != result->get_type())) {
    ret = OB_NOT_SUPPORTED;
  } else if (!param.need_switch_param_) {
    if (OB_FAIL(static_cast<ObTableScanIterator*>(result)->rescan(param))) {
    }
  } else {
    ObTableScanIterator *iter =  static_cast<ObTableScanIterator*>(result);
    const common::ObTabletID &data_tablet_id = vparam.tablet_id_;
    NG_TRACE(storage_table_scan_begin);
    if (OB_FAIL(check_read_allowed_(data_tablet_id,
                                    param, /*scan_param*/
                                    tablet_handle,
                                    iter->get_ctx_guard()))) {
      if (OB_TABLET_NOT_EXIST != ret) {
      }
    // skip inner table, one key reason is to let tablet merge going
    } else if (OB_FAIL(iter->get_ctx_guard().get_ls()->get_tablet_svr()->table_rescan(
                           tablet_handle, param, result))) {
      if (OB_TABLET_NOT_EXIST != ret) {
      }
    } else {
      NG_TRACE(storage_table_scan_end);
    }
  }
  return ret;
}

int ObAccessService::table_advance_scan(ObVTableScanParam &vparam, ObNewRowIterator *result)
{
  int ret = OB_SUCCESS;
  ObTableScanParam &param = static_cast<ObTableScanParam &>(vparam);
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(result) || OB_UNLIKELY(!vparam.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(ObNewRowIterator::ObTableScanIterator != result->get_type())) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(static_cast<ObTableScanIterator*>(result)->advance_scan(param))) {
  } else {
  }
  return ret;
}

int ObAccessService::construct_store_ctx_other_variables_(
    ObLS &ls,
    const common::ObTabletID &tablet_id,
    const int64_t timeout,
    const share::SCN &snapshot,
    ObTabletHandle &tablet_handle,
    ObStoreCtxGuard &ctx_guard)
{
  int ret = OB_SUCCESS;
  ObLSTabletService *tablet_service = ls.get_tablet_svr();
  if (OB_FAIL(tablet_service->get_tablet_with_timeout(
      tablet_id, tablet_handle, timeout, ObMDSGetTabletMode::READ_READABLE_COMMITED, snapshot))) {
  }
  return ret;
}
/*
 * check_read_allowed - check replica can serve transactional read
 *
 * if replica can serve read, store_ctx will be prepared
 */
int ObAccessService::check_read_allowed_(
    const common::ObTabletID &tablet_id,
    const ObTableScanParam &scan_param,
    ObTabletHandle &tablet_handle,
    ObStoreCtxGuard &ctx_guard)
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  const auto &snapshot = scan_param.snapshot_;
  if (OB_FAIL(ls_svr_->get_ls(ls))) {
  } else if (OB_FAIL(ctx_guard.init(ls))) {
  } else if (snapshot.local_read_view() == nullptr) {
    ret = OB_NOT_INIT;
  } else if (scan_param.scan_flag_.is_read_latest()
             || (scan_param.fb_snapshot_.is_valid() && scan_param.fb_snapshot_ != snapshot.version())
             || scan_param.is_for_foreign_check_ || scan_param.is_mds_query_
             || scan_param.scan_flag_.is_snapshot_opt() || scan_param.scan_flag_.iter_uncommitted_row()
             || scan_param.frozen_version_ != -1 || scan_param.sample_info_.is_ddl_block_sample()
             || snapshot.is_special() || snapshot.read_elr()) {
    ret = OB_NOT_SUPPORTED;
  } else {
    ObStoreCtx &ctx = ctx_guard.get_store_ctx();
    ctx.ls_ = ls;
    ctx.timeout_ = scan_param.timeout_;
    ctx.tablet_id_ = tablet_id;
    if (OB_FAIL(ctx.init_committed_sstable_read(snapshot.version(), ctx.timeout_))) {
    } else if (OB_FAIL(construct_store_ctx_other_variables_(
        *ls, tablet_id, ctx.timeout_, ctx.get_snapshot_version(), tablet_handle, ctx_guard))) {
      if (OB_SNAPSHOT_DISCARDED == ret && scan_param.fb_snapshot_.is_valid()) {
        ret = OB_TABLE_DEFINITION_CHANGED;
      }
    }
  }
  return ret;
}

int ObAccessService::count_tablet_rows(const ObTableScanParam &param, int64_t &rows)
{
  int ret = OB_SUCCESS;
  ObTabletHandle tablet_handle;
  ObStoreCtxGuard ctx_guard;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (param.snapshot_.local_read_view() == nullptr) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(check_read_allowed_(param.tablet_id_, param, tablet_handle, ctx_guard))) {
  } else {
    ret = ctx_guard.get_ls()->get_tablet_svr()->count_tablet_rows(tablet_handle, param.snapshot_, rows);
  }
  return ret;
}

int ObAccessService::estimate_row_count(
    const ObTableScanParam &param,
    const ObTableScanRange &scan_range,
    const int64_t timeout_us,
    common::ObIArray<ObEstRowCountRecord> &est_records,
    int64_t &logical_row_count,
    int64_t &physical_row_count,
    bool *lower_bound) const
{
  int ret = OB_SUCCESS;
  ObLS *tenant_ls = nullptr;
  if (IS_NOT_INIT) {
    ret = OB_ERROR;
  } else if (OB_UNLIKELY(!param.is_estimate_valid() || !scan_range.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ls_svr_->get_ls(tenant_ls))) {
  } else if (OB_FAIL(tenant_ls->get_tablet_svr()->estimate_row_count(
      param, scan_range, timeout_us, est_records,
      logical_row_count, physical_row_count, lower_bound))) {
    if (OB_TABLET_NOT_EXIST != ret) {
    }
  }
  return ret;
}

int ObAccessService::estimate_row_count_for_batch(
    ObTableScanParam &param,
    const common::ObSimpleBatch &batch,
    common::ObIAllocator &allocator,
    const int64_t timeout_us,
    common::ObIArray<common::ObEstRowCountRecord> &est_records,
    int64_t &logical_row_count,
    int64_t &physical_row_count,
    bool &lower_bound) const
{
  int ret = OB_SUCCESS;
  ObTableScanRange scan_range;
  if (OB_FAIL(scan_range.init(param, batch, allocator))) {
  } else if (OB_FAIL(estimate_row_count(
                 param, scan_range, timeout_us, est_records,
                 logical_row_count, physical_row_count, &lower_bound))) {
  }
  return ret;
}

int ObAccessService::estimate_block_count_and_row_count(
    const common::ObTabletID &tablet_id,
    const int64_t timeout_us,
    int64_t &macro_block_count,
    int64_t &micro_block_count,
    int64_t &sstable_row_count,
    int64_t &memtable_row_count) const
{
  int ret = OB_SUCCESS;
  ObLS *tenant_ls = nullptr;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ls_svr_->get_ls(tenant_ls))) {
  } else if (OB_FAIL(tenant_ls->get_tablet_svr()->estimate_block_count_and_row_count(
      tablet_id, timeout_us,
      macro_block_count, micro_block_count,
      sstable_row_count, memtable_row_count))) {
  }
  return ret;
}

int ObAccessService::get_latest_tablet_row_count_delta(
    const common::ObTabletID &tablet_id,
    int64_t &row_count_delta) const
{
  int ret = OB_SUCCESS;
  row_count_delta = 0;
  ObTabletStatMgr *stat_mgr = ::oceanbase::share::server_service<::oceanbase::storage::ObTabletStatMgr>();
  ObTabletStat tablet_stat;
  ObTabletStat unused_tablet_stat;
  share::schema::ObTableModeFlag unused_mode;
  if (OB_NOT_NULL(stat_mgr)
      && OB_FAIL(stat_mgr->get_latest_tablet_stat(
          tablet_id, tablet_stat, unused_tablet_stat, unused_mode))) {
    if (OB_HASH_NOT_EXIST != ret) {
      STORAGE_LOG(WARN, "failed to get latest tablet stat",
          K(ret), K(tablet_id));
    }
  } else if (OB_NOT_NULL(stat_mgr)) {
    row_count_delta =
        tablet_stat.insert_row_cnt_ - tablet_stat.delete_row_cnt_;
  }
  return ret;
}

int ObAccessService::run_io_benchmark(
    int64_t &disk_random_read_speed,
    int64_t &disk_sequential_read_speed) const
{
  int ret = OB_SUCCESS;
  disk_random_read_speed = 0;
  disk_sequential_read_speed = 0;
  const int64_t load_size = 16 * 1024;
  int64_t io_count = 0;
  int64_t rt_us = 0;
  int64_t data_size = 0;
  ObIOFlag descriptor;
  ObIOHandle io_handle;
  ObSEArray<blocksstable::ObStorageObjectHandle, 16> block_handles;

  descriptor.set_sys_module_id(ObIOModule::CALIBRATION_IO);

  const double min_free_space_percentage = 0.1;
  const int64_t min_calibration_block_count =
      1024L * 1024L * 1024L / OB_DEFAULT_MACRO_BLOCK_SIZE;
  const int64_t max_calibration_block_count =
      20LL * 1024LL * 1024LL * 1024LL / OB_DEFAULT_MACRO_BLOCK_SIZE;
  if (blocks_ == nullptr) { return OB_NOT_INIT; }
  storage_io::BlockStats stats{};
  const bool has_stats = common::convert_block_status(blocks_->block_stats(stats)) == OB_SUCCESS;
  const int64_t free_block_count = has_stats ? stats.free_blocks : 0;
  const int64_t total_block_count = has_stats ? stats.total_blocks : 0;
  const auto read_block = [&](const blocksstable::MacroBlockId &id, int64_t offset, int64_t size) {
    const auto request = common::make_request_options(
        descriptor, storage_io::RequestMode::Read, offset, size, MAX_IO_WAIT_TIME_MS);
    return common::accept_io_request(blocks_->submit_block(
        {static_cast<uint64_t>(id.block_index()), id.write_seq()}, request, {}, nullptr), io_handle);
  };
  int64_t benchmark_block_count = free_block_count * 0.2;
  const int64_t max_random_read_offset =
      OB_DEFAULT_MACRO_BLOCK_SIZE - load_size;

  if (free_block_count <= min_calibration_block_count
      || 1.0 * free_block_count / total_block_count
             < min_free_space_percentage) {
    ret = OB_SERVER_OUTOF_DISK_SPACE;
    STORAGE_LOG(WARN, "out of space", K(ret),
        K(free_block_count), K(total_block_count));
  } else {
    benchmark_block_count =
        min(benchmark_block_count, max_calibration_block_count);
    benchmark_block_count =
        max(benchmark_block_count, min_calibration_block_count);
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < benchmark_block_count; ++i) {
    blocksstable::ObStorageObjectHandle block_handle;
    if (OB_FAIL(block_handle.allocate(*blocks_))) {
    } else if (OB_FAIL(block_handles.push_back(block_handle))) {
    }
  }

  while (OB_SUCC(ret) && io_count < 100) {
    io_handle.reset();
    const int64_t block_idx =
        ObRandom::rand(benchmark_block_count / 2,
                       benchmark_block_count - 1);
    const int64_t offset = ObRandom::rand(0, max_random_read_offset);
    const int64_t begin_ts = ObTimeUtility::fast_current_time();
    if (OB_FAIL(read_block(block_handles[block_idx].get_macro_id(), offset, load_size))) {
    } else if (OB_FAIL(io_handle.wait())) {
    } else {
      ++io_count;
      rt_us += ObTimeUtility::fast_current_time() - begin_ts;
      data_size += io_handle.get_data_size();
    }
  }
  if (OB_SUCC(ret)) {
    rt_us = max(rt_us, static_cast<int64_t>(1));
    disk_random_read_speed = data_size / rt_us;
  }

  io_count = 0;
  rt_us = 0;
  data_size = 0;
  while (OB_SUCC(ret)
         && io_count < 100
         && io_count < benchmark_block_count / 2) {
    io_handle.reset();
    const int64_t block_idx = io_count;
    const int64_t begin_ts = ObTimeUtility::fast_current_time();
    if (OB_FAIL(read_block(block_handles[block_idx].get_macro_id(), 0, OB_DEFAULT_MACRO_BLOCK_SIZE))) {
    } else if (OB_FAIL(io_handle.wait())) {
    } else {
      ++io_count;
      rt_us += ObTimeUtility::fast_current_time() - begin_ts;
      data_size += io_handle.get_data_size();
    }
  }
  if (OB_SUCC(ret)) {
    rt_us = max(rt_us, static_cast<int64_t>(1));
    disk_sequential_read_speed = data_size / rt_us;
  }
  return ret;
}

int ObAccessService::get_multi_ranges_cost(
    const common::ObTabletID &tablet_id,
    const int64_t timeout_us,
    const common::ObIArray<common::ObStoreRange> &ranges,
    int64_t &total_size)
{
  int ret = OB_SUCCESS;
  ObLS *tenant_ls = nullptr;
  ObLSTabletService *tablet_service = nullptr;
  if (IS_NOT_INIT) {
    ret = OB_ERROR;
  } else if (OB_UNLIKELY(!tablet_id.is_valid())
      || OB_UNLIKELY(ranges.empty())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ls_svr_->get_ls(tenant_ls))) {
  } else if (OB_ISNULL(tablet_service = tenant_ls->get_tablet_svr())) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("tablet service should not be null", K(ret));
  } else if (OB_FAIL(tablet_service->get_multi_ranges_cost(tablet_id, timeout_us, ranges, total_size))) {
  }
  return ret;
}

int ObAccessService::reuse_scan_iter(const bool switch_param, ObNewRowIterator *iter)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(iter)) {
    //do nothing
  } else if (iter->get_type() == ObNewRowIterator::ObTableScanIterator) {
    ObTableScanIterator *scan_iter = static_cast<ObTableScanIterator*>(iter);
    if (OB_LIKELY(!switch_param)) {
      scan_iter->reuse();
    } else {
      scan_iter->reset_for_switch();
    }
  } else {
    ret = OB_NOT_SUPPORTED;
  }
  return ret;
}

int ObAccessService::revert_scan_iter(ObNewRowIterator *iter)
{
  int ret = OB_SUCCESS;
  NG_TRACE(S_revert_iter_begin);
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(iter)) {
    //do nothing
  } else if (iter->get_type() == ObNewRowIterator::ObTableScanIterator) {
    ObTableScanIterator *table_scan_iter = nullptr;
    table_scan_iter = static_cast<ObTableScanIterator *>(iter);
    free_table_scan_iterator(table_scan_iter);
  } else {
    iter->~ObNewRowIterator();
  }
  iter = nullptr;
  NG_TRACE(S_revert_iter_end);
  return ret;
}

int ObAccessService::split_multi_ranges(
    const common::ObTabletID &tablet_id,
    const int64_t timeout_us,
    const ObIArray<ObStoreRange> &ranges,
    const int64_t expected_task_count,
    common::ObIAllocator &allocator,
    ObArrayArray<ObStoreRange> &multi_range_split_array)
{
  int ret = OB_SUCCESS;
  ObLS *tenant_ls = nullptr;
  ObLSTabletService *tablet_service = nullptr;
  if (IS_NOT_INIT) {
    ret = OB_ERROR;
  } else if (OB_UNLIKELY(!tablet_id.is_valid())
      || OB_UNLIKELY(ranges.empty())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ls_svr_->get_ls(tenant_ls))) {
  } else if (OB_ISNULL(tablet_service = tenant_ls->get_tablet_svr())) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("tablet service should not be null", K(ret));
  } else if (OB_FAIL(tablet_service->split_multi_ranges(
      tablet_id, timeout_us, ranges,
      expected_task_count, allocator, multi_range_split_array))) {
  }
  return ret;
}

int ObAccessService::do_table_scan_(
    const common::ObTabletID &data_tablet_id,
    ObTableScanParam &param,
    ObNewRowIterator *&result)
{
  int ret = OB_SUCCESS;
  ObTableScanIterator *iter = nullptr;
  ObTabletHandle tablet_handle;
  NG_TRACE(storage_table_scan_begin);
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (!data_tablet_id.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_NOT_NULL(result)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("The result_ is already pointed to an valid object",
        K(ret), K(data_tablet_id), KPC(result), K(lbt()));
  } else if (OB_ISNULL(iter = alloc_table_scan_iterator())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (FALSE_IT(result = iter)) {
    // upper layer responsible for releasing iter object
  } else if (OB_FAIL(check_read_allowed_(data_tablet_id,
                                         param,
                                         tablet_handle,
                                         iter->get_ctx_guard()))) {
    if (OB_TABLET_NOT_EXIST != ret) {
    }
    // skip inner table, one key reason is to let tablet merge going
  } else if (OB_FAIL(iter->get_ctx_guard().get_ls()->get_tablet_svr()->table_scan(
                         tablet_handle, *iter, param))) {
    if (OB_TABLET_NOT_EXIST != ret) {
    }
  } else {
    NG_TRACE(storage_table_scan_end);
  }
  return ret;
}

int ObAccessService::scan_block_stat(ObBlockStatScanParam &scan_param, ObBlockStatIterator &iter)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!scan_param.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObTableScanParam &table_scan_param = *scan_param.get_scan_param();
    ObStoreCtxGuard &ctx_guard = iter.get_ctx_guard();
    ObTabletID tablet_id = table_scan_param.tablet_id_;
    ObTabletHandle tablet_handle;
    if (OB_FAIL(check_read_allowed_(
        tablet_id,
        table_scan_param,
        tablet_handle,
        ctx_guard))) {
      if (OB_UNLIKELY(OB_TABLET_NOT_EXIST != ret)) {
      }
    } else if (OB_FAIL(ctx_guard.get_ls()->get_tablet_svr()->scan_block_stat(
                           tablet_handle, scan_param, iter))) {
      if (OB_UNLIKELY(OB_TABLET_NOT_EXIST != ret)) {
      }
    }
  }
  return ret;
}

}
}
