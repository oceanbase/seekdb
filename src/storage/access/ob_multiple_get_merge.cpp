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

#include "rust/config.h"
#include "ob_multiple_get_merge.h"

namespace oceanbase
{
using namespace oceanbase::common;
using namespace oceanbase::blocksstable;
namespace storage
{
ObMultipleGetMerge::ObMultipleGetMerge()
  : rowkeys_(NULL),
    cow_rowkeys_(),
    get_row_range_idx_(0)
{
  type_ = ObQRIterType::T_MULTI_GET;
}

ObMultipleGetMerge::~ObMultipleGetMerge()
{
  reset();
}

int ObMultipleGetMerge::open(const common::ObIArray<ObDatumRowkey> &rowkeys,
                                const data_plane::ILocalReadView *view)
{
  local_changes_.clear();
  int ret = OB_SUCCESS;

  if (OB_UNLIKELY(rowkeys.count() <= 0)) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "Invalid argument to do multi get", K(ret), K(rowkeys));
  } else if (OB_FAIL(ObMultipleMerge::open(view))) {
  } else {
    rowkeys_ = &rowkeys;
    if (OB_FAIL(construct_iters())) {
    } else {
      get_row_range_idx_ = 0;
    }
  }

  return ret;
}

void ObMultipleGetMerge::set_local_point_changes(std::vector<data_plane::LocalPointChange> &&changes)
{
  local_changes_ = std::move(changes);
}

void ObMultipleGetMerge::reset()
{
  local_changes_ = std::vector<data_plane::LocalPointChange>{};
  ObMultipleMerge::reset();
  rowkeys_ = NULL;
  cow_rowkeys_.reset();
  get_row_range_idx_ = 0;
}

void ObMultipleGetMerge::reuse()
{
  local_changes_.clear();
  ObMultipleMerge::reuse();
  get_row_range_idx_ = 0;
}

void ObMultipleGetMerge::reclaim()
{
  local_changes_ = std::vector<data_plane::LocalPointChange>{};
  ObMultipleMerge::reclaim();
  rowkeys_ = NULL;
  cow_rowkeys_.reuse();
  get_row_range_idx_ = 0;
}

int ObMultipleGetMerge::prepare()
{
  get_row_range_idx_ = 0;
  return OB_SUCCESS;
}

int ObMultipleGetMerge::calc_scan_range()
{
  int ret = OB_SUCCESS;

  if (!curr_rowkey_.is_valid()) {
    // no row has been iterated
  } else if (OB_ISNULL(rowkeys_)) {
    ret = OB_ERR_UNEXPECTED;
    STORAGE_LOG(WARN, "rowkeys is NULL", K(ret));
  } else {
    ObSEArray<ObDatumRowkey, OB_DEFAULT_MULTI_GET_ROWKEY_NUM> tmp_rowkeys;
    for (int64_t i = 0; i < rowkeys_->count() && OB_SUCC(ret); ++i) {
      if (OB_FAIL(tmp_rowkeys.push_back(rowkeys_->at(i)))) {
      }
    }

    if (OB_SUCC(ret)) {
      if (rowkeys_ != &cow_rowkeys_) {
        cow_rowkeys_.reset();
        rowkeys_ = &cow_rowkeys_;
      }
    }

    if (OB_SUCC(ret)) {
      int64_t l = curr_scan_index_ + 1;
      int64_t r = tmp_rowkeys.count();

      cow_rowkeys_.reuse();
      range_idx_delta_ += curr_scan_index_ + 1;
      for (int64_t i = l; i < r && OB_SUCC(ret); ++i) {
        if (OB_FAIL(cow_rowkeys_.push_back(tmp_rowkeys.at(i)))) {
        }
      }
    }
  }

  return ret;
}

int ObMultipleGetMerge::is_range_valid() const
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(rowkeys_)) {
    ret = OB_ERR_UNEXPECTED;
    STORAGE_LOG(WARN, "rowkeys is null", K(ret));
  } else if (0 == rowkeys_->count()) {
    ret = OB_ITER_END;
  }
  return ret;
}

int ObMultipleGetMerge::construct_iters()
{
  int ret = OB_SUCCESS;
  ObStoreRowIterator *iter = NULL;
  const ObTableIterParam *iter_param = nullptr;
  const int64_t iter_cnt = iters_.count();
  int64_t iter_idx = 0;

  for (int64_t i = tables_.count() - 1; OB_SUCC(ret) && i >= 0; --i) {
    ObITable *table = nullptr;
    ObTableAccessContext *access_ctx = nullptr;
    if (OB_FAIL(tables_.at(i, table))) {
    } else {
      if (OB_ISNULL(iter_param = get_actual_iter_param(table))) {
        ret = OB_ERR_UNEXPECTED;
        STORAGE_LOG(WARN, "fail to get iter param", K(ret), K(i), K(*table));
      } else if (OB_FAIL(get_access_ctx(table->get_key().get_tablet_id(), access_ctx))) {
      } else if (iter_idx >= iter_cnt) {
        if (OB_FAIL(table->multi_get(*iter_param, *access_ctx, *rowkeys_, iter))) {
        } else if (OB_FAIL(iters_.push_back(iter))) {
          iter->~ObStoreRowIterator();
          iter = nullptr;
          STORAGE_LOG(WARN, "fail to push back iter", K(ret));
        }
      } else if (OB_FAIL(iters_.at(iter_idx)->init(*iter_param, *access_ctx, table, rowkeys_))) {
      }
      ++iter_idx;
    }
  }
  return ret;
}

