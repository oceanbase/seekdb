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

#ifndef OBDEV_SRC_SQL_DAS_ITER_OB_DAS_LOOKUP_ITER_H_
#define OBDEV_SRC_SQL_DAS_ITER_OB_DAS_LOOKUP_ITER_H_

#include <algorithm>
#include "sql/das/iter/ob_das_iter.h"
#include "lib/utility/ob_tracepoint.h"
namespace oceanbase
{
using namespace common;
namespace sql
{

class ObDASBaseCtDef;
class ObDASBaseRtDef;
class ObDASScanCtDef;
class ObDASScanRtDef;

struct ObDASLookupIterParam : public ObDASIterParam
{
public:
  static const int64_t LOCAL_LOOKUP_ITER_DEFAULT_BATCH_ROW_COUNT = 1000;
  static const int64_t GLOBAL_LOOKUP_ITER_DEFAULT_BATCH_ROW_COUNT = 10000;

  ObDASLookupIterParam(bool is_global_index)
    : ObDASIterParam(is_global_index ? DAS_ITER_GLOBAL_LOOKUP : DAS_ITER_LOCAL_LOOKUP),
      default_batch_row_count_(is_global_index ? GLOBAL_LOOKUP_ITER_DEFAULT_BATCH_ROW_COUNT : LOCAL_LOOKUP_ITER_DEFAULT_BATCH_ROW_COUNT),
      index_ctdef_(nullptr),
      index_rtdef_(nullptr),
      lookup_ctdef_(nullptr),
      lookup_rtdef_(nullptr),
      index_table_iter_(nullptr),
      data_table_iter_(nullptr),
      rowkey_exprs_(nullptr)
  {}
  int64_t default_batch_row_count_;
  const ObDASBaseCtDef *index_ctdef_;
  ObDASBaseRtDef *index_rtdef_;
  const ObDASScanCtDef *lookup_ctdef_;
  ObDASScanRtDef *lookup_rtdef_;
  ObDASIter *index_table_iter_;
  ObDASIter *data_table_iter_;
  const ExprFixedArray *rowkey_exprs_;

  virtual bool is_valid() const override
  {
    return ObDASIterParam::is_valid()
        && index_table_iter_ != nullptr && data_table_iter_ != nullptr
        && index_ctdef_ != nullptr && index_rtdef_ != nullptr
        && lookup_ctdef_ != nullptr && lookup_rtdef_ != nullptr && rowkey_exprs_ != nullptr;
  }
};

class ObDASLookupIter : public ObDASIter
{
public:
  ObDASLookupIter(const ObDASIterType type = ObDASIterType::DAS_ITER_INVALID)
    : ObDASIter(type),
      index_ctdef_(nullptr),
      index_rtdef_(nullptr),
      lookup_ctdef_(nullptr),
      lookup_rtdef_(nullptr),
      rowkey_exprs_(),
      index_table_iter_(nullptr),
      data_table_iter_(nullptr),
      lookup_rowkey_cnt_(0),
      lookup_row_cnt_(0),
      state_(INDEX_SCAN),
      index_end_(false),
      default_batch_row_count_(0),
      lookup_memctx_()
  {}
  virtual ~ObDASLookupIter() {}

  INHERIT_TO_STRING_KV("ObDASIter", ObDASIter, K_(state), K_(index_end), K_(default_batch_row_count));

protected:
  virtual int inner_init(ObDASIterParam &param) override;
  virtual int inner_reuse() override;
  virtual int inner_release() override;
  virtual int inner_get_next_row() override;
  virtual int inner_get_next_rows(int64_t &count, int64_t capacity) override;
  virtual void reset_lookup_state();
  virtual int add_rowkey() = 0;
  virtual int add_rowkeys(int64_t count);
  virtual int do_index_lookup() = 0;
  virtual int check_index_lookup() = 0;
  int read_lookup_batch(int64_t &count, int64_t capacity, bool &get_next_rows);
  int start_lookup_output()
  {
    const int ret = do_index_lookup();
    if (OB_SUCCESS == ret) {
      state_ = OUTPUT_ROWS;
    }
    return ret;
  }

  template <typename SaveProjection, typename RestoreProjection>
  int read_next_lookup_row(
      int64_t row_batch_count, SaveProjection save_projection, RestoreProjection restore_projection);
  template <typename SaveProjection, typename RestoreProjection>
  int read_next_lookup_rows(
      int64_t &count, int64_t capacity, int64_t row_batch_count, int64_t index_capacity_limit,
      SaveProjection save_projection, RestoreProjection restore_projection);

  static int64_t lookup_row_batch_limit(const int64_t &default_count);

protected:
  enum LookupState : uint32_t
  {
    INDEX_SCAN,
    DO_LOOKUP,
    OUTPUT_ROWS,
    FINISHED
  };

