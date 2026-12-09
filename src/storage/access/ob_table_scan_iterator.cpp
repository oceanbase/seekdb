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

#include "data_plane/access/ob_table_scan_access.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "storage/access/ob_table_scan_iterator.h"
#include "storage/ls/transaction_row_batch.h"
#include "storage/meta_store/storage_meta_service.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/access/ob_sample_iter_helper.h"

namespace oceanbase
{
namespace storage
{
using namespace oceanbase::common;
using namespace oceanbase::share::schema;
using namespace oceanbase::blocksstable;

constexpr const char ObTableScanIterator::LABEL[];

ObTableScanIterator::ObTableScanIterator()
    : ObNewRowIterator(ObNewRowIterator::ObTableScanIterator),
      is_inited_(false),
      current_iter_type_(T_INVALID_ITER_TYPE),
      single_merge_(NULL),
      get_merge_(NULL),
      scan_merge_(NULL),
      multi_scan_merge_(NULL),
      block_sample_iterator_(NULL),
      main_table_param_(),
      main_table_ctx_(),
      get_table_param_(),
      ctx_guard_(),
      scan_param_(NULL),
      table_scan_range_(),
      main_iter_(NULL),
      cached_iter_node_(NULL),
      cached_iter_(NULL)
{
}

ObTableScanIterator::~ObTableScanIterator()
{
  reset();
}


void ObTableScanIterator::reset()
{
  reset_scan_iter(single_merge_);
  reset_scan_iter(get_merge_);
  reset_scan_iter(scan_merge_);
  reset_scan_iter(multi_scan_merge_);
  reset_scan_iter(block_sample_iterator_);
  if (nullptr != cached_iter_node_) {
    ObGlobalIteratorPool *iter_pool = ::oceanbase::share::server_service<::oceanbase::storage::ObGlobalIteratorPool>();
    iter_pool->release(cached_iter_node_);
  }

  sampling_read_.reset();
  main_table_param_.reset();
  main_table_ctx_.reset();
  get_table_param_.reset();

  ctx_guard_.reset();
  scan_param_ = NULL;
  table_scan_range_.reset();
  main_iter_ = NULL;
  cached_iter_ = NULL;
  current_iter_type_ = T_INVALID_ITER_TYPE;
  is_inited_ = false;
}

template<typename T>
void ObTableScanIterator::reset_scan_iter(T *&iter)
{
  if (nullptr != iter) {
    if (nullptr == cached_iter_node_) {
      iter->~T();
    }
    iter = NULL;
  }
}

void ObTableScanIterator::reuse_row_iters()
{
#define REUSE_SCAN_ITER(iter) \
  if (NULL != iter) {         \
    iter->reuse();            \
  }                           \

  REUSE_SCAN_ITER(single_merge_);
  REUSE_SCAN_ITER(get_merge_);
  REUSE_SCAN_ITER(scan_merge_);
  REUSE_SCAN_ITER(multi_scan_merge_);
  REUSE_SCAN_ITER(block_sample_iterator_);

#undef REUSE_SCAN_ITER
}

int ObTableScanIterator::prepare_table_param(const ObTabletHandle &tablet_handle)
{
  int ret = OB_SUCCESS;
  const ObTablet *tablet = tablet_handle.get_obj();
  if (OB_ISNULL(scan_param_)
      || OB_ISNULL(scan_param_->table_param_)
      || OB_ISNULL(tablet)) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "invalid args", K(ret), KP(scan_param_), K(tablet_handle));
  } else if (OB_FAIL(main_table_param_.init(*scan_param_, &tablet_handle))) {
  } else if (nullptr != cached_iter_node_) {
    main_table_param_.set_use_global_iter_pool();
    main_table_param_.iter_param_.set_use_stmt_iter_pool();
  }
  return ret;
}

bool ObTableScanIterator::can_use_global_iter_pool(const ObQRIterType iter_type) const
{
  bool use_pool = false;
  if (main_table_param_.iter_param_.tablet_id_.is_inner_tablet()) {
  } else if (!scan_param_->sample_info_.is_no_sample() ||
             main_table_param_.iter_param_.enable_pd_aggregate() ||
             main_table_param_.iter_param_.enable_pd_group_by() ||
             main_table_param_.iter_param_.has_lob_column_out_) {
  } else {
    const int64_t table_cnt = get_table_param_.tablet_iter_.table_iter()->count();
    int64_t col_cnt = MAX(scan_param_->table_param_->get_read_info().get_schema_column_count(),
                          get_table_param_.tablet_iter_.get_tablet()->get_rowkey_read_info().get_schema_column_count());
    col_cnt += scan_param_->table_param_->get_access_virtual_col_cnt();
    ObGlobalIteratorPool *iter_pool = ::oceanbase::share::server_service<::oceanbase::storage::ObGlobalIteratorPool>();
    if (OB_NOT_NULL(iter_pool)) {
       use_pool = iter_pool->can_use_iter_pool(table_cnt, col_cnt, iter_type);
    }
  }
  return use_pool;
}

