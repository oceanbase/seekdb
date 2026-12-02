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

#include "ob_partition_range_spliter.h"
#include "blocksstable/ob_micro_block_row_scanner.h"

#define USING_LOG_PREFIX STORAGE

namespace oceanbase
{
using namespace common;
using namespace share::schema;
using namespace share;
using namespace blocksstable;
namespace storage
{

int ObIndexBlockTreeTraverser::init(ObSSTable &sstable, const ObITableReadInfo &index_read_info)
{
  int ret = OB_SUCCESS;

  if (IS_INIT) {
    ret = OB_INIT_TWICE;
  } else if (OB_UNLIKELY(!sstable.is_valid() || !index_read_info.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    sstable_ = &sstable;
    read_info_ = &index_read_info;
    context_ = nullptr;
    visited_node_count_ = 0;
    avg_range_visited_node_cnt_ = 0;
    remain_can_visited_node_cnt_ = 0;
    is_inited_ = true;
  }

  return ret;
}

void ObIndexBlockTreeTraverser::reuse()
{
  allocator_.reuse();
  visited_node_count_ = 0;
  avg_range_visited_node_cnt_ = 0;
  remain_can_visited_node_cnt_ = 0;
}

int ObIndexBlockTreeTraverser::handle_overflow_ranges()
{
  int ret = OB_SUCCESS;

  // overflow ranges are out of index block tree, just call next range
  while (OB_SUCC(ret) && !context_->is_ended()) {
    if (OB_FAIL(context_->next_range())) {
      if (ret != OB_ITER_END) {
      } else {
        ret = OB_SUCCESS;
      }
    }
  }

  return ret;
}

int ObIndexBlockTreeTraverser::traverse(ObIMultiRangeEstimateContext &context,
                                        const int64_t open_index_micro_block_limit)
{
  int ret = OB_SUCCESS;

  ObMicroBlockData root_index_block;

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!context.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (FALSE_IT(context_ = &context)) {
  } else if (FALSE_IT(avg_range_visited_node_cnt_ = 1.0 * open_index_micro_block_limit / context.get_ranges_count())) {
  } else if (FALSE_IT(remain_can_visited_node_cnt_ = INIT_INDEX_MICRO_BLOCK_OPEN_COUNT)) {
  } else if (sstable_->is_empty()) {
    // skip
  } else if (OB_FAIL(sstable_->get_index_tree_root(root_index_block))) {
  } else if (OB_FAIL(path_caches_.load_root(root_index_block, *this))) {
  } else if (OB_FAIL(inner_node_traverse(nullptr, PathInfo(), 0, avg_range_visited_node_cnt_))) {
  }

  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(handle_overflow_ranges())) {
  }

  return ret;
}

int ObIndexBlockTreeTraverser::is_range_cover_node_end_key(const ObDatumRange &range,
                                                           const ObMicroIndexInfo &micro_index_info,
                                                           bool &is_over)
{
  int ret = OB_SUCCESS;

  int endkey_cmp_ret = 0;

  // Don't compare multi version column
  // cmp_ret < 0         cmp_ret == 0 && range.is_right_closed()
  // node:  (.., 50]     (..., 100]
  // range: (0, 100)     (0  , 100]
  if (OB_FAIL(micro_index_info.endkey_.compare(range.get_end_key(),
                                               read_info_->get_datum_utils(),
                                               endkey_cmp_ret,
                                               /* compare_datum_cnt */ false))) {
  } else {
    is_over = endkey_cmp_ret < 0 || (endkey_cmp_ret == 0 && range.is_right_closed());
  }

  return ret;
}

int ObIndexBlockTreeTraverser::goto_next_level_node(const ObMicroIndexInfo &micro_index_info,
                                                    const PathInfo &path_info,
                                                    const int64_t level,
                                                    double open_index_micro_block_limit)
{
  int ret = OB_SUCCESS;

  bool borrow_from_parent = false;
  bool should_estimate = false;
  bool is_in_cache = false;

  if (micro_index_info.is_data_block() && micro_index_info.get_row_count() <= OPEN_DATA_MICRO_BLOCK_ROW_LIMIT) {
    should_estimate = true;
  } else {
    if (OB_FAIL(path_caches_.find(level, &micro_index_info, is_in_cache))) {
      if (ret != OB_NOT_SUPPORTED) {
      } else {
        ret = OB_SUCCESS;
        should_estimate = true;
      }
    } else if (!is_in_cache) {
      should_estimate = (remain_can_visited_node_cnt_ < 1);
      if (should_estimate && remain_can_visited_node_cnt_ + open_index_micro_block_limit >= 1) {
        borrow_from_parent = true;
        should_estimate = false;
        open_index_micro_block_limit = remain_can_visited_node_cnt_ + open_index_micro_block_limit - 1;
      }
    }
  }

  if (OB_FAIL(ret)) {
  } else if (should_estimate) {
    if (OB_FAIL(context_->on_node_estimate(micro_index_info, path_info.in_middle_))) {
    } else {
      remain_can_visited_node_cnt_ += open_index_micro_block_limit;
    }
  } else {
    if (!is_in_cache) {
      visited_node_count_++;
      borrow_from_parent ? remain_can_visited_node_cnt_ = 0 : remain_can_visited_node_cnt_--;
    }

    if (OB_FAIL(micro_index_info.is_data_block()
                    ? leaf_node_traverse(micro_index_info, path_info, level)
                    : inner_node_traverse(&micro_index_info, path_info, level, open_index_micro_block_limit))) {
    }
  }

  return ret;
}

int ObIndexBlockTreeTraverser::leaf_node_traverse(const ObMicroIndexInfo &micro_index_info,
                                                  const PathInfo &path_info,
                                                  const int64_t level)
{
  int ret = OB_SUCCESS;

  PathNodeCaches::CacheNode *cache_node = nullptr;
  bool is_in_cache = false;
  ObMicroBlockRowScanner scanner(allocator_);
  const ObDatumRange &range = context_->get_curr_range();
  ObPartitionEst est;

  if (OB_FAIL(path_caches_.get(level, &micro_index_info, *this, cache_node, is_in_cache))) {
  } else if (OB_FAIL(scanner.estimate_row_count(*read_info_, cache_node->micro_data_, range, false, est))) {
  } else if (OB_FAIL(context_->on_leaf_node(micro_index_info, est))) {
  }

  return ret;
}

int ObIndexBlockTreeTraverser::inner_node_traverse(const ObMicroIndexInfo *micro_index_info,
                                                   const PathInfo &path_info,
                                                   const int64_t level,
                                                   const double open_index_micro_block_limit)
{
  // open_index_micro_block_limit is the number of index micro blocks that can be opened in current subtree

  int ret = OB_SUCCESS;

  PathNodeCaches::CacheNode *cache_node = nullptr;
  TreeNodeContext *node = nullptr;
  ObMicroIndexInfo index_row;
  bool is_in_cache = false;

  if (OB_FAIL(path_caches_.get(level, micro_index_info, *this, cache_node, is_in_cache))) {
  } else {
    node = &cache_node->context_;
  }

  while (OB_SUCC(ret) && !context_->is_ended()) {
    const ObDatumRange &range = context_->get_curr_range();
    const int64_t curr_range_idx = context_->get_curr_range_idx();
    int64_t index_row_count = 0;

    // step 1. locate range in multi index row
    if (OB_FAIL(node->locate_range(range, index_row_count))) {
      if (ret != OB_BEYOND_THE_RANGE) {
      } else {
        // beyond the range, the remain ranges are all larger than node
        ret = OB_SUCCESS;
        break;
      }
    }

    // The path_info indicates which child of the parent node the current node is in (within the
    // interval being traverse). It could be the leftmost child, a middle child, or the rightmost
    // child. See the figure below.
    //                              start_key end_key
    //  C: coverd                       │       │
    //  N: partial coverage             ▼       ▼
    //                                  ─────────
    //                                 ┌─┬─┬─┬─┬─┐
    //                                 │N│C│C│C│N│
    //                                 │ │ │ │ │ │
    //                                 └┬┴─┴┬┴─┴┬┘
    //             ┌────────────────────┘   │   └──────────────────┐
    // left_most◄──┤                        ├──►in_middle          ├──►right_most
    //          ┌─┬┴┬─┐                  ┌─┬┴┬─┐                ┌─┬┴┬─┐
    //          │ │N│C│                  │C│C│C│                │C│C│N│
    //          │ │ │ ├──┐               │ │ │ │                │ │ │ │
    //          └─┴─┴─┘  │               └─┴─┴─┘                └─┴─┴─┘
    //             ───   │                                    i: 0 1 2
    //                   ▼
    //                still_estimating

    // step 2. iterate the index row to sum row count
    for (int64_t i = 0; OB_SUCC(ret) && i < index_row_count; i++) {
      if (OB_FAIL(node->get_next_index_row(index_row))) {
      }

      // we can combine path_info information and compare endkey to check whether current range is
      // coverd the index row.
      bool is_coverd_by_range = false;
      PathInfo next_level_node_path_info(index_row_count, i, path_info);
      if (OB_FAIL(ret)) {
      } else if (next_level_node_path_info.in_middle_) {
        is_coverd_by_range = true;
      } else if (next_level_node_path_info.left_most_ && !next_level_node_path_info.right_most_) {
        is_coverd_by_range = range.get_start_key().is_min_rowkey();
      } else if (next_level_node_path_info.right_most_ && !next_level_node_path_info.left_most_) {
        if (range.get_end_key().is_max_rowkey()) {
          is_coverd_by_range = true;
        } else if (OB_FAIL(is_range_cover_node_end_key(range, index_row, is_coverd_by_range))) {
        }
      } else if (next_level_node_path_info.right_most_ && next_level_node_path_info.left_most_) {
        // locate range only hit node
        // is_coverd_by_range = false;
      }

      ObIMultiRangeEstimateContext::ObTraverserOperationType operation;
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(context_->on_inner_node(index_row, is_coverd_by_range, operation))) {
      } else {
        switch (operation) {
        case ObIMultiRangeEstimateContext::GOTO_NEXT_LEVEL:
          if (OB_FAIL(goto_next_level_node(index_row, PathInfo(index_row_count, i, path_info), level + 1, 1.0 * open_index_micro_block_limit / index_row_count))) {
          }
          break;
        case ObIMultiRangeEstimateContext::NOTHING:
          // we averagly allocate open_index_micro_block_limit for current node's children
          remain_can_visited_node_cnt_ += 1.0 * open_index_micro_block_limit / index_row_count;
          break;
        };
      }
    }

    // step 3. continue to traverse next range
    if (OB_FAIL(ret)) {
    } else if (micro_index_info != nullptr) {
      // only root node can call next range
      break;
    } else if (OB_FAIL(context_->next_range())) {
      if (ret != OB_ITER_END) {
      } else {
        ret = OB_SUCCESS;
      }
    } else {
      remain_can_visited_node_cnt_
          += avg_range_visited_node_cnt_ * (context_->get_curr_range_idx() - curr_range_idx);
    }
  }

