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

#ifndef OCEANBASE_COMMON_OB_DATUM_ROW_STORE_H
#define OCEANBASE_COMMON_OB_DATUM_ROW_STORE_H
#include <stdint.h>
#include <utility>
#include "common/row/ob_row.h"
#include "common/row/ob_row_store_block_list.h"
#include "common/row/ob_row_iterator.h"
#include "lib/container/ob_fixed_array.h"
#include "lib/string/ob_string.h"
#include "ob_datum_row.h"
#include "storage/ob_i_store.h"

namespace oceanbase
{
namespace blocksstable
{
class ObDatumRowStore
{
public:
  struct BlockInfo;
  class Iterator
  {
  public:
    friend class ObDatumRowStore;
    int get_next_row(ObDatumRow &row);
  private:
    explicit Iterator(const ObDatumRowStore &row_store);
  protected:
    const ObDatumRowStore &row_store_;
    const BlockInfo *cur_iter_block_;
    int64_t cur_iter_pos_;
  };
public:
  ObDatumRowStore();
  ~ObDatumRowStore();
  void clear_rows();
  int add_row(const ObDatumRow &row);
  inline int64_t get_row_count() const { return row_count_; }
  inline int64_t get_col_count() const { return col_count_; }
  Iterator begin() const;
  TO_STRING_KV(N_BLOCK_NUM, blocks_.get_block_count(),
               N_ROW_COUNT, row_count_,
               N_COLUMN_COUNT, col_count_);
private:
  DISALLOW_COPY_AND_ASSIGN(ObDatumRowStore);

  // Non-circular singly linked list.
  class BlockList : public common::RowStoreBlockList<BlockInfo>
  {
  public:
    int add_last(BlockInfo *block);
  };
private:
  int new_block(int64_t block_size, BlockInfo *&block);
private:
  common::ObArenaAllocator inner_alloc_;
  BlockList blocks_;
  int64_t row_count_;
  int64_t col_count_;
};

} // end namespace common
} // end namespace oceanbase

#endif /* OCEANBASE_COMMON_OB_DATUM_ROW_STORE_H */
