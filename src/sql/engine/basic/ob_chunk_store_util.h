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


#pragma once

#include "share/ob_define.h"

namespace oceanbase
{
namespace sql
{

class ObChunkStoreUtil
{
public:
  static int alloc_dir_id(int64_t &dir_id);

  template <typename Block, typename RowIterator, typename StoredRow>
  static int get_row(const bool is_initialized, RowIterator &it, const StoredRow *&sr)
  {
    int ret = OB_SUCCESS;
    if (!is_initialized || NULL == it.cur_iter_blk_) {
      ret = OB_NOT_INIT;
    } else {
      if (OB_UNLIKELY(!it.cur_blk_has_next())) {
        if (OB_UNLIKELY(Block::MAGIC == it.cur_iter_blk_->magic_)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (it.cur_iter_blk_->get_next() != NULL) {
          it.cur_iter_blk_ = it.cur_iter_blk_->get_next();
          it.cur_row_in_blk_ = 0;
          it.cur_pos_in_blk_ = 0;
          it.cur_nth_block_++;
        } else if (it.cur_nth_block_ != it.n_blocks_ - 1) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          ret = OB_ITER_END;
        }
      }
      if (OB_SUCC(ret)) {
        if (OB_FAIL(it.cur_iter_blk_->get_store_row(it.cur_pos_in_blk_, sr))) {
        } else {
          it.cur_row_in_blk_++;
        }
      }
    }
    return ret;
  }

  template <typename BlockBuffer, typename Block>
  static int init_block_buffer(void *mem, const int64_t size, Block *&block)
  {
    int ret = OB_SUCCESS;
    block = new (mem) Block;
    BlockBuffer *blkbuf = new(static_cast<char *>(mem) + size - sizeof(BlockBuffer)) BlockBuffer;
    if (OB_FAIL(blkbuf->init(static_cast<char *>(mem), size))) {
    } else {
      if (OB_FAIL(blkbuf->advance(sizeof(Block)))) {
      } else {
        block->set_block_size(static_cast<uint32_t>(blkbuf->capacity()));
        block->next_ = NULL;
        block->rows_ = 0;
      }
    }
    return ret;
  }

  template <typename Store>
  static bool find_block_can_hold(Store &store, const int64_t size, bool &need_shrink)
  {
    bool found = false;
    need_shrink = false;
    if (NULL != store.cur_blk_ && size <= store.cur_blk_->get_buffer()->remain()) {
      found = true;
    } else if (store.free_list_.get_size() > 0 && store.default_block_size_ >= size) {
      typename Store::Block *next = store.free_list_.remove_first();
      SQL_ENG_LOG(DEBUG, "reuse block", K(next), K(*next), K(next->get_buffer()), K(*next->get_buffer()));
      found = true;
      store.use_block(next);
      store.blocks_.add_last(next);
      store.n_blocks_++;
    } else if (store.mem_limit_ > 0 && store.mem_hold_ > store.mem_used_
               && store.mem_hold_ + size > store.mem_limit_) {
      need_shrink = true;
    }
    return found;
  }

  template <typename StoredRow, typename Block>
  static int swizzle_rows(Block &block, int64_t *col_cnt)
  {
    int ret = OB_SUCCESS;
    int64_t cur_pos = 0;
    uint32_t i = 0;
    StoredRow *sr = NULL;
    while (OB_SUCC(ret) && cur_pos < block.blk_size_ && i < block.rows_) {
      sr = reinterpret_cast<StoredRow *>(&block.payload_[cur_pos]);
      sr->swizzling();
      cur_pos += sr->row_size_;
      i++;
    }

    if (OB_SUCC(ret) && NULL != sr && NULL != col_cnt) {
      *col_cnt = sr->cnt_;
    }
    return ret;
  }

  template <typename StoredRow, typename Block>
  static int unswizzle_rows(Block &block)
  {
    int ret = OB_SUCCESS;
    int64_t cur_pos = 0;
    uint32_t i = 0;
    while (OB_SUCC(ret) && cur_pos < block.blk_size_ && i < block.rows_) {
      StoredRow *sr = reinterpret_cast<StoredRow *>(block.payload_ + cur_pos);
      sr->unswizzling();
      cur_pos += sr->row_size_;
      i++;
    }
    return ret;
  }

  template <typename Block, typename StoredRow>
  static int read_block_row(Block &block, int64_t &cur_pos, const StoredRow *&sr)
  {
    int ret = OB_SUCCESS;
    if (cur_pos >= block.blk_size_) {
      ret = OB_INDEX_OUT_OF_RANGE;
    } else {
      StoredRow *row = reinterpret_cast<StoredRow *>(&block.payload_[cur_pos]);
      cur_pos += row->row_size_;
      sr = row;
    }
    return ret;
  }

  template <typename BlockBuffer>
  static int init_buffer(BlockBuffer &buffer, char *buf, const int64_t buf_size)
  {
    int ret = OB_SUCCESS;
    if (NULL == buf || buf_size <= 0) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      buffer.data_ = buf;
      buffer.cur_pos_ = 0;
      buffer.cap_ = buf_size - sizeof(BlockBuffer);
    }
    return ret;
  }

  template <typename BlockBuffer>
  static int advance_buffer(BlockBuffer &buffer, const int64_t size)
  {
    int ret = common::OB_SUCCESS;
    if (size < -buffer.cur_pos_) {
      //overflow
      ret = common::OB_INVALID_ARGUMENT;
      SQL_ENG_LOG(WARN, "invalid argument", K(size), "cur_pos", buffer.cur_pos_);
    } else if (size > buffer.remain()) {
      ret = common::OB_BUF_NOT_ENOUGH;
      SQL_ENG_LOG(WARN, "buffer not enough", K(size), "remain", buffer.remain());
    } else {
      buffer.cur_pos_ += size;
    }
    return ret;
  }

  static int get_timeout(int64_t &timeout_ms);

  static bool need_dump(const int64_t mem_limit, const int64_t mem_used, const int64_t extra_size);

  static int ensure_dir_id(int64_t &dir_id);

  template <typename Store>
  static void remove_added_blocks(Store &store)
  {
    store.blocks_.reset();
    store.n_blocks_ = 0;
    store.row_cnt_ = 0;
  }
};

} // namespace sql
} // namespace oceanbase