int ObTableScanIterator::prepare_cached_iter_node()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(nullptr != cached_iter_node_)) {
    ret = OB_ERR_UNEXPECTED;
    STORAGE_LOG(WARN, "Unexpected not null cached iter node", K(ret), KP(cached_iter_node_));
  } else if (can_use_global_iter_pool(current_iter_type_)) {
    ObGlobalIteratorPool *iter_pool = ::oceanbase::share::server_service<::oceanbase::storage::ObGlobalIteratorPool>();
    if (OB_FAIL(iter_pool->get(current_iter_type_, cached_iter_node_))) {
    } else if (nullptr != cached_iter_node_) {
      main_table_param_.set_use_global_iter_pool();
      main_table_param_.iter_param_.set_use_stmt_iter_pool();
    }
  }
  return ret;
}

void ObTableScanIterator::try_release_cached_iter_node(const ObQRIterType rescan_iter_type)
{
  if (nullptr != cached_iter_node_) {
    const int64_t table_cnt = get_table_param_.tablet_iter_.table_iter()->count();
    const int64_t col_cnt = get_table_param_.tablet_iter_.get_tablet()->get_rowkey_read_info().get_request_count();
    bool use_pool = current_iter_type_ == rescan_iter_type &&
                    ::oceanbase::share::server_service<::oceanbase::storage::ObGlobalIteratorPool>()->can_use_iter_pool(table_cnt, col_cnt, rescan_iter_type);
    if (!use_pool) {
      STORAGE_LOG(INFO, "iter type/table cnt/col cnt is changed in rescan, disable global cache", KPC(cached_iter_node_),
        K(table_cnt), K(col_cnt), K(current_iter_type_), K(rescan_iter_type), KP(cached_iter_),
        KP(single_merge_), KP(get_merge_), KP(scan_merge_), KP(multi_scan_merge_));
      main_table_param_.diable_use_global_iter_pool();
      main_table_ctx_.reset_cached_iter_node();
      ::oceanbase::share::server_service<::oceanbase::storage::ObGlobalIteratorPool>()->release(cached_iter_node_);
      cached_iter_node_ = nullptr;
      current_iter_type_ = T_INVALID_ITER_TYPE;
      if (nullptr != cached_iter_) {
        *cached_iter_ = nullptr;
      }
    }
  }
}

int ObTableScanIterator::prepare_table_context()
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(scan_param_) || OB_ISNULL(scan_param_->table_param_)) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "invalid args", K(ret), KP(scan_param_));
  } else {
    ObVersionRange trans_version_range;
    trans_version_range.multi_version_start_ = 0;
    trans_version_range.base_version_ = 0;
    trans_version_range.snapshot_version_ = ctx_guard_.get_store_ctx().get_snapshot_version().get_val_for_tx();
    if (OB_UNLIKELY(!trans_version_range.is_valid())) {
      ret = OB_ERR_UNEXPECTED;
      STORAGE_LOG(WARN, "trans version range is not valid", K(ret), K(trans_version_range));
    } else if (OB_FAIL(main_table_ctx_.init(*scan_param_, ctx_guard_.get_store_ctx(), trans_version_range, cached_iter_node_))) {
    }
  }
  return ret;
}

template<typename T>
int ObTableScanIterator::switch_scan_param(T &iter)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(iter.switch_param(main_table_param_, main_table_ctx_, get_table_param_))) {
  } else if (!scan_param_->sample_info_.is_no_sample()
      && SampleInfo::SAMPLE_INCR_DATA == scan_param_->sample_info_.scope_) {
    iter.disable_fill_default();
    iter.disable_output_row_with_nop();
  }
  return ret;
}

void ObTableScanIterator::reuse()
{
  table_scan_range_.reset();
  main_iter_ = NULL;
  reuse_row_iters();
  sampling_read_.reset();
  main_table_param_.reuse();
}

void ObTableScanIterator::reset_for_switch()
{
  reuse();
  main_table_param_.reset();
  main_table_ctx_.reuse();
  get_table_param_.reset();
  ctx_guard_.reset();
  scan_param_ = NULL;
}