  return ret;
}

int ObIndexBlockTreeTraverser::PathNodeCaches::load_root(const ObMicroBlockData &block_data,
                                                         ObIndexBlockTreeTraverser &traverser)
{
  int ret = OB_SUCCESS;

  if (caches_[0].is_inited_) {
    // is inited, skip
  } else if (FALSE_IT(caches_[0].micro_data_ = block_data)) {
  } else if (OB_FAIL(caches_[0].context_.init(block_data, nullptr, traverser))) {
  } else {
    caches_[0].is_inited_ = true;
  }

  return ret;
}

int ObIndexBlockTreeTraverser::PathNodeCaches::find(const int64_t level,
                                                    const ObMicroIndexInfo *micro_index_info,
                                                    bool &is_in_cache)
{
  int ret = OB_SUCCESS;

  is_in_cache = false;

  if (OB_UNLIKELY(level >= MAX_CACHE_LEVEL)) {
    ret = OB_NOT_SUPPORTED;
  } else if (!caches_[level].is_inited_) {
    is_in_cache = false;
  } else if (micro_index_info == nullptr) {
    // root node
    is_in_cache = caches_[0].is_inited_;
  } else {
    ObMicroBlockCacheKey key(*micro_index_info);
    is_in_cache = (key == caches_[level].key_);
  }

  return ret;
}

int ObIndexBlockTreeTraverser::PathNodeCaches::get(const int64_t level,
                                                   const ObMicroIndexInfo *micro_index_info,
                                                   ObIndexBlockTreeTraverser &traverser,
                                                   CacheNode *&cache_node,
                                                   bool &is_in_cache)
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(find(level, micro_index_info, is_in_cache))) {
  } else if (is_in_cache) {
    cache_node = &caches_[level];
  } else {
    // not in cache, should load it
    cache_node = &caches_[level];

    if (micro_index_info == nullptr) {
      ret = OB_ERR_UNEXPECTED;
    } else if (cache_node->is_inited_) {
      cache_node->reuse();
    }

    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(prefetch(traverser.get_sstable()->block_file(), *micro_index_info, cache_node->micro_handle_))) {
    } else if (OB_FAIL(cache_node->micro_handle_.get_micro_block_data(
                   nullptr, cache_node->micro_data_, micro_index_info->is_data_block()))) {
    } else if (!micro_index_info->is_data_block()
               && OB_FAIL(
                   cache_node->is_inited_
                       ? cache_node->context_.open(cache_node->micro_data_, micro_index_info)
                       : cache_node->context_.init(cache_node->micro_data_, micro_index_info, traverser))) {
    } else if (OB_FAIL(
                   cache_node->key_.assign(ObMicroBlockCacheKey(*micro_index_info)))) {
    } else {
      cache_node->is_inited_ = true;
    }
  }

  return ret;
}

int ObIndexBlockTreeTraverser::PathNodeCaches::prefetch(storage_io::BlockOwner &block_file, const ObMicroIndexInfo &micro_index_info,
                                                        ObMicroBlockDataHandle &micro_handle)
{
  int ret = OB_SUCCESS;

  bool found = false;
  micro_handle.reset();
  micro_handle.allocator_ = &allocator_;
  micro_handle.block_file_ = &block_file;

  ObMicroBlockCacheKey key(micro_index_info);
  ObIMicroBlockCache *cache
      = micro_index_info.is_data_block()
            ? &blocksstable::ObStorageCacheSuite::get_instance().get_block_cache()
            : &blocksstable::ObStorageCacheSuite::get_instance().get_index_block_cache();

  if (OB_ISNULL(cache)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(cache->get_cache_block(key, micro_handle.cache_handle_))) {
    if (OB_UNLIKELY(OB_ENTRY_NOT_EXIST != ret)) {
    } else {
      ret = OB_SUCCESS;
    }
  } else {
    found = true;
    micro_handle.block_state_ = ObSSTableMicroBlockState::IN_BLOCK_CACHE;
  }

  if (OB_SUCC(ret) && !found) {
    if (OB_FAIL(micro_index_info.row_header_->fill_micro_des_meta(micro_handle.des_meta_))) {
    } else if (OB_FAIL(cache->prefetch(block_file, micro_index_info.get_macro_id(),
                                       micro_index_info,
                                       /* use_cache */ true,
                                       micro_handle.io_handle_,
                                       &allocator_))) {
    } else if (ObSSTableMicroBlockState::UNKNOWN_STATE == micro_handle.block_state_) {
      
      micro_handle.macro_block_id_ = micro_index_info.get_macro_id();
      micro_handle.block_state_ = ObSSTableMicroBlockState::IN_BLOCK_IO;
      micro_handle.micro_info_.set(micro_index_info.get_block_offset(),
                                   micro_index_info.get_block_size(),
                                   micro_index_info.get_logic_micro_id(),
                                   micro_index_info.get_data_checksum());
    }
  }

  return ret;
}

int ObIndexBlockTreeTraverser::TreeNodeContext::init(const ObMicroBlockData &block_data,
                                                     const ObMicroIndexInfo *micro_index_info,
                                                     ObIndexBlockTreeTraverser &traverser)
{
  int ret = OB_SUCCESS;

  ObQueryFlag query_flag(ObQueryFlag::Forward,
                         false,  /* is daily merge scan*/
                         false,  /* is read multiple macro block*/
                         false,  /* sys task scan, read one macro block in single io*/
                         false,  /* is full row scan*/
                         false,  /* index back */
                         false); /* query stat */

  if (OB_UNLIKELY(!traverser.is_inited())) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(scanner_.init(traverser.get_read_info()->get_datum_utils(),
                                   allocator_,
                                   query_flag,
                                   traverser.get_sstable()->get_macro_offset()))) {
  } else if (OB_FAIL(open(block_data, micro_index_info))) {
  }

  return ret;
}

