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
#include "share/vector/ob_bit_vector.h"
#include "lib/alloc/ob_iallocator.h"
#include "lib/utility/ob_print_utils.h"

namespace oceanbase
{
namespace sql
{

class ObChunkStoreUtil
{
public:
  template <typename Block>
  struct BlockList
  {
  public:
    BlockList() : head_(NULL), last_(NULL), size_(0) {}
    inline int64_t get_size() const { return size_; }
    inline bool is_empty() const { return size_ == 0; }
    inline Block* get_first() const { return head_; }
    inline void reset() { size_ = 0; head_ = NULL; last_ = NULL; }

    inline void add_last(Block* blk)
    {
      if (NULL == head_) {
        head_ = blk;
        last_ = blk;
        blk->next_ = NULL;
      } else {
        last_->next_ = blk;
        blk->next_ = NULL;
        last_ = blk;
      }
      size_++;
    }

    inline Block* remove_first() {
      Block* cur = head_;
      if (NULL != head_) {
        head_ = head_->next_;
        cur->next_ = NULL;
        size_--;
        if (0 == size_) {
          last_ = NULL;
        }
      }
      return cur;
    }
    TO_STRING_KV(K_(size), K_(head), K_(last), K_(*head), K_(last));
  private:
    Block* head_;
    Block* last_;
    int64_t size_;
  };

  class IterationAge
  {
  public:
    IterationAge() : age_(0) {}
    int64_t get(void) const { return age_; }
    void inc(void) { age_ += 1; }
  private:
    int64_t age_;
  };

  template <typename Age>
  static void begin_new_batch(Age *&age, IterationAge &inner_age)
  {
    if (nullptr == age) {
      age = &inner_age;
    }
    inner_age.inc();
  }

  template <typename Row>
  static int64_t row_copy_size(const Row &row)
  {
    int64_t size = sizeof(row.get_cell(0)) * row.get_count();
    for (int64_t i = 0; i < row.get_count(); ++i) {
      size += row.get_cell(i).get_deep_copy_size();
    }
    return size;
  }

  static int alloc_dir_id(int64_t &dir_id);

  template <typename T, typename B>
  static void pointer_to_offset(T *&pointer, B *base)
  {
    pointer = reinterpret_cast<T *>(
        reinterpret_cast<const char *>(pointer) - reinterpret_cast<const char *>(base));
  }

  template <typename T, typename B>
  static void offset_to_pointer(T *&pointer, B *base)
  {
    pointer = reinterpret_cast<T *>(
        reinterpret_cast<intptr_t>(pointer) + reinterpret_cast<char *>(base));
  }

  template <typename T, typename B>
  static void relocate_pointer(T *&dst_pointer, B *dst_base, T *src_pointer,
                               const B *src_base, const int64_t len = 0)
  {
    dst_pointer = reinterpret_cast<T *>(reinterpret_cast<char *>(dst_base) +
        reinterpret_cast<intptr_t>(src_pointer) - reinterpret_cast<const char *>(src_base) - len);
  }

  static int64_t select_batch_rows(const ObBitVector &skip, const int64_t start_pos,
                                   const int64_t batch_size, uint16_t *selector)
  {
    int64_t size = 0;
    for (int64_t i = start_pos; i < batch_size; ++i) {
      if (!skip.at(i)) {
        selector[size++] = i;
      }
    }
    return size;
  }

  template <typename EvalCtx, typename StoredRow, typename AddRow>
  static int add_selected_rows(EvalCtx &ctx, const int64_t batch_size,
                               const uint16_t *selector, const int64_t size,
                               StoredRow **stored_rows, AddRow add_row)
  {
    int ret = OB_SUCCESS;
    typename EvalCtx::BatchInfoScopeGuard batch_info_guard(ctx);
    batch_info_guard.set_batch_size(batch_size);
    for (int64_t i = 0; i < size && OB_SUCC(ret); ++i) {
      batch_info_guard.set_batch_idx(selector[i]);
      StoredRow *row = nullptr;
      if (OB_FAIL(add_row(&row))) {
      } else if (nullptr != stored_rows) {
        stored_rows[i] = row;
      }
    }
    return ret;
  }