int ObTableScanIterator::rescan(ObTableScanParam &scan_param)
{
  int ret = OB_SUCCESS;
  ACTIVE_GLOBAL_ITERATOR_GUARD(ret, cached_iter_node_);
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "The ObTableScanStoreRowIterator has not been inited, ", K(ret));
  } else if (&scan_param_->key_ranges_ != &scan_param.key_ranges_
              || &scan_param_->range_array_pos_ != &scan_param.range_array_pos_) {
    ret = OB_ERR_UNEXPECTED;
    STORAGE_LOG(WARN, "scan_param is not the same", K(ret), K(scan_param_), K(&scan_param));
  } else {
    // there's no need to reset main_table_param_ and table_ctx
    // scan_param only reset query range fields in ObTableScan::rt_rescan()
    ObQRIterType rescan_iter_type = T_INVALID_ITER_TYPE;
    if (OB_FAIL(main_table_ctx_.rescan_reuse(scan_param))) {
    } else if (OB_FAIL(table_scan_range_.init(*scan_param_))) {
    } else if (OB_FAIL(rescan_for_iter())) {
    } else if (OB_FAIL(table_scan_range_.get_query_iter_type(rescan_iter_type))) {
    } else if (FALSE_IT(try_release_cached_iter_node(rescan_iter_type))) {
    } else if (OB_FAIL(open_iter())) {
    } else {
    }
  }
  return ret;
}

int ObTableScanIterator::advance_scan(ObTableScanParam &scan_param)
{
  int ret = OB_SUCCESS;
  ACTIVE_GLOBAL_ITERATOR_GUARD(ret, cached_iter_node_);
  if (OB_UNLIKELY(!is_inited_ || nullptr == scan_param_ || nullptr == main_iter_ || main_iter_ != scan_merge_)) {
    ret = OB_ERR_UNEXPECTED;
    STORAGE_LOG(WARN, "Unexpected state", K(ret), K(is_inited_), KP(scan_param_), KP(main_iter_), KP(scan_merge_));
  } else if (OB_FAIL(check_advance_scan_supported())) {
  } else {
    STORAGE_LOG(DEBUG, "table scan iterate advance scan", K_(is_inited), K(lbt()), K(scan_param_));
    main_table_param_.iter_param_.set_is_advance_scan();
    if (FALSE_IT(table_scan_range_.reset())) {
    } else if (OB_FAIL(table_scan_range_.init(*scan_param_))) {
    } else if (OB_UNLIKELY(!table_scan_range_.is_scan() || table_scan_range_.get_ranges().count() != 1)) {
      ret = OB_ERR_UNEXPECTED;
      STORAGE_LOG(WARN, "Unexpected table scan range", K(ret), K(table_scan_range_));
    } else if (OB_FAIL(check_local_physical_ranges(scan_merge_->local_physical_read()))) {
    } else if (OB_FAIL(main_iter_->advance_scan(table_scan_range_.get_ranges().at(0)))) {
    } else {
    }
  }
  return ret;
}

int ObTableScanIterator::init(ObTableScanParam &scan_param, const ObTabletHandle &tablet_handle)
{
  int ret = OB_SUCCESS;
  ACTIVE_GLOBAL_ITERATOR_GUARD(ret, cached_iter_node_);
  ObStoreCtx &store_ctx = ctx_guard_.get_store_ctx();
  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
    STORAGE_LOG(WARN, "The ObTableScanIterator has been inited, ", K(ret), K(*this));
  } else if (OB_UNLIKELY(!store_ctx.is_valid())
          || OB_UNLIKELY(!scan_param.is_valid())
          || OB_UNLIKELY(!tablet_handle.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "Invalid argument to init table scan iter", K(ret), K(store_ctx), K(scan_param),
        K(tablet_handle));
  } else if (OB_FAIL(table_scan_range_.init(scan_param))) {
  } else if (OB_FAIL(table_scan_range_.get_query_iter_type(current_iter_type_))) {
  } else {
    scan_param_ = &scan_param;
    if (OB_FAIL(get_table_param_.tablet_iter_.set_tablet_handle(tablet_handle))) {
    } else if (OB_FAIL(prepare_table_param(tablet_handle))) {
    } else if (OB_FAIL(prepare_cached_iter_node())) {
    } else if (OB_FAIL(prepare_table_context())) {
    } else if (OB_FAIL(open_iter())) {
    } else {
      is_inited_ = true;
    }
  }

  return ret;
}

int ObTableScanIterator::switch_param(ObTableScanParam &scan_param, const ObTabletHandle &tablet_handle)
{
  int ret = OB_SUCCESS;
  ACTIVE_GLOBAL_ITERATOR_GUARD(ret, cached_iter_node_);
  ObStoreCtx &store_ctx = ctx_guard_.get_store_ctx();
  ObQRIterType rescan_iter_type = T_INVALID_ITER_TYPE;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "not inited", K(ret), K(*this));
  } else if (OB_UNLIKELY(!store_ctx.is_valid())
          || OB_UNLIKELY(!scan_param.is_valid()
          || OB_UNLIKELY(!tablet_handle.is_valid()))) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "Invalid argument, ", K(ret), K(store_ctx), K(scan_param), K(tablet_handle));
  } else if (OB_FAIL(table_scan_range_.init(scan_param))) {
  } else if (OB_FAIL(table_scan_range_.get_query_iter_type(rescan_iter_type))) {
  } else {
    scan_param_ = &scan_param;
    if (OB_FAIL(get_table_param_.tablet_iter_.set_tablet_handle(tablet_handle))) {
    } else if (FALSE_IT(try_release_cached_iter_node(rescan_iter_type))) {
    } else if (OB_FAIL(prepare_table_param(tablet_handle))) {
    } else if (OB_FAIL(prepare_table_context())) {
    } else if (OB_FAIL(switch_param_for_iter())) {
    } else if (OB_FAIL(open_iter())) {
    } else {
      is_inited_ = true;
    }
  }
  return ret;
}