int ObIndexBlockTreeTraverser::TreeNodeContext::open(const ObMicroBlockData &block_data,
                                                     const ObMicroIndexInfo *micro_index_info)
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(scanner_.open(micro_index_info == nullptr
                                ? ObIndexBlockRowHeader::DEFAULT_IDX_ROW_MACRO_ID
                                : micro_index_info->get_macro_id(),
                            block_data))) {
  }

  return ret;
}

void ObIndexBlockTreeTraverser::TreeNodeContext::reuse()
{
  scanner_.reuse();
}

int ObIndexBlockTreeTraverser::TreeNodeContext::locate_range(const ObDatumRange &range,
                                                             int64_t &index_row_count)
{
  int ret = OB_SUCCESS;

  index_row_count = 0;

  if (OB_FAIL(scanner_.locate_range(range, true, true))) {
    if (ret != OB_BEYOND_THE_RANGE) {
    }
  } else if (OB_FAIL(scanner_.get_index_row_count(index_row_count))) {
  }

  return ret;
}

int ObIndexBlockTreeTraverser::TreeNodeContext::get_next_index_row(ObMicroIndexInfo &idx_block_row)
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(scanner_.get_next(idx_block_row))) {
  }

  return ret;
}

int ObMultiRangeRowEstimateContext::init(const ObIArray<ObPairStoreAndDatumRange> &ranges,
                                         const ObITableReadInfo &read_info,
                                         const bool need_sort,
                                         const int64_t range_precision)
{
  int ret = OB_SUCCESS;

  // push all range's reference to range info array
  if (IS_INIT) {
    ret = OB_INIT_TWICE;
  } else if (OB_UNLIKELY(ranges.empty() || range_precision > 100 || range_precision <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ranges_.reserve(ranges.count()))) {
  } else {
    curr_range_idx_ = 0;
    sample_step_ = max(1.0, 1.0 * 100 / range_precision);
    for (int64_t i = 0; OB_SUCC(ret) && i < ranges.count(); i++) {
      if (OB_FAIL(ranges_.push_back(ObRangeInfo(&ranges.at(i).datum_range_)))) {
      }
    }
  }

  // sort range info array by start key
  if (OB_FAIL(ret)) {
  } else if (need_sort) {
    ObRangeCompartor compartor(read_info);
    lib::ob_sort(ranges_.begin(), ranges_.end(), compartor);
    if (OB_FAIL(compartor.sort_ret_)) {
    }
  }

  is_inited_ = OB_SUCC(ret);

  return ret;
}

int ObMultiRangeRowEstimateContext::on_node_estimate(const ObMicroIndexInfo &index_row,
                                                     const bool is_coverd_by_range)
{
  ranges_.at(curr_range_idx_).row_count_
      += is_coverd_by_range ? index_row.get_row_count() : index_row.get_row_count() >> 1;
  return OB_SUCCESS;
}

int ObMultiRangeRowEstimateContext::on_leaf_node(const ObMicroIndexInfo &index_row,
                                                 const ObPartitionEst &est)
{
  ranges_.at(curr_range_idx_).row_count_ += est.physical_row_count_;
  return OB_SUCCESS;
}

int ObMultiRangeRowEstimateContext::on_inner_node(const ObMicroIndexInfo &index_row,
                                                  const bool is_coverd_by_range,
                                                  ObTraverserOperationType &operation)
{
  int ret = OB_SUCCESS;

  if (is_coverd_by_range) {
    ranges_.at(curr_range_idx_).row_count_ += index_row.get_row_count();
    operation = NOTHING;
  } else if (index_row.get_row_count()
             < (ranges_.at(curr_range_idx_).row_count_ / SHOULD_ESTIMATE_RATIO)) {
    // If the node's row count is significantly smaller than the current range's row count,
    // it is suitable for estimating the current range.
    ranges_.at(curr_range_idx_).row_count_ += index_row.get_row_count() >> 1;
    operation = NOTHING;
  } else {
    operation = ObTraverserOperationType::GOTO_NEXT_LEVEL;
  }

  return ret;
}

int ObMultiRangeRowEstimateContext::next_range()
{
  int ret = OB_SUCCESS;

  const int64_t next_index = curr_range_idx_ + sample_step_;
  do {
    if (curr_range_idx_ + 1 >= ranges_.count()) {
      curr_range_idx_ = ranges_.count();
      ret = OB_ITER_END;
      break;
    } else {
      ++curr_range_idx_;
      if (curr_range_idx_ < next_index) {
        ranges_.at(curr_range_idx_).row_count_
            = curr_range_idx_ - 1 >= 0 ? ranges_.at(curr_range_idx_ - 1).row_count_ : 0;
      }
    }
  } while (OB_SUCC(ret) && curr_range_idx_ < next_index);

  return ret;
}

int64_t ObMultiRangeRowEstimateContext::get_row_count_sum() const
{
  int64_t sum = 0;

  for (int64_t i = 0; i < ranges_.count(); i++) {
    sum += ranges_.at(i).row_count_;
  }

  return sum;
}

void ObMultiRangeRowEstimateContext::reuse()
{
  for (int64_t i = 0; i < ranges_.count(); i++) {
    ranges_.at(i).row_count_ = 0;
  }
  curr_range_idx_ = 0;
}

int ObMultiRangeInfoEstimateContext::on_node_estimate(const ObMicroIndexInfo &index_row,
                                                      const bool is_coverd_by_range)
{
  int64_t estimate_factor = is_coverd_by_range ? 0 : 1;

  total_size_ += calc_estimate_size(index_row, is_coverd_by_range);
  total_row_count_ += index_row.get_row_count() >> estimate_factor;
  total_macro_block_count_ += (index_row.get_macro_id() != last_macro_block_id_
                               || index_row.get_block_offset() != last_index_row_in_block_offset_)
                                  ? max(static_cast<int64_t>(1), static_cast<int64_t>(index_row.get_macro_block_count() >> estimate_factor))
                                  : 0;
  last_macro_block_id_ = index_row.get_macro_id();
  last_index_row_in_block_offset_ = index_row.get_block_offset();
  return OB_SUCCESS;
}

int ObMultiRangeInfoEstimateContext::on_leaf_node(const ObMicroIndexInfo &index_row,
                                                  const ObPartitionEst &est)
{
  if (index_row.get_row_count() > 0) {
    total_size_ += est.physical_row_count_ * index_row.get_block_size() / index_row.get_row_count();
  }
  total_row_count_ += est.physical_row_count_;
  total_macro_block_count_ += (index_row.get_macro_id() != last_macro_block_id_
                               || index_row.get_block_offset() != last_index_row_in_block_offset_)
                                  ? 1
                                  : 0;
  last_macro_block_id_ = index_row.get_macro_id();
  last_index_row_in_block_offset_ = index_row.get_block_offset();
  return OB_SUCCESS;
}

int ObMultiRangeInfoEstimateContext::on_inner_node(const ObMicroIndexInfo &index_row,
                                                   const bool is_coverd_by_range,
                                                   ObTraverserOperationType &operation)
{
  int ret = OB_SUCCESS;

  if (is_coverd_by_range) {
    total_size_ += calc_estimate_size(index_row, is_coverd_by_range);
    total_row_count_ += index_row.get_row_count();
    total_macro_block_count_ += (index_row.get_macro_id() != last_macro_block_id_
                                 || index_row.get_block_offset() != last_index_row_in_block_offset_)
                                    ? index_row.get_macro_block_count()
                                    : 0;
    last_macro_block_id_ = index_row.get_macro_id();
    last_index_row_in_block_offset_ = index_row.get_block_offset();
    operation = NOTHING;
  } else {
    if (index_row.get_macro_block_count() >= 1) {
      avg_micro_block_size_ = index_row.get_macro_block_count() * OB_DEFAULT_MACRO_BLOCK_SIZE
                              / index_row.get_micro_block_count();
    }
    operation = ObTraverserOperationType::GOTO_NEXT_LEVEL;
  }

  return ret;
}