  template <typename GetKey>
  static bool block_index_matches(const int64_t key, const int64_t pos, const int64_t count, GetKey get_key)
  {
    bool in_pos = false;
    if (count > 0 && pos >= 0 && pos < count) {
      if (pos + 1 == count) {
        in_pos = get_key(pos) == key;
      } else {
        in_pos = get_key(pos) <= key && key < get_key(pos + 1);
      }
    }
    return in_pos;
  }

  template <typename Block, typename Buffer>
  static int compact_indexed_block(Block &block, Buffer &buf)
  {
    int ret = OB_SUCCESS;
    if (OB_UNLIKELY(!buf.is_inited())) {
    } else if (OB_FAIL(buf.compact())) {
    } else {
      block.idx_off_ = static_cast<int32_t>(buf.head() - block.rows_ * Block::ROW_INDEX_SIZE - block.payload_);
    }
    return ret;
  }

  template <typename LinkNode, typename List>
  static void *allocate_linked_block(common::ObIAllocator *allocator, const lib::ObMemAttr &attr,
                                     const int64_t size, List *list)
  {
    void *block = nullptr;
    if (OB_LIKELY(size >= 0)) {
      void *mem = allocator->alloc(size + sizeof(LinkNode), attr);
      if (nullptr != mem) {
        LinkNode *node = new (mem) LinkNode;
        if (nullptr != list && OB_UNLIKELY(!list->add_last(node))) {
          node->~LinkNode();
          allocator->free(mem);
        } else {
          block = static_cast<char *>(mem) + sizeof(LinkNode);
        }
      }
    }
    return block;
  }

  template <typename LinkNode, typename List>
  static int link_index_block(void *block, List &list)
  {
    int ret = OB_SUCCESS;
    if (OB_ISNULL(block)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      LinkNode *node = static_cast<LinkNode *>(block) - 1;
      if (OB_UNLIKELY(!list.add_last(node))) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
    return ret;
  }

  template <typename LinkNode, typename MemStat>
  static void release_linked_block(void *block, common::ObIAllocator *allocator,
                                   const int64_t size, MemStat *const &mem_stat, int64_t &mem_hold)
  {
    if (nullptr != block) {
      LinkNode *node = static_cast<LinkNode *>(block) - 1;
      if (nullptr != node->get_next()) {
        node->unlink();
      }
      node->~LinkNode();
      allocator->free(node);
      update_mem_hold(mem_stat, -(size + sizeof(LinkNode)), mem_hold);
    }
  }

  template <typename MemStat>
  static void update_mem_hold(MemStat *mem_stat, const int64_t delta, int64_t &mem_hold)
  {
    if (nullptr != mem_stat) {
      if (delta > 0) {
        mem_stat->alloc(delta);
      } else if (delta < 0) {
        mem_stat->free(-delta);
      }
    }
    mem_hold += delta;
  }

  template <typename Blocks, typename IndexBlock>
  static int64_t target_dump_size(const int64_t requested, const Blocks &blocks,
                                  const int64_t default_block_count, const IndexBlock *index_block)
  {
    int64_t target = requested;
    if ((nullptr == index_block && blocks.count() >= default_block_count - 1) ||
        (nullptr != index_block && index_block->is_full())) {
      target += IndexBlock::INDEX_BLOCK_SIZE;
    }
    return target;
  }

  template <typename RowIterator>
  static void reset_row_cursor(RowIterator &it)
  {
    it.cur_iter_blk_ = nullptr;
    it.cur_row_in_blk_ = 0;
    it.cur_pos_in_blk_ = 0;
    it.n_blocks_ = 0;
    it.cur_nth_block_ = 0;
  }

  template <typename RowIterator>
  static bool row_cursor_has_next(const RowIterator &it)
  {
    return it.cur_iter_blk_ != nullptr
        && (it.cur_iter_blk_->get_next() != nullptr || it.cur_row_in_blk_ < it.cur_iter_blk_->rows_);
  }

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

  static bool need_dump(const int64_t mem_limit, const int64_t mem_used,
                        const int64_t extra_size, const bool enable_dump = true);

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