  const ObDASBaseCtDef *index_ctdef_;
  ObDASBaseRtDef *index_rtdef_;
  const ObDASScanCtDef *lookup_ctdef_;
  ObDASScanRtDef *lookup_rtdef_;
  common::ObSEArray<ObExpr*, 2>  rowkey_exprs_;
  ObDASIter *index_table_iter_;
  ObDASIter *data_table_iter_;
  int64_t lookup_rowkey_cnt_;
  int64_t lookup_row_cnt_;
  LookupState state_;
  bool index_end_;
  int64_t default_batch_row_count_;
  int build_lookup_range(ObNewRange &range);
  int build_trans_info_datum(const ObExpr *trans_info_expr, ObDatum *&datum_ptr);
  common::ObArenaAllocator &get_arena_allocator() { return lookup_memctx_->get_arena_allocator(); }
  lib::MemoryContext lookup_memctx_;
};

template <typename SaveProjection, typename RestoreProjection>
int ObDASLookupIter::read_next_lookup_row(
    const int64_t row_batch_count, SaveProjection save_projection, RestoreProjection restore_projection)
{
  int ret = OB_SUCCESS;
  bool got_next_row = false;
  do {
    switch (state_) {
      case INDEX_SCAN: {
        reset_lookup_state();
        while (OB_SUCC(ret) && !index_end_ && lookup_rowkey_cnt_ < row_batch_count) {
          index_table_iter_->clear_evaluated_flag();
          if (OB_FAIL(index_table_iter_->get_next_row())) {
            if (OB_UNLIKELY(OB_ITER_END != ret)) {
            } else {
              index_end_ = true;
              ret = OB_SUCCESS;
            }
          } else if (OB_FAIL(add_rowkey())) {
          } else if (OB_FAIL(save_projection())) {
          } else {
            ++lookup_rowkey_cnt_;
          }
        }

        if (OB_SUCC(ret)) {
          if (OB_LIKELY(lookup_rowkey_cnt_ > 0)) {
            state_ = DO_LOOKUP;
          } else {
            state_ = FINISHED;
          }
        }
        break;
      }

      case DO_LOOKUP: {
        ret = start_lookup_output();
        break;
      }

      case OUTPUT_ROWS: {
        data_table_iter_->clear_evaluated_flag();
        if (OB_FAIL(data_table_iter_->get_next_row())) {
          if (OB_LIKELY(OB_ITER_END == ret)) {
            ret = OB_SUCCESS;
            if (OB_FAIL(check_index_lookup())) {
            } else {
              state_ = INDEX_SCAN;
            }
          } else {
          }
        } else {
          got_next_row = true;
          ++lookup_row_cnt_;
          ret = restore_projection();
        }
        break;
      }

      case FINISHED: {
        ret = OB_ITER_END;
        break;
      }
      default: {
        ret = OB_ERR_UNEXPECTED;
        SQL_DAS_LOG(WARN, "unexpected lookup state", K_(state));
      }
    }
  } while (!got_next_row && OB_SUCC(ret));

  return ret;
}

template <typename SaveProjection, typename RestoreProjection>
int ObDASLookupIter::read_next_lookup_rows(
    int64_t &count, const int64_t capacity, const int64_t row_batch_count,
    const int64_t index_capacity_limit, SaveProjection save_projection, RestoreProjection restore_projection)
{
  int ret = OB_SUCCESS;
  bool get_next_rows = false;
  do {
    switch (state_) {
      case INDEX_SCAN: {
        reset_lookup_state();
        int64_t storage_count = 0;
        int64_t index_capacity = 0;
        while (OB_SUCC(ret) && !index_end_ && lookup_rowkey_cnt_ < row_batch_count) {
          storage_count = 0;
          index_capacity = std::min(index_capacity_limit, std::min(max_size_, row_batch_count - lookup_rowkey_cnt_));
          index_table_iter_->clear_evaluated_flag();
          if (OB_FAIL(index_table_iter_->get_next_rows(storage_count, index_capacity))) {
            if (OB_UNLIKELY(OB_ITER_END != ret)) {
            } else {
              if (storage_count == 0) {
                index_end_ = true;
              }
              ret = OB_SUCCESS;
            }
          }
          if (OB_SUCC(ret) && storage_count > 0) {
            if (OB_FAIL(add_rowkeys(storage_count))) {
            } else if (OB_FAIL(save_projection(storage_count))) {
            } else {
              lookup_rowkey_cnt_ += storage_count;
            }
          }
        }

        if (OB_SUCC(ret)) {
          if (OB_LIKELY(lookup_rowkey_cnt_ > 0)) {
            state_ = DO_LOOKUP;
          } else {
            state_ = FINISHED;
          }
        }
        break;
      }

      case DO_LOOKUP: {
        ret = start_lookup_output();
        break;
      }

      case OUTPUT_ROWS: {
        ret = read_lookup_batch(count, capacity, get_next_rows);
        if (OB_SUCC(ret) && get_next_rows) {
          ret = restore_projection(count);
        }
        break;
      }

      case FINISHED: {
        ret = OB_ITER_END;
        break;
      }
    }
  } while (!get_next_rows && OB_SUCC(ret));

  return ret;
}

}  // namespace sql
}  // namespace oceanbase

#endif /* OBDEV_SRC_SQL_DAS_ITER_OB_DAS_LOOKUP_ITER_H_ */