int ObMultiRangeSplitContext::init(const ObIArray<ObPairStoreAndDatumRange> &ranges,
                                   const ObITableReadInfo &read_info,
                                   const int64_t split_row_limit,
                                   ObIAllocator &allocator,
                                   const ObIArray<ObRangeInfo> &range_infos,
                                   ObIArray<ObSplitRangeInfo> &split_ranges,
                                   const bool need_sort,
                                   const int64_t range_precision)
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(ObMultiRangeRowEstimateContext::init(ranges, read_info, need_sort, range_precision))) {
  } else {
    split_row_limit_ = split_row_limit;
    split_row_upper_limit_ = split_row_limit * SPLIT_ROW_UPPER_RATIO;
    allocator_ = &allocator;
    range_infos_ = &range_infos;
    split_ranges_ = &split_ranges;
    read_info_ = &read_info;
  }

  return ret;
}

int ObMultiRangeSplitContext::try_to_add_new_split_range(int64_t &curr_row_count,
                                                         const int64_t add_row_count,
                                                         const ObCommonDatumRowkey &rowkey)
{
  //              start                       end
  //               ──────────────────────────────
  //                       ▲         ▲       ▲
  //                       │         │       │
  // Info 1: split_rowkey──┘         │       │
  //                                 │       │
  // Info 2: split_rowkey────────────┘       │
  //                                         │
  // Info 3: split_rowkey────────────────────┘
  // ......

  int ret = OB_SUCCESS;

  ObSplitRangeInfo *info = nullptr;
  curr_row_count += add_row_count;

  if (curr_row_count < split_row_limit_) {
  } else if (OB_ISNULL(info = split_ranges_->alloc_place_holder())) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    int cmp_ret = 0;
    info->row_count_ = curr_row_count;
    info->origin_range_ = ranges_.at(curr_range_idx_).range_;
    curr_row_count = 0;

    // split_rowkey = min(range.endkey, rowkey)
    if (OB_FAIL(rowkey.compare(info->origin_range_->get_end_key(),
                               read_info_->get_datum_utils(),
                               cmp_ret,
                               /* compare datum cnt */ false))) {
    } else if (cmp_ret >= 0) {
      if (OB_FAIL(info->origin_range_->get_end_key().deep_copy(info->split_rowkey_, *allocator_))) {
      } else {
        info->is_range_end_split_ = true;
      }
    } else {
      if (OB_FAIL(rowkey.deep_copy(info->split_rowkey_, *allocator_))) {
      } else {
        info->is_range_end_split_ = false;
      }
    }
  }

  return ret;
}

int ObMultiRangeSplitContext::on_node_estimate(const ObMicroIndexInfo &index_row,
                                               const bool is_coverd_by_range)
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(try_to_add_new_split_range(ranges_.at(curr_range_idx_).row_count_,
                                         is_coverd_by_range ? index_row.get_row_count()
                                                            : index_row.get_row_count() >> 1,
                                         index_row.endkey_))) {
  }

  return ret;
}

int ObMultiRangeSplitContext::on_leaf_node(const ObMicroIndexInfo &index_row,
                                           const ObPartitionEst &est)
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(try_to_add_new_split_range(ranges_.at(curr_range_idx_).row_count_,
                                         est.physical_row_count_,
                                         index_row.endkey_))) {
  }

  return ret;
}

int ObMultiRangeSplitContext::on_inner_node(const ObMicroIndexInfo &index_row,
                                            const bool is_coverd_by_range,
                                            ObTraverserOperationType &operation)
{
  int ret = OB_SUCCESS;

  int64_t &curr_row_count = ranges_.at(curr_range_idx_).row_count_;
  int64_t inc_row_count = 0;
  
  if (is_coverd_by_range) {
    inc_row_count = index_row.get_row_count();
    operation = curr_row_count + inc_row_count > split_row_upper_limit_ ? GOTO_NEXT_LEVEL : NOTHING;
  } else if (index_row.get_row_count() < (curr_row_count / SHOULD_ESTIMATE_RATIO)) {
    inc_row_count = index_row.get_row_count() >> 1;
    operation = NOTHING;
  } else {
    operation = GOTO_NEXT_LEVEL;
  }

  if (operation == NOTHING) {
    if (OB_FAIL(try_to_add_new_split_range(curr_row_count, inc_row_count, index_row.endkey_))) {
    }
  }

  return ret;
}

int ObMultiRangeSplitContext::next_range()
{
  int ret = OB_SUCCESS;

  int64_t next_index = curr_range_idx_ + sample_step_;
  do {
    if (!is_ended()) {
      ObRangeInfo &curr_range = ranges_.at(curr_range_idx_);
      const ObSplitRangeInfo *last_split_info
          = split_ranges_->empty() ? nullptr : &split_ranges_->at(split_ranges_->count() - 1);

      if (last_split_info && last_split_info->origin_range_ == curr_range.range_
          && last_split_info->is_range_end_split_) {
        // if there are NOT remaining part, skip
      } else {
        ObSplitRangeInfo *info = nullptr;
        if (OB_ISNULL(info = split_ranges_->alloc_place_holder())) {
          ret = OB_ALLOCATE_MEMORY_FAILED;
        } else if (OB_FAIL(curr_range.range_->get_end_key().deep_copy(info->split_rowkey_,
                                                                      *allocator_))) {
        } else {
          info->row_count_ = curr_range.row_count_;
          info->origin_range_ = curr_range.range_;
          info->is_range_end_split_ = true;
          curr_range.row_count_ = 0;
        }
      }

      if (OB_FAIL(ret)) {
      } else if (curr_range_idx_ + 1 >= ranges_.count()) {
        curr_range_idx_ = ranges_.count();
        ret = OB_ITER_END;
        break;
      } else {
        ++curr_range_idx_;
        if (curr_range_idx_ < next_index) {
          // when range precision is less than 100, some range will be skip estimate and split
          // just copy the row_count (estimated by row estimate context) and split it as a whole range
          ranges_.at(curr_range_idx_).row_count_ = range_infos_->at(curr_range_idx_).row_count_;
        } else if (curr_range_idx_ == next_index
                   && range_infos_->at(curr_range_idx_).row_count_ < split_row_limit_) {
          // if the range's row count is less than split row limit
          // just split it as a whole range and skip it
          ranges_.at(curr_range_idx_).row_count_ = range_infos_->at(curr_range_idx_).row_count_;
          next_index++;
        }
      }
    } else {
      ret = OB_ITER_END;
      break;
    }
  } while (OB_SUCC(ret) && curr_range_idx_ < next_index);

  return ret;
}

int ObPartitionMultiRangeSpliter::get_tables(ObTableStoreIterator &table_iter,
                                             ObIArray<ObITable *> &tables)
{
  int ret = OB_SUCCESS;

  ObITable *last_major_sstable = nullptr;
  int64_t major_size = 0;

  tables.reset();

  while (OB_SUCC(ret)) {
    ObITable *table = nullptr;

    if (OB_FAIL(table_iter.get_next(table))) {
      if (OB_UNLIKELY(OB_ITER_END != ret)) {
      } else {
        ret = OB_SUCCESS;
        break;
      }
    } else if (OB_ISNULL(table)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (table->is_major_sstable()) {
      major_size = static_cast<ObSSTable *>(table)->get_occupy_size();
      last_major_sstable = table;
    } else if (table->is_minor_sstable()) {
      if (static_cast<ObSSTable *>(table)->get_occupy_size() <= MIN_SPLIT_TABLE_SIZE) {
        // very small table, skip
      } else if (OB_FAIL(tables.push_back(table))) {
      }
    } else if (table->is_data_memtable()) {
      int64_t mem_rows = 0;
      int64_t mem_size = 0;
      memtable::ObMemtable *memtable = static_cast<memtable::ObMemtable *>(table);
      if (OB_FAIL(memtable->estimate_phy_size(nullptr, nullptr, mem_size, mem_rows))) {
      } else if (mem_size <= MIN_SPLIT_TABLE_SIZE) {
        // very small table, skip
      } else if (OB_FAIL(tables.push_back(table))) {
      }
    }
  }

  if (OB_SUCC(ret) && major_size > MIN_SPLIT_TABLE_SIZE) {
    if (OB_FAIL(tables.push_back(last_major_sstable))) {
    }
  }

  return ret;
}

template <typename ObRange>
int ObPartitionMultiRangeSpliter::fast_build_range_array(
    const ObIArray<ObStoreRange> &ranges,
    const int64_t expected_task_cnt,
    ObIAllocator &allocator,
    ObArrayArray<ObRange> &multi_range_split_array)
{
  int ret = OB_SUCCESS;

  if (OB_UNLIKELY(expected_task_cnt > ranges.count())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(multi_range_split_array.reserve(expected_task_cnt))) {
  } else {
    ObSEArray<ObRange, 4> one_task_ranges;
    ObRange range;
    int64_t avg_range_cnt = ranges.count() / expected_task_cnt,
            remain_range_cnt = ranges.count() % expected_task_cnt;

    for (int64_t i = 0; OB_SUCC(ret) && i < ranges.count(); i++) {
      int64_t task_range_cnt
          = avg_range_cnt + (multi_range_split_array.count() < remain_range_cnt ? 1 : 0);

      if constexpr (std::is_same_v<ObRange, ObStoreRange>) {
        if (OB_FAIL(ranges.at(i).deep_copy(allocator, range))) {
        }
      } else if constexpr (std::is_same_v<ObRange, ObDatumRange>) {
        ObStoreRange tmp_range;
        if (OB_FAIL(ranges.at(i).deep_copy(allocator, tmp_range))) {
        } else if (OB_FAIL(range.from_range(tmp_range, allocator))) {
        }
      } else {
        static_assert(std::is_same_v<ObRange, ObStoreRange>
                          || std::is_same_v<ObRange, ObDatumRange>,
                      "only support ObDatumRange and ObStoreRange");
      }

      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(one_task_ranges.push_back(range))) {
      } else if (one_task_ranges.count() >= task_range_cnt) {
        if (OB_FAIL(multi_range_split_array.push_back(one_task_ranges))) {
        } else {
          one_task_ranges.reset();
        }
      }
    }

    if (OB_FAIL(ret)) {
    } else if (!one_task_ranges.empty() || multi_range_split_array.count() != expected_task_cnt) {
      ret = OB_ERR_UNEXPECTED;
    }
  }

  return ret;
}