int ObMultipleGetMerge::inner_get_next_row(ObDatumRow &row)
{
  int ret = OB_SUCCESS;
  bool reach_end = false;
  const ObDatumRow *tmp_row = NULL;
  bool final_result = false;

  if (OB_UNLIKELY(0 == iters_.count()) && local_changes_.empty()) {
    ret = OB_ITER_END;
  } else {
    while (OB_SUCC(ret)) {
      if (!local_changes_.empty() && get_row_range_idx_ == rowkeys_->count()) {
        ret = OB_ITER_END;
        break;
      }
      final_result = false;
      ObDatumRow &fuse_row = row;
      nop_pos_.reset();
      fuse_row.count_ = 0;
      fuse_row.row_flag_.set_flag(ObDmlFlag::DF_NOT_EXIST);
      fuse_row.snapshot_version_ = 0L;

      for (int64_t i = 0; OB_SUCC(ret) && i < iters_.count(); ++i) {
        if (OB_FAIL(iters_[i]->get_next_row(tmp_row))) {
          // check if all iterators return OB_ITER_END
          if (OB_ITER_END == ret && (0 == i || reach_end)) {
            reach_end = true;
            if (i < iters_.count() - 1) {
              ret = OB_SUCCESS;
            }
          } else {
            STORAGE_LOG(WARN, "Iterator get next row failed", K(i), K(ret), K(tables_));
          }
        } else if (OB_ISNULL(tmp_row)) {
          ret = OB_ERR_UNEXPECTED;
          STORAGE_LOG(WARN, "tmp_row is NULL", K(ret));
        } else {
          // fuse working row and result row
          REALTIME_MONITOR_INC_READ_ROW_CNT(iters_[i], access_ctx_);
          if (!final_result) {
            if (OB_FAIL(ObRowFuse::fuse_row(*tmp_row, fuse_row, nop_pos_, final_result))) {
            } else {
            }
          }
        }
      }
      if (!local_changes_.empty() && (OB_ITER_END == ret || (OB_SUCC(ret) && reach_end))) {
        // Each physical multi-get provides one row or placeholder per key.
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_SUCC(ret) && !local_changes_.empty()) {
        const size_t index = range_idx_delta_ + get_row_range_idx_;
        if (index >= local_changes_.size()) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          const auto &change = local_changes_[index];
          bool use_local = false;
          if (OB_FAIL(select_local_change(change.found, change.own_write, change.version,
                                          &rowkeys_->at(get_row_range_idx_), use_local))) {
          } else if (use_local) {
            ret = apply_local_change(change.deleted, change.own_write, change.version,
                {reinterpret_cast<const char *>(change.value.data()), change.value.size()}, false, fuse_row);
          }
        }
      }
      if (OB_SUCCESS == ret) {
        ++get_row_range_idx_;
        if (fuse_row.row_flag_.is_exist_without_delete() || (need_iter_del_row() && fuse_row.row_flag_.is_delete())) {
          if (get_row_range_idx_ > rowkeys_->count()) {
            ret = OB_ERR_UNEXPECTED;
            STORAGE_LOG(WARN, "unexptected range idx", K(ret), K(get_row_range_idx_), K(rowkeys_->count()));
          } else {
            // find result
            fuse_row.scan_index_ = get_row_range_idx_ - 1;
            fuse_row.group_idx_ = rowkeys_->at(get_row_range_idx_ - 1).get_group_idx();
          }
          break;
        } else if (access_ctx_->query_flag_.skip_4377_for_async_index_lookup()) {
          // Async vector index: index may have stale entries for deleted/non-existent rows, skip and continue
          continue;
        } else {
          // When the index lookups the rowkeys from the main table, it should exists
          // and if we find that it does not exist, there must be an anomaly
          if ((config::_enable_defensive_check() > 0)
              && access_ctx_->query_flag_.is_lookup_for_4377()) {
            ret = handle_4377("[index lookup]ObMultipleGetMerge::inner_get_next_row");
            STORAGE_LOG(WARN,"[index lookup] row not found", K(ret),
                        K(rowkeys_),
                        K(get_row_range_idx_ - 1),
                        K(rowkeys_->at(get_row_range_idx_ - 1)),
                        K(fuse_row));
          }
        }
      }
    }
  }
  return ret;
}

}
}