int ObTableScanIterator::rescan_for_iter()
{
#define RESET_NOT_REFRESHED_ITER(refreshed_iter, iter) \
  if (refreshed_iter != (void*)iter) {                 \
    reset_scan_iter(iter);                             \
  }                                                    \

  int ret = OB_SUCCESS;
  if (OB_LIKELY(nullptr == get_table_param_.refreshed_merge_)) {
    // do nothing
  } else {
    RESET_NOT_REFRESHED_ITER(get_table_param_.refreshed_merge_, single_merge_);
    RESET_NOT_REFRESHED_ITER(get_table_param_.refreshed_merge_, get_merge_);
    RESET_NOT_REFRESHED_ITER(get_table_param_.refreshed_merge_, scan_merge_);
    RESET_NOT_REFRESHED_ITER(get_table_param_.refreshed_merge_, multi_scan_merge_);
    RESET_NOT_REFRESHED_ITER(get_table_param_.refreshed_merge_, block_sample_iterator_);
    get_table_param_.refreshed_merge_ = nullptr;
  }
#undef RESET_NOT_REFRESHED_ITER
  return ret;
}

int ObTableScanIterator::switch_param_for_iter()
{
#define SWITCH_PARAM_FOR_ITER(iter, ret)                                        \
  if (OB_SUCC(ret) && NULL != iter) {                                           \
    if (OB_FAIL(switch_scan_param(*iter))) {                                    \
      STORAGE_LOG(WARN, "Fail to switch param, ", K(ret), KP(iter), KPC(iter)); \
    }                                                                           \
  }                                                                             \

  int ret = OB_SUCCESS;
  get_table_param_.frozen_version_ = scan_param_->frozen_version_;
  get_table_param_.sample_info_ = scan_param_->sample_info_;
  SWITCH_PARAM_FOR_ITER(single_merge_, ret);
  SWITCH_PARAM_FOR_ITER(get_merge_, ret);
  SWITCH_PARAM_FOR_ITER(scan_merge_, ret);
  SWITCH_PARAM_FOR_ITER(multi_scan_merge_, ret);
#undef SWITCH_PARAM_FOR_ITER
  return ret;
}