int ObPartitionMultiRangeSpliter::transform_to_datum_range_and_sort(
    const ObIArray<ObStoreRange> &ranges,
    const ObITableReadInfo &read_info,
    ObIAllocator &allocator,
    ObIArray<ObPairStoreAndDatumRange> &sorted_ranges)
{
  int ret = OB_SUCCESS;

  sorted_ranges.reset();
  if (OB_FAIL(sorted_ranges.reserve(ranges.count()))) {
  }

  for (int i = 0; OB_SUCC(ret) && i < ranges.count(); i++) {
    ObPairStoreAndDatumRange *range = nullptr;
    if (OB_ISNULL(range = sorted_ranges.alloc_place_holder())) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(range->datum_range_.from_range(ranges.at(i), allocator))) {
    } else {
      range->origin_store_range_ = &ranges.at(i);
    }
  }

  if (OB_FAIL(ret)) {
  } else {
    ObRangeCompartor cmp(read_info);
    lib::ob_sort(sorted_ranges.get_data(), sorted_ranges.get_data() + sorted_ranges.count(), cmp);
    if (OB_FAIL(cmp.sort_ret_)) {
    }
  }

  return ret;
}

int ObPartitionMultiRangeSpliterHelper::init(ObIAllocator &allocator,
                                             const ObITableReadInfo &read_info,
                                             const ObIArray<ObStoreRange> &ranges)
{
  int ret = OB_SUCCESS;

  if (IS_INIT) {
    ret = OB_INIT_TWICE;
  } else if (OB_UNLIKELY(!read_info.is_valid() || ranges.empty())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    allocator_ = &allocator;
    read_info_ = &read_info;
    table_id_ = ranges.at(0).get_table_id();
    is_inited_ = true;
  }

  return ret;
}

template <typename ObTemplateRowkey>
int ObPartitionMultiRangeSpliterHelper::deepcopy_rowkey(const ObDatumRowkey &rowkey,
                                                        const bool for_compaction,
                                                        ObTemplateRowkey &target)
{
  int ret = OB_SUCCESS;

  if constexpr (std::is_same_v<ObStoreRowkey, ObTemplateRowkey>) {
    if (for_compaction) {
      ret = OB_ERR_UNEXPECTED;
      LOG_ERROR("Fail to deepcopy rowkey, type must be datum rowkey when for compaction", KR(ret));
    } else if (rowkey.is_min_rowkey()) {
      target.set_min();
    } else if (rowkey.is_max_rowkey()) {
      target.set_max();
    } else if (OB_FAIL(rowkey.deep_copy(target,
                                        *allocator_,
                                        read_info_->get_columns_desc(),
                                        read_info_->get_schema_rowkey_count(),
                                        0))) {
    }
  } else if constexpr (std::is_same_v<ObDatumRowkey, ObTemplateRowkey>) {
    ObDatumRowkey tmp_rowkey;
    if (!for_compaction) {
      ret = OB_ERR_UNEXPECTED;
      LOG_ERROR("Fail to deepcopy rowkey, type must be store rowkey when not for compaction", KR(ret));
    } else if (rowkey.is_min_rowkey()) {
      target.set_min_rowkey();
    } else if (rowkey.is_max_rowkey()) {
      target.set_max_rowkey();
    } else if (OB_FAIL(target.assign(const_cast<ObStorageDatum *>(rowkey.get_datum_ptr()),
                                     read_info_->get_schema_rowkey_count()))) {
    } else if (OB_FAIL(target.deep_copy(tmp_rowkey, *allocator_))) {
    } else if (OB_FAIL(tmp_rowkey.to_multi_version_rowkey(/* min_value */ false, *allocator_, target))) {
    }
  } else {
    static_assert(std::is_same_v<ObTemplateRowkey, ObStoreRowkey>
                      || std::is_same_v<ObTemplateRowkey, ObDatumRowkey>,
                  "only support ObDatumRowkey and ObStoreRowkey");
  }

  return ret;
}

template <typename ObRange>
int ObPartitionMultiRangeSpliterHelper::construct_range(const ObDatumRowkey &start_key,
                                                        const ObDatumRowkey &end_key,
                                                        const ObBorderFlag &flag,
                                                        const bool for_compaction,
                                                        ObRange &range)
{
  int ret = OB_SUCCESS;

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(deepcopy_rowkey(start_key,
                                     for_compaction,
                                     const_cast<ObRange &>(range).get_start_key()))) {
  } else if (OB_FAIL(deepcopy_rowkey(end_key,
                                     for_compaction,
                                     const_cast<ObRange &>(range).get_end_key()))) {
  } else {
    range.set_border_flag(flag);

    if constexpr (std::is_same_v<ObRange, ObStoreRange>) {
      range.set_table_id(table_id_);
    }
  }

  return ret;
}

template <typename ObRange>
int ObPartitionMultiRangeSpliterHelper::construct_and_push_range(
    const ObDatumRowkey *start_key,
    const ObDatumRowkey *end_key,
    const ObBorderFlag &flag,
    const bool for_compaction,
    ObIArray<ObRange> &ranges)
{
  int ret = OB_SUCCESS;

  ObRange range;
  bool is_equal = false;

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(start_key) || OB_ISNULL(end_key)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(start_key->equal(*end_key, read_info_->get_datum_utils(), is_equal))) {
  } else if (is_equal && !(flag.inclusive_start() && flag.inclusive_end())) {
    // empty range
  } else if (OB_FAIL(construct_range(*start_key, *end_key, flag, for_compaction, range))) {
  } else if (OB_FAIL(ranges.push_back(range))) {
  }

  return ret;
}

int ObPartitionMultiRangeSpliter::estimate_ranges_row_and_split(
    const ObIArray<ObPairStoreAndDatumRange> &sorted_ranges,
    const int64_t expected_task_count,
    const ObITableReadInfo &read_info,
    const ObIArray<ObITable *> &tables,
    ObIAllocator &allocator,
    ObIArray<ObSplitRangeHeapElementIter> &heap_element_iters,
    int64_t &estimate_rows_sum,
    const int64_t max_time,
    const int64_t range_precision)
{
  int ret = OB_SUCCESS;

  estimate_rows_sum = 0;

  if (OB_FAIL(heap_element_iters.reserve(tables.count()))) {
  }

  int64_t total_macro_block_cnt = 0;
  for (int64_t i = 0; OB_SUCC(ret) && i < tables.count(); i++) {
    ObITable *table = tables.at(i);
    if (table->is_sstable()) {
      ObSSTable *sstable = static_cast<ObSSTable *>(table);
      total_macro_block_cnt += sstable->get_data_macro_block_count();
    }
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < tables.count(); i++) {
    ObITable *table = tables.at(i);
    if (table->is_sstable()) {
      ObSSTable *sstable = static_cast<ObSSTable *>(table);
      int64_t open_index_block_limit
          = max(1,
                INDEX_BLOCK_PER_TIME * max_time * sstable->get_data_macro_block_count()
                    / total_macro_block_cnt);
      if (OB_FAIL(split_ranges_for_sstable(sorted_ranges,
                                           read_info,
                                           expected_task_count,
                                           open_index_block_limit,
                                           *sstable,
                                           allocator,
                                           heap_element_iters,
                                           estimate_rows_sum,
                                           range_precision))) {
      }
    } else if (table->is_data_memtable()) {
      memtable::ObMemtable *memtable = static_cast<memtable::ObMemtable *>(table);
      if (OB_FAIL(split_ranges_for_memtable(sorted_ranges,
                                            expected_task_count,
                                            *memtable,
                                            allocator,
                                            heap_element_iters,
                                            estimate_rows_sum,
                                            range_precision))) {
      }
    }
  }

  return ret;
}

int ObPartitionMultiRangeSpliter::split_ranges_for_sstable(
    const ObIArray<ObPairStoreAndDatumRange> &sorted_ranges,
    const ObITableReadInfo &read_info,
    const int64_t expected_task_count,
    const int64_t open_index_block_limit,
    ObSSTable &sstable,
    ObIAllocator &allocator,
    ObIArray<ObSplitRangeHeapElementIter> &heap_element_iters,
    int64_t &estimate_rows_sum,
    const int64_t range_precision)
{
  int ret = OB_SUCCESS;

  ObIndexBlockTreeTraverser traverser;
  ObMultiRangeRowEstimateContext row_estimate_context;
  ObMultiRangeSplitContext split_context;
  ObSplitRangeHeapElementIter *iter = nullptr;

  if (OB_ISNULL(iter = heap_element_iters.alloc_place_holder())) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(row_estimate_context.init(
                 sorted_ranges, read_info, /* need_sort */ false, range_precision))) {
  } else if (OB_FAIL(traverser.init(sstable, read_info))) {
  } else if (OB_FAIL(traverser.traverse(row_estimate_context, open_index_block_limit))) {
  } else if (FALSE_IT(estimate_rows_sum += row_estimate_context.get_row_count_sum())) {
  } else if (OB_FAIL(
                 split_context.init(sorted_ranges,
                                    read_info,
                                    calc_row_split_limit(row_estimate_context.get_row_count_sum(),
                                                         expected_task_count,
                                                         sorted_ranges.count()),
                                    allocator,
                                    row_estimate_context.get_ranges(),
                                    iter->get_split_ranges(),
                                    /* need_sort */ false,
                                    range_precision))) {
  } else if (FALSE_IT(traverser.reuse())) {
  } else if (OB_FAIL(traverser.traverse(split_context, open_index_block_limit))) {
  }

  return ret;
}

int ObPartitionMultiRangeSpliter::split_ranges_for_memtable(
    const ObIArray<ObPairStoreAndDatumRange> &ranges,
    const int64_t expected_task_count,
    memtable::ObMemtable &memtable,
    ObIAllocator &allocator,
    ObIArray<ObSplitRangeHeapElementIter> &heap_element_iters,
    int64_t &estimate_rows_sum,
    const int64_t range_precision)
{
  int ret = OB_SUCCESS;

  ObSplitRangeHeapElementIter *iter = nullptr;
  ObArray<int64_t> range_estimate_rows;
  int64_t rows_sum = 0;

  if (OB_ISNULL(iter = heap_element_iters.alloc_place_holder())) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } 

  // step 1. estimate rows
  int64_t sample_step = max(1, 100 / range_precision);
  int64_t next_sample_point = 0;
  int64_t last_estimate_rows = 0;
  for (int64_t i = 0; OB_SUCC(ret) && i < ranges.count(); i++) {
    int64_t estimate_bytes = 0;
    int64_t estimate_rows = 0;
    if (i >= next_sample_point) {
      if (OB_FAIL(memtable.estimate_phy_size(&ranges.at(i).origin_store_range_->get_start_key(),
                                             &ranges.at(i).origin_store_range_->get_end_key(),
                                             estimate_bytes,
                                             estimate_rows))) {
      } else {
        last_estimate_rows = estimate_rows;
        next_sample_point += sample_step;
      }
    } else {
      estimate_rows = last_estimate_rows;
    }

    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(range_estimate_rows.push_back(estimate_rows))) {
    } else {
      rows_sum += estimate_rows;
    }
  }

  // step 2. split range
  int64_t row_split_limit = calc_row_split_limit(rows_sum, expected_task_count, ranges.count());
  next_sample_point = 0;
  for (int64_t i = 0; OB_SUCC(ret) && i < ranges.count(); i++) {
    ObSEArray<ObStoreRange, 8> store_ranges;
    int64_t avg_split_range_rows = range_estimate_rows.at(i);

    if (i >= next_sample_point) {
      int64_t split_count = range_estimate_rows.at(i) / row_split_limit + 1;
      if (OB_FAIL(memtable.get_split_ranges(
              *ranges.at(i).origin_store_range_, split_count, store_ranges))) {
      } else {
        avg_split_range_rows = range_estimate_rows.at(i) / split_count;
        next_sample_point += sample_step;
      }
    } else {
      if (OB_FAIL(store_ranges.push_back(*ranges.at(i).origin_store_range_))) {
      }
    }
    
    if (OB_FAIL(ret)) {
    } else {
      for (int j = 0; OB_SUCC(ret) && j < store_ranges.count(); j++) {
        ObSplitRangeInfo *info = nullptr;

        if (OB_ISNULL(info = iter->get_split_ranges().alloc_place_holder())) {
          ret = OB_ALLOCATE_MEMORY_FAILED;
        } else if (OB_FAIL(info->split_rowkey_.from_rowkey(
                       store_ranges.at(j).get_end_key().get_rowkey(), allocator))) {
        } else {
          info->row_count_ = avg_split_range_rows;
          info->origin_range_ = &ranges.at(i).datum_range_;
          info->is_range_end_split_ = (j == store_ranges.count() - 1);
        }
      }
    }
  }

  if (OB_FAIL(ret)) {
  } else {
    estimate_rows_sum += rows_sum;
  }

  return ret;
}

int ObPartitionMultiRangeSpliter::build_heap(
    ObIArray<ObSplitRangeHeapElementIter> &heap_element_iters,
    ObBinaryHeap<ObSplitRangeHeapElement, ObSplitRangeHeapElementCompator> &heap)
{
  int ret = OB_SUCCESS;

  for (int64_t i = 0; OB_SUCC(ret) && i < heap_element_iters.count(); i++) {
    ObSplitRangeHeapElementIter &iter = heap_element_iters.at(i);
    ObSplitRangeHeapElement element;
    if (OB_FAIL(iter.get_next(element))) {
      if (ret != OB_ITER_END) {
      } else {
        ret = OB_SUCCESS;
      }
    } else if (OB_FAIL(heap.push(element))) {
    }
  }

  return ret;
}