template<typename T>
int ObTableScanIterator::init_scan_iter(T *&iter)
{
  int ret = OB_SUCCESS;
  ObQueryRowIterator *cached_iter = nullptr == cached_iter_node_ ? nullptr : cached_iter_node_->get_iter();
  if (OB_NOT_NULL(cached_iter)) {
    if (OB_UNLIKELY(cached_iter->get_type() != current_iter_type_)) {
      ret = OB_ERR_UNEXPECTED;
      STORAGE_LOG(WARN, "Unexpected cached iter type", K(ret), K(cached_iter->get_type()), K(current_iter_type_));
    } else {
      iter = static_cast<T*>(cached_iter);
      cached_iter_ = reinterpret_cast<ObQueryRowIterator**>(&iter);
    }
  }
  if (OB_FAIL(ret)) {
  } else if (nullptr == iter) {
    void *buf = nullptr;
    if (OB_ISNULL(buf = main_table_ctx_.get_long_life_allocator()->alloc(sizeof(T)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      STORAGE_LOG(WARN, "Fail to allocate memory", K(ret));
    } else {
      iter = new (buf) T();
      if (OB_FAIL(iter->init(main_table_param_, main_table_ctx_, get_table_param_))) {
      } else if (!scan_param_->sample_info_.is_no_sample()
          && SampleInfo::SAMPLE_INCR_DATA == scan_param_->sample_info_.scope_) {
        iter->disable_fill_default();
        iter->disable_output_row_with_nop();
      }
      if (OB_FAIL(ret)) {
        iter->~T();
        main_table_ctx_.get_long_life_allocator()->free(iter);
        iter = nullptr;
      } else if (nullptr != cached_iter_node_) {
        cached_iter_node_->set_iter(iter);
        cached_iter_ = reinterpret_cast<ObQueryRowIterator**>(&iter);
      }
    }
  } else if (OB_FAIL(iter->switch_table(main_table_param_, main_table_ctx_, get_table_param_))) {
  }
  return ret;
}


#define INIT_AND_OPEN_ITER(ITER_PTR, RANGE, USE_FUSE_CACHE, VIEW)              \
do {                                                                     \
  if (nullptr == ITER_PTR && OB_FAIL(init_scan_iter(ITER_PTR))) {        \
    STORAGE_LOG(WARN, "Failed to init single merge", K(ret));            \
  } else {                                                               \
    main_table_ctx_.use_fuse_row_cache_ = USE_FUSE_CACHE;                \
    if (OB_FAIL(ITER_PTR->open(RANGE, VIEW))) {                                \
      STORAGE_LOG(WARN, "Fail to open multiple merge iterator", K(ret)); \
    } else {                                                             \
      main_iter_ = ITER_PTR;                                             \
    }                                                                    \
  }                                                                      \
} while(0)

int ObTableScanIterator::open_iter()
{
  int ret = OB_SUCCESS;
  const auto &snapshot = scan_param_->snapshot_;
  const auto *view = snapshot.local_read_view();
  const auto &sample = scan_param_->sample_info_;
  // Row sampling consumes the same lease as its row merge. A separate
  // lease is needed for block discovery or a physical base-only scan.
  const bool sample_scan = view != nullptr && table_scan_range_.is_scan()
      && (sample.is_block_sample()
          || (!sample.is_no_sample() && sample.scope_ == SampleInfo::SAMPLE_BASE_DATA));
  const bool block_row_merge = sample_scan && sample.is_block_sample()
      && sample.scope_ != SampleInfo::SAMPLE_BASE_DATA && scan_param_->frozen_version_ == -1;
  const bool check_sample_rows = sample_scan && (sample.scope_ != SampleInfo::SAMPLE_BASE_DATA
      || scan_param_->frozen_version_ != -1);
  const auto &tablet_id = main_table_param_.iter_param_.tablet_id_;
  const tablet_storage_rs::StoreHandle *native_sample_store = nullptr;
  if (!sample_scan || table_scan_range_.is_empty()) {
    sampling_read_.reset();
  }

  const sql::ObStoragePushdownFlag requested_pushdown(scan_param_->pd_storage_flag_);
  auto &pushdown = main_table_param_.iter_param_.pd_storage_flag_;
  pushdown.set_blockscan_pushdown(requested_pushdown.is_blockscan_pushdown());
  pushdown.set_filter_pushdown(requested_pushdown.is_filter_pushdown());
  void *buf = NULL;
  if (OB_UNLIKELY(!table_scan_range_.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
    STORAGE_LOG(WARN, "Unexpected error for invalid table scan range", K(ret), K(table_scan_range_));
  } else if (sample.is_ddl_block_sample()) {
    ret = OB_NOT_SUPPORTED;
  } else if (table_scan_range_.is_empty()) {
    //ret = OB_ITER_END;
  } else if (view != nullptr && table_scan_range_.is_scan() && scan_param_->frozen_version_ == -1
             && (sample_scan || (sample.is_row_sample() && sample.scope_ == SampleInfo::SAMPLE_INCR_DATA))
             && !tablet_id.is_ls_inner_tablet() && STORAGE_META_SERVICE.may_have_native_tablets()
             && OB_FAIL(STORAGE_META_SERVICE.get_native_row_store(tablet_id, native_sample_store))) {
  } else if (native_sample_store == nullptr && sample_scan && !block_row_merge
             && OB_FAIL(check_local_sampling(*view, snapshot.version().get_val_for_tx()))) {
  } else if (!block_row_merge
             && OB_FAIL(check_local_physical_ranges(
                 native_sample_store == nullptr && check_sample_rows ? sampling_read_.get() : nullptr))) {
  } else {
    get_table_param_.frozen_version_ = scan_param_->frozen_version_;
    get_table_param_.pin_tables_ = scan_param_->snapshot_.local_read_view() != nullptr;
    get_table_param_.sample_info_ = scan_param_->sample_info_;
    if (table_scan_range_.is_get()) {
      if (OB_FAIL(init_and_open_get_merge_iter_())) {
      }
    } else if (table_scan_range_.is_scan()) {
      if (OB_FAIL(init_and_open_scan_merge_iter_(block_row_merge, native_sample_store != nullptr))) {
      }
    } else {
      ret = OB_ERR_UNEXPECTED;
      STORAGE_LOG(ERROR, "invalid table scan range", KR(ret), K(table_scan_range_));
    }

    if (OB_SUCC(ret)) {
      table_scan_range_.set_empty();
    }
  }

  return ret;
}

int ObTableScanIterator::encode_local_key(const ObDatumRowkey &key, ObSqlString &encoded) const
{
  const auto &read_info = get_table_param_.tablet_iter_.get_tablet()->get_rowkey_read_info();
  return TransactionRowBatch::encode_key(key, read_info, encoded);
}

int ObTableScanIterator::check_local_sampling(const data_plane::ILocalReadView &view, const int64_t version)
{
  const auto &sample = scan_param_->sample_info_;
  auto &source = get_table_param_.tablet_iter_;
  if (scan_param_->frozen_version_ != -1) {
    // These readers select a physical subset. Check its ranges against MVCC
    // without crediting it with the whole Tablet's coverage.
    return sampling_read_.open(view, main_table_param_.iter_param_.tablet_id_, source);
  }

  int ret = OB_SUCCESS;
  if (sample.is_block_sample() && !source.table_iter()->is_valid()
      && OB_FAIL(source.refresh_read_tables_from_tablet(version, false, false))) {
  } else {
    // Block-range discovery and the row reader may select different
    // physical lists. Both derive their coverage from this pinned root.
    const auto query = source.certify_complete_transaction_rows(version);
    const auto latest = query.is_valid() && version != INT64_MAX
        ? source.certify_complete_transaction_rows(INT64_MAX) : query;
    ret = sampling_read_.open(view, main_table_param_.iter_param_.tablet_id_, source, latest);
  }
  return ret;
}

int ObTableScanIterator::check_local_physical_ranges(const data_plane::ILocalPhysicalRead *read,
                                                     bool *merge_local_range)
{
  const auto &tablet = main_table_param_.iter_param_.tablet_id_;
  auto *locking_read = scan_param_->locking_read_writer_;
  int ret = OB_SUCCESS;
  if (read != nullptr) {
    ret = read->check_physical_scan();
    if (ret == OB_SUCCESS) {
      read = nullptr;
    } else if (ret != OB_NOT_SUPPORTED) {
      return ret;
    } else {
      ret = OB_SUCCESS;
    }
  }
  if (locking_read == nullptr && read == nullptr) {
    return OB_SUCCESS;
  }

  const auto check_range = [&](data_plane::LocalScanBound lower, data_plane::LocalScanBound upper,
                               bool allow_range_merge) {
    int result = locking_read == nullptr ? OB_SUCCESS
        : locking_read->check_locking_read(tablet, lower, upper, scan_param_->timeout_);
    if (result == OB_SUCCESS && read != nullptr) {
      result = read->check_physical_scan(lower, upper);
      if (result == OB_NOT_SUPPORTED && allow_range_merge && merge_local_range != nullptr
          && supports_local_range_merge()) {
        *merge_local_range = true;
        result = OB_SUCCESS;
      }
    }
    return result;
  };

  ObSqlString lower;
  ObSqlString upper;
  if (table_scan_range_.is_get()) {
    const auto &rowkeys = table_scan_range_.get_rowkeys();
    for (int64_t i = 0; OB_SUCC(ret) && i < rowkeys.count(); ++i) {
      if (OB_FAIL(encode_local_key(rowkeys.at(i), lower))) {
      } else {
        const data_plane::LocalScanBound bound{std::string_view(lower.ptr(), lower.length()), true};
        ret = check_range(bound, bound, false);
      }
    }
  } else {
    const auto &ranges = table_scan_range_.get_ranges();
    for (int64_t i = 0; OB_SUCC(ret) && i < ranges.count(); ++i) {
      const auto &range = ranges.at(i);
      data_plane::LocalScanBound start;
      data_plane::LocalScanBound end;
      if (!range.get_start_key().is_min_rowkey()) {
        if (OB_FAIL(encode_local_key(range.get_start_key(), lower))) {
        } else {
          start = {std::string_view(lower.ptr(), lower.length()), range.is_left_closed()};
        }
      }
      if (OB_SUCC(ret) && !range.get_end_key().is_max_rowkey()) {
        if (OB_FAIL(encode_local_key(range.get_end_key(), upper))) {
        } else {
          end = {std::string_view(upper.ptr(), upper.length()), range.is_right_closed()};
        }
      }
      if (OB_SUCC(ret)) {
        ret = check_range(start, end, true);
      }
    }
  }
  return ret;
}

bool ObTableScanIterator::supports_local_range_merge(bool native_sample) const
{
  const auto &param = main_table_param_.iter_param_;
  const auto &sample = scan_param_->sample_info_;
  const bool samples_merged_rows = (sample.is_row_sample() || sample.is_block_sample())
      && (native_sample || sample.scope_ != SampleInfo::SAMPLE_BASE_DATA) && scan_param_->frozen_version_ == -1;
  if (!table_scan_range_.is_scan()
      || (!sample.is_no_sample() && !samples_merged_rows)
      || param.is_advance_scan()) {
    return false;
  }
  const auto &info = get_table_param_.tablet_iter_.get_tablet()->get_rowkey_read_info();
  const auto &columns = info.get_columns_desc();
  for (int64_t i = 0; i < info.get_schema_rowkey_count(); ++i) {
    if (columns.at(i).col_order_ != ObOrderType::ASC) {
      return false;
    }
  }
  return true;
}

bool ObTableScanIterator::supports_local_point_change() const
{
  return table_scan_range_.is_get()
      && !main_table_param_.iter_param_.enable_pd_aggregate()
      && !main_table_param_.iter_param_.enable_pd_group_by();
}

int ObTableScanIterator::load_local_point_changes()
{
  const auto &rowkeys = table_scan_range_.get_rowkeys();
  const ObMultipleMerge &merge = rowkeys.count() == 1
      ? static_cast<ObMultipleMerge &>(*single_merge_) : static_cast<ObMultipleMerge &>(*get_merge_);
  int ret = OB_SUCCESS;
  const auto *read = merge.local_physical_read();
  const auto *rows = merge.local_row_source();
  if (rows == nullptr) {
    return OB_SUCCESS;
  }
  if (!supports_local_point_change()) {
    // Aggregate pushdown can only consume physical rows.
    return check_local_physical_ranges(read);
  }
  if (read != nullptr) {
    ret = read->check_no_resident_rows();
    if (ret != OB_NOT_SUPPORTED) {
      return ret;
    }
  }
  ret = OB_SUCCESS;
  std::vector<data_plane::LocalPointKey> keys;
  keys.reserve(rowkeys.count());
  ObSqlString encoded;
  ObSqlString packed;
  for (int64_t i = 0; OB_SUCC(ret) && i < rowkeys.count(); ++i) {
    const size_t offset = packed.length();
    if (OB_FAIL(encode_local_key(rowkeys.at(i), encoded))) {
    } else if (OB_FAIL(packed.append(encoded.ptr(), encoded.length()))) {
    } else {
      keys.push_back({offset, static_cast<size_t>(encoded.length())});
    }
  }
  std::vector<data_plane::LocalPointChange> changes;
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(rows->read_point_changes(
      std::string_view(packed.ptr(), packed.length()), keys, changes))) {
  } else if (rowkeys.count() == 1) {
    single_merge_->set_local_point_change(std::move(changes.front()));
  } else {
    get_merge_->set_local_point_changes(std::move(changes));
  }
  return ret;
}

int ObTableScanIterator::init_and_open_get_merge_iter_()
{
  int ret = OB_SUCCESS;
  const auto *view = scan_param_->snapshot_.local_read_view();
  if (table_scan_range_.get_rowkeys().count() == 1) {
    INIT_AND_OPEN_ITER(single_merge_, table_scan_range_.get_rowkeys().at(0), true, view);
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(load_local_point_changes())) {
    } else {
      main_table_ctx_.use_fuse_row_cache_ = !single_merge_->is_read_memtable_only();
    }
  } else {
    INIT_AND_OPEN_ITER(get_merge_, table_scan_range_.get_rowkeys(), false, view);
    if (OB_SUCC(ret)) {
      ret = load_local_point_changes();
    }
  }
  return ret;
}

int ObTableScanIterator::init_and_open_scan_merge_iter_(bool block_row_merge, bool native_sample)
{
  int ret = OB_SUCCESS;

  main_table_ctx_.use_fuse_row_cache_ = false;
  const auto &sample = scan_param_->sample_info_;
  const auto *view = scan_param_->snapshot_.local_read_view();
  const bool allow_overlay = supports_local_range_merge(native_sample);
  const bool legacy_base_only = !native_sample && !sample.is_no_sample()
      && sample.scope_ == SampleInfo::SAMPLE_BASE_DATA;

  if ((!native_sample && sample.is_block_sample())
      || (table_scan_range_.get_ranges().count() == 1 && !sample.is_row_sample())) {
    if (!native_sample && sample.is_block_sample()) {
      ObGetSampleIterHelper sample_iter_helper(table_scan_range_, main_table_ctx_, *scan_param_, get_table_param_);
      if (!get_table_param_.tablet_iter_.table_iter()->is_valid() &&
          OB_FAIL(get_table_param_.tablet_iter_.refresh_read_tables_from_tablet(
              main_table_ctx_.store_ctx_->get_snapshot_version().get_val_for_tx(),
              false /* allow_not_ready */, false /* major_sstable_only */))) {
        STORAGE_LOG(WARN, "Failed to read tables for block sampling", K(ret));
      } else if (scan_merge_ == nullptr && OB_FAIL(init_scan_iter(scan_merge_))) {
        STORAGE_LOG(WARN, "Failed to initialize scan merge for block sampling", K(ret));
      } else {
        bool needs_overlay = false;
        // Block discovery reads physical boundaries. The row merge applies
        // truncate filtering, so its selected tables certify the sampled rows.
        if (block_row_merge && OB_FAIL(scan_merge_->pin_local_read(*view, sampling_read_))) {
        } else if (block_row_merge
                   && OB_FAIL(check_local_physical_ranges(sampling_read_.get(), &needs_overlay))) {
        } else {
          if (needs_overlay) {
            main_table_param_.iter_param_.disable_blockscan();
            main_table_param_.iter_param_.disable_pd_filter();
          }
          ret = sample_iter_helper.get_sample_iter(block_sample_iterator_, main_iter_, scan_merge_,
                                                    (needs_overlay || (block_row_merge && scan_merge_->has_pending_rows())) ? view : nullptr);
        }
      }
    } else if (scan_merge_ == nullptr && OB_FAIL(init_scan_iter(scan_merge_))) {
    } else if (OB_FAIL(scan_merge_->open(table_scan_range_.get_ranges().at(0), view, true, allow_overlay))) {
    } else {
      main_iter_ = scan_merge_;
    }
  } else if (multi_scan_merge_ == nullptr && OB_FAIL(init_scan_iter(multi_scan_merge_))) {
  } else if (OB_FAIL(multi_scan_merge_->open(table_scan_range_.get_ranges(), legacy_base_only ? nullptr : view, true, allow_overlay))) {
  } else {
    main_iter_ = multi_scan_merge_;
  }

  return ret;
}

#undef INIT_AND_OPEN_ITER

int ObTableScanIterator::get_next_row(ObNewRow *&row)
{
  return OB_NOT_IMPLEMENT;
}

int ObTableScanIterator::get_next_row(blocksstable::ObDatumRow *&row)
{
  int ret = OB_SUCCESS;
  ACTIVE_GLOBAL_ITERATOR_GUARD(ret, cached_iter_node_);
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "The ObTableScanStoreRowIterator has not been inited, ", K(ret));
  } else if (OB_ISNULL(main_iter_)) {
    ret = OB_ITER_END;
  } else {
    if (scan_param_->op_ != nullptr) {
      scan_param_->op_->clear_datum_eval_flag();
      scan_param_->op_->reset_trans_info_datum();
    }
    if (OB_FAIL(main_iter_->get_next_row(row))) {
      if (OB_ITER_END != ret) {
        STORAGE_LOG(WARN, "Fail to get next row, ", K(ret), KPC_(scan_param), K_(main_table_param),
            KP(single_merge_), KP(get_merge_), KP(scan_merge_), KP(multi_scan_merge_), KPC(cached_iter_node_));
      }
    }
  }
  return ret;
}

int ObTableScanIterator::get_next_rows(int64_t &count, int64_t capacity)
{
  int ret = OB_SUCCESS;
  ACTIVE_GLOBAL_ITERATOR_GUARD(ret, cached_iter_node_);
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "The ObTableScanStoreRowIterator has not been inited, ", K(ret));
  } else if (OB_ISNULL(main_iter_)) {
    ret = OB_ITER_END;
  } else {
    if (scan_param_->op_ != nullptr) {
      scan_param_->op_->clear_datum_eval_flag();
      scan_param_->op_->reset_trans_info_datum();
    }

    if (OB_FAIL(main_iter_->get_next_rows(count, capacity))) {
      if (OB_ITER_END != ret) {
        STORAGE_LOG(WARN, "Fail to get next row, ", K(ret), K(*scan_param_), K_(main_table_param),
            KP(single_merge_), KP(get_merge_), KP(scan_merge_), KP(multi_scan_merge_), KPC(cached_iter_node_));
      }
    }
  }
  return ret;
}

int ObTableScanIterator::check_advance_scan_supported()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(scan_param_->scan_flag_.scan_order_ != ObQueryFlag::Forward ||
                  !scan_param_->sample_info_.is_no_sample() ||
                  main_table_param_.iter_param_.enable_pd_aggregate() ||
                  main_table_param_.iter_param_.enable_pd_group_by())) {
      ret = OB_NOT_SUPPORTED;
      STORAGE_LOG(WARN, "advance_scan not supported for not forward scan/sample/group by pushdown",
      K(ret),
      K(scan_param_->scan_flag_.scan_order_),
      K(scan_param_->sample_info_.is_no_sample()),
      K(main_table_param_.iter_param_.enable_pd_aggregate()),
      K(main_table_param_.iter_param_.enable_pd_group_by()),
      K(lbt()));
  }
  return ret;
}

} // namespace storage

namespace data_plane
{

int table_scan_next_datum_row(
    common::ObNewRowIterator *iterator,
    blocksstable::ObDatumRow *&row)
{
  int ret = OB_SUCCESS;
  storage::ObTableScanIterator *table_scan_iterator =
      dynamic_cast<storage::ObTableScanIterator *>(iterator);
  if (OB_ISNULL(table_scan_iterator)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = table_scan_iterator->get_next_row(row);
  }
  return ret;
}

int table_scan_rescan(
    common::ObNewRowIterator *iterator,
    storage::ObTableScanParam &scan_param)
{
  int ret = OB_SUCCESS;
  storage::ObTableScanIterator *table_scan_iterator =
      dynamic_cast<storage::ObTableScanIterator *>(iterator);
  if (OB_ISNULL(table_scan_iterator)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = table_scan_iterator->rescan(scan_param);
  }
  return ret;
}

} // namespace data_plane
} // namespace oceanbase