template <typename ObRange>
int ObPartitionMultiRangeSpliter::do_task_split_algorithm(
    const ObIArray<ObStoreRange> &ranges,
    const ObITableReadInfo &read_info,
    const int64_t expected_task_count,
    const int64_t avg_task_row_count,
    ObIAllocator &allocator,
    ObBinaryHeap<ObSplitRangeHeapElement, ObSplitRangeHeapElementCompator> &heap,
    ObArrayArray<ObRange> &multi_range_split_array,
    const bool for_compaction)
{
  int ret = OB_SUCCESS;

  ObPartitionMultiRangeSpliterHelper helper;

  ObSEArray<ObRange, 8> one_task_ranges;
  const ObDatumRange *last_origin_range = nullptr;
  const ObDatumRowkey *start_key = nullptr, *end_key = nullptr;
  ObBorderFlag flag;
  int64_t curr_task_rows_sum = 0;
  int64_t pushed_task_count = 0;

  int64_t total_row_count = avg_task_row_count * expected_task_count;
  int64_t curr_avg_row_count = avg_task_row_count;
  int64_t high_task_row_count = max(1.0, (1.0 + (1.0 / SPLIT_RANGE_FACTOR / 2.0)) * curr_avg_row_count);
  int64_t low_task_row_count = max(1.0, (1.0 - (1.0 / SPLIT_RANGE_FACTOR / 2.0)) * curr_avg_row_count);

  if (OB_FAIL(helper.init(allocator, read_info, ranges))) {
  }

  while (OB_SUCC(ret) && !heap.empty()) {
    ObSplitRangeHeapElement element = heap.top();

    if (pushed_task_count == expected_task_count - 1) {
      // all remain range should push into the last task
    } else if (curr_task_rows_sum >= curr_avg_row_count
               || (curr_task_rows_sum >= low_task_row_count
                   && curr_task_rows_sum + element.split_range_info_->row_count_ >= high_task_row_count)) {
      // split one task
      if (OB_FAIL(helper.construct_and_push_range(
              start_key, end_key, flag, for_compaction, one_task_ranges))) {
      } else if (!one_task_ranges.empty() && OB_FAIL(multi_range_split_array.push_back(one_task_ranges))) {
        // if there are lots of multi-version same rowkey, the one_task_ranges may be empty
      } else {
        total_row_count -= curr_task_rows_sum;

        pushed_task_count++; // only used for calculate avg_row_count, don't care about the actual task count
        one_task_ranges.reset();
        curr_task_rows_sum = 0;
        start_key = end_key;
        flag.unset_inclusive_start();
        flag.unset_inclusive_end();

        curr_avg_row_count = max(1, total_row_count / (expected_task_count - pushed_task_count));
        high_task_row_count = max(1.0, (1.0 + (1.0 / SPLIT_RANGE_FACTOR / 2.0)) * curr_avg_row_count);
        low_task_row_count = max(1.0, (1.0 - (1.0 / SPLIT_RANGE_FACTOR / 2.0)) * curr_avg_row_count);
      }
    }

    // the range is broken, must be separated
    if (OB_FAIL(ret)) {
    } else if (last_origin_range != nullptr
               && element.split_range_info_->origin_range_ != last_origin_range) {
      if (OB_FAIL(helper.construct_and_push_range(
              start_key, end_key, flag, for_compaction, one_task_ranges))) {
      }
      last_origin_range = nullptr;
      start_key = end_key = nullptr;
      flag.unset_inclusive_start();
      flag.unset_inclusive_end();
    }

    // a separated new range, do init
    if (OB_FAIL(ret)) {
    } else if (nullptr == last_origin_range) {
      last_origin_range = element.split_range_info_->origin_range_;
      start_key = &element.split_range_info_->origin_range_->get_start_key();
      element.split_range_info_->origin_range_->is_left_closed() ? flag.set_inclusive_start()
                                                                 : flag.unset_inclusive_start();
    }

    // update curr endkey and curr_task_rows_sum
    if (OB_FAIL(ret)) {
    } else {
      end_key = &element.split_range_info_->split_rowkey_;
      curr_task_rows_sum += element.split_range_info_->row_count_;

      if (element.split_range_info_->is_range_end_split_) {
        element.split_range_info_->origin_range_->is_right_closed() ? flag.set_inclusive_end()
                                                                    : flag.unset_inclusive_end();
      } else {
        flag.set_inclusive_end();
      }
    }

    // push new element
    ObSplitRangeHeapElement new_element;
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(heap.pop())) {
    } else if (OB_FAIL(element.iter_->get_next(new_element))) {
      if (ret != OB_ITER_END) {
      } else {
        ret = OB_SUCCESS;
      }
    } else if (OB_FAIL(heap.push(new_element))) {
    }
  }

  // make remain ranges into a task
  if (OB_SUCC(ret)) {
    if (OB_FAIL(helper.construct_and_push_range(
            start_key, end_key, flag, for_compaction, one_task_ranges))) {
    } else if (!one_task_ranges.empty() && OB_FAIL(multi_range_split_array.push_back(one_task_ranges))) {
    }
  }

  return ret;
}

template <typename ObRange>
int ObPartitionMultiRangeSpliter::build_range_array(const ObIArray<ObStoreRange> &ranges,
                                                    const int64_t expected_task_count,
                                                    const ObITableReadInfo &index_read_info,
                                                    const ObIArray<ObITable *> &tables,
                                                    ObIAllocator &allocator,
                                                    ObArrayArray<ObRange> &multi_range_split_array,
                                                    const bool for_compaction,
                                                    const int64_t max_time,
                                                    const int64_t range_precision)
{
  int ret = OB_SUCCESS;

  ObArenaAllocator tmp_allocator;
  ObArray<ObPairStoreAndDatumRange> sorted_ranges;
  ObArray<ObSplitRangeHeapElementIter> heap_element_iters;
  ObSplitRangeHeapElementCompator cmp(index_read_info);
  ObBinaryHeap<ObSplitRangeHeapElement, ObSplitRangeHeapElementCompator> heap(cmp);

  int64_t estimate_rows_sum = 0;

  if (OB_FAIL(transform_to_datum_range_and_sort(ranges, index_read_info, allocator, sorted_ranges))) {
  } else if (OB_FAIL(estimate_ranges_row_and_split(sorted_ranges,
                                                   expected_task_count,
                                                   index_read_info,
                                                   tables,
                                                   tmp_allocator,
                                                   heap_element_iters,
                                                   estimate_rows_sum,
                                                   max_time,
                                                   range_precision))) {
  } else if (OB_FAIL(build_heap(heap_element_iters, heap))) {
  } else if (OB_FAIL(do_task_split_algorithm(ranges,
                                             index_read_info,
                                             expected_task_count,
                                             max(1, estimate_rows_sum / expected_task_count),
                                             allocator,
                                             heap,
                                             multi_range_split_array,
                                             for_compaction))) {
  }

  return ret;
}

bool ObPartitionMultiRangeSpliter::all_range_is_single_rowkey(const ObIArray<ObStoreRange> &ranges)
{
  bool all_single_rowkey = true;

  for (int i = 0; i < ranges.count(); i++) {
    if (!ranges.at(i).is_single_rowkey()) {
      all_single_rowkey = false;
      break;
    }
  }

  return all_single_rowkey;
}

void ObPartitionMultiRangeSpliter::recalc_range_precision(const ObIArray<ObStoreRange> &ranges,
                                                          int64_t &range_precision)
{
  if (range_precision == DEFAULT_DYNAMIC_RANGE_PRECISION_HINT) {
    const int64_t need_sample_range_limit = 20;
    range_precision = ranges.count() > need_sample_range_limit
                          ? need_sample_range_limit * 100 / ranges.count()
                          : 100;
  }
}

int ObPartitionMultiRangeSpliter::get_multi_range_size(const ObIArray<ObStoreRange> &ranges,
                                                       const ObITableReadInfo &index_read_info,
                                                       const ObIArray<ObITable *> &tables,
                                                       int64_t &total_size,
                                                       const int64_t max_time,
                                                       int64_t range_precision)
{
  int ret = OB_SUCCESS;

  total_size = 0;
  int64_t unused_total_row_count = 0;
  int64_t unused_total_macro_block_count = 0;

  if (OB_UNLIKELY(!index_read_info.is_valid() || range_precision < 0 || range_precision > 100
                  || max_time <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (ranges.empty()) {
    // do nothing
  } else if (tables.empty()) {
    // only small tables
  } else if (FALSE_IT(recalc_range_precision(ranges, range_precision))) {
  } else if (OB_FAIL(estimate_ranges_info(ranges,
                                          index_read_info,
                                          tables,
                                          total_size,
                                          unused_total_row_count,
                                          unused_total_macro_block_count,
                                          max_time,
                                          range_precision))) {
  }

  return ret;
}

int ObPartitionMultiRangeSpliter::get_multi_range_size(const ObIArray<ObStoreRange> &ranges,
                                                       const ObITableReadInfo &index_read_info,
                                                       ObTableStoreIterator &table_iter,
                                                       int64_t &total_size,
                                                       const int64_t max_time,
                                                       int64_t range_precision)
{
  int ret = OB_SUCCESS;

  total_size = 0;

  ObSEArray<ObITable *, 8> tables;

  if (OB_UNLIKELY(0 == table_iter.count())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (FALSE_IT(recalc_range_precision(ranges, range_precision))) {
  } else if (OB_FAIL(get_tables(table_iter, tables))) {
  } else if (OB_FAIL(get_multi_range_size(
                 ranges, index_read_info, tables, total_size, max_time, range_precision))) {
  }

  return ret;
}

int ObPartitionMultiRangeSpliter::estimate_ranges_info(const ObIArray<ObStoreRange> &ranges,
                                                       const ObITableReadInfo &read_info,
                                                       const ObIArray<ObITable *> &tables,
                                                       int64_t &total_size,
                                                       int64_t &total_row_count,
                                                       int64_t &total_macro_block_count,
                                                       const int64_t max_time,
                                                       const int64_t range_precision)
{
  int ret = OB_SUCCESS;

  ObArenaAllocator allocator;
  ObArray<ObStoreRange> sampled_ranges;
  ObArray<ObPairStoreAndDatumRange> sorted_ranges;

  total_size = 0;
  total_row_count = 0;
  total_macro_block_count = 0;
  int64_t memtable_total_size = 0;

  if (OB_FAIL(sampled_ranges.reserve(ranges.count()))) {
  } else {
    int64_t sample_step = max(1, 100 / range_precision);
    for (int64_t i = 0; OB_SUCC(ret) && i < ranges.count(); i += sample_step) {
      if (OB_FAIL(sampled_ranges.push_back(ranges.at(i)))) {
      }
    }
  }

  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(transform_to_datum_range_and_sort(
                 sampled_ranges, read_info, allocator, sorted_ranges))) {
  } else {
    int64_t total_macro_block_cnt = 0;
    for (int64_t i = 0; OB_SUCC(ret) && i < tables.count(); i++) {
      ObITable *table = tables.at(i);
      if (table->is_sstable()) {
        ObSSTable *sstable = static_cast<ObSSTable *>(table);
        total_macro_block_cnt += sstable->get_data_macro_block_count();
      }
    }

    for (int64_t i = 0; OB_SUCC(ret) && i < tables.count(); i++) {
      ObITable *table = tables.at(i);
      if (table->is_sstable()) {
        ObSSTable *sstable = static_cast<ObSSTable *>(table);
        ObIndexBlockTreeTraverser traverser;
        ObMultiRangeInfoEstimateContext info_estimate_context;

        if (sstable->is_empty() || total_macro_block_cnt == 0) {
          // empty sstable, skip
        } else if (OB_FAIL(info_estimate_context.init(sorted_ranges, read_info, false))) {
        } else if (OB_FAIL(traverser.init(*sstable, read_info))) {
        } else if (OB_FAIL(traverser.traverse(
                       info_estimate_context,
                       max(1,
                           INDEX_BLOCK_PER_TIME * max_time * sstable->get_data_macro_block_count()
                               / total_macro_block_cnt)))) {
        } else {
          total_size += info_estimate_context.get_total_size();
          total_row_count += info_estimate_context.get_total_row_count();
          total_macro_block_count += info_estimate_context.get_total_macro_block_count();
        }
      } else if (table->is_data_memtable()) {
        memtable::ObMemtable *memtable = static_cast<memtable::ObMemtable *>(table);

        for (int64_t j = 0; OB_SUCC(ret) && j < sampled_ranges.count(); j++) {
          int64_t estimate_bytes = 0;
          int64_t estimate_rows = 0;

          if (OB_FAIL(memtable->estimate_phy_size(&sampled_ranges.at(j).get_start_key(),
                                                  &sampled_ranges.at(j).get_end_key(),
                                                  estimate_bytes,
                                                  estimate_rows))) {
          } else {
            memtable_total_size += estimate_bytes;
            total_size += estimate_bytes;
            total_row_count += estimate_rows;
            // total_macro_block_count += 0; // memtable don't have macro block
          }
        }
      }
    }
  }

  if (OB_FAIL(ret)) {
  } else {
    total_size = total_size * ranges.count() / sampled_ranges.count();
    total_row_count = total_row_count * ranges.count() / sampled_ranges.count();
    total_macro_block_count
        = total_macro_block_count >= sampled_ranges.count()
              ? total_macro_block_count * ranges.count() / sampled_ranges.count()
              : total_macro_block_count;

    // TODO(menglan): adapt now sql implement
    constexpr int64_t ONE_TASK_ROW_COUNT = 65536;
    total_size
        = max(total_size,
              max(total_macro_block_count * OB_DEFAULT_MACRO_BLOCK_SIZE + memtable_total_size,
                  (total_row_count / ONE_TASK_ROW_COUNT + 1) * OB_DEFAULT_MACRO_BLOCK_SIZE));
  }

  return ret;
}

template <typename ObRange>
int ObPartitionMultiRangeSpliter::get_split_multi_ranges(
    const ObIArray<ObStoreRange> &ranges,
    const int64_t expected_task_count,
    const ObITableReadInfo &index_read_info,
    const ObIArray<ObITable *> &tables,
    ObIAllocator &allocator,
    ObArrayArray<ObRange> &multi_range_split_array,
    const bool for_compaction,
    const int64_t max_time,
    int64_t range_precision)
{
  int ret = OB_SUCCESS;
  int64_t start_time_ms = ObTimeUtility::current_time_ms();

  multi_range_split_array.reset();

  int64_t fast_split_range_task_count = 0;

  if (OB_UNLIKELY(expected_task_count <= 0 || max_time <= 0 || range_precision < 0
                  || range_precision > 100)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (FALSE_IT(recalc_range_precision(ranges, range_precision))) {
  } else if (ranges.empty()) {
    // do nothing
  } else if (tables.empty()) {
    // only small tables
    fast_split_range_task_count = 1;
  } else if (OB_UNLIKELY(expected_task_count == 1)) {
    // only one task
    fast_split_range_task_count = 1;
  } else if (all_range_is_single_rowkey(ranges)) {
    // all single rowkey
    fast_split_range_task_count = min(ranges.count(), expected_task_count);
  }

  if (OB_FAIL(ret)) {
  } else if (fast_split_range_task_count > 0) {
    if (OB_FAIL(fast_build_range_array(
            ranges, fast_split_range_task_count, allocator, multi_range_split_array))) {
    }
  } else if (OB_FAIL(build_range_array(ranges,
                                       expected_task_count,
                                       index_read_info,
                                       tables,
                                       allocator,
                                       multi_range_split_array,
                                       for_compaction,
                                       max_time,
                                       range_precision))) {
  }

  int64_t end_time_ms = ObTimeUtility::current_time_ms();
  return ret;
}

template <typename ObRange>
int ObPartitionMultiRangeSpliter::get_split_multi_ranges(
    const ObIArray<ObStoreRange> &ranges,
    const int64_t expected_task_count,
    const ObITableReadInfo &index_read_info,
    ObTableStoreIterator &table_iter,
    ObIAllocator &allocator,
    ObArrayArray<ObRange> &multi_range_split_array,
    const bool for_compaction,
    const int64_t max_time,
    int64_t range_precision)
{
  int ret = OB_SUCCESS;

  ObSEArray<ObITable *, 8> tables;

  if (OB_UNLIKELY(0 == table_iter.count())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (FALSE_IT(recalc_range_precision(ranges, range_precision))) {
  } else if (OB_FAIL(get_tables(table_iter, tables))) {
  } else if (OB_FAIL(get_split_multi_ranges(ranges,
                                            expected_task_count,
                                            index_read_info,
                                            tables,
                                            allocator,
                                            multi_range_split_array,
                                            for_compaction,
                                            max_time,
                                            range_precision))) {
  }

  return ret;
}

template int ObPartitionMultiRangeSpliter::get_split_multi_ranges(const ObIArray<ObStoreRange> &,
                                                                  const int64_t,
                                                                  const ObITableReadInfo &,
                                                                  ObTableStoreIterator &,
                                                                  ObIAllocator &,
                                                                  ObArrayArray<ObStoreRange> &,
                                                                  const bool,
                                                                  const int64_t,
                                                                  const int64_t);

template int ObPartitionMultiRangeSpliter::get_split_multi_ranges(const ObIArray<ObStoreRange> &,
                                                                  const int64_t,
                                                                  const ObITableReadInfo &,
                                                                  ObTableStoreIterator &,
                                                                  ObIAllocator &,
                                                                  ObArrayArray<ObDatumRange> &,
                                                                  const bool,
                                                                  const int64_t,
                                                                  const int64_t);

}
}
