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

#ifndef OCEANBASE_COMPACTION_OB_INDEX_BLOCK_MICRO_ITERATOR_H_
#define OCEANBASE_COMPACTION_OB_INDEX_BLOCK_MICRO_ITERATOR_H_

#include "common/ob_range.h"
#include "share/io_request.h"
#include "share/schema/ob_table_schema.h"
#include "storage/access/ob_table_read_info.h"
#include "storage/blocksstable/ob_storage_object_handle.h"
#include "storage/blocksstable/ob_storage_object_rw_info.h"
#include "storage/blocksstable/ob_block_sstable_struct.h"
#include "storage/blocksstable/index_block/ob_index_block_tree_cursor.h"
#include "storage/blocksstable/ob_macro_block_reader.h"
#include "storage/blocksstable/index_block/ob_index_block_dual_meta_iterator.h"

namespace oceanbase
{
namespace compaction
{
// Load MacroBlock data and iterate by micro block
class ObMacroBlockDataIterator
{
public:
  ObMacroBlockDataIterator();
  virtual ~ObMacroBlockDataIterator();

  void reset();

  int init(
      const char *macro_block_buf,
      const int64_t macro_block_buf_size,
      const common::ObIArray<blocksstable::ObMicroIndexInfo> &micro_block_infos,
      const common::ObIArray<blocksstable::ObDatumRowkey> &endkeys,
      const blocksstable::ObDatumRange *range = nullptr);

  int next_micro_block(blocksstable::ObMicroBlock &micro_block);

  OB_INLINE const common::ObIArray<blocksstable::ObMicroIndexInfo> &get_micro_block_infos()
  {
    return *micro_block_infos_;
  }
  OB_INLINE const common::ObIArray<blocksstable::ObDatumRowkey> &get_end_keys() { return *endkeys_; }
  OB_INLINE bool is_left_border() { return 0 == cur_micro_cursor_; }
  OB_INLINE bool is_right_border() { return micro_block_infos_->count() - 1 == cur_micro_cursor_; }
  OB_INLINE int64_t get_micro_index() const { return cur_micro_cursor_; }

  OB_INLINE int64_t get_range_block_count();
private:
  const char *macro_buf_;
  int64_t macro_buf_size_;
  blocksstable::ObDatumRange range_;
  const common::ObIArray<blocksstable::ObMicroIndexInfo> *micro_block_infos_;
  const common::ObIArray<blocksstable::ObDatumRowkey> *endkeys_;
  int64_t cur_micro_cursor_;
  bool is_inited_;
};

class ObIndexBlockMicroIterator
{
public:
  ObIndexBlockMicroIterator();
  virtual ~ObIndexBlockMicroIterator() { reset(); }

  int init(
      const blocksstable::ObMacroBlockDesc &macro_desc,
      const ObITableReadInfo &read_info,
      const common::ObIArray<blocksstable::ObMicroIndexInfo> &micro_block_infos,
      const common::ObIArray<blocksstable::ObDatumRowkey> &endkeys,
      const ObRowStoreType row_store_type,
      const blocksstable::ObSSTable *sstable);
  void reset();
  int next(const blocksstable::ObMicroBlock *&micro_block);

  OB_INLINE bool is_left_border() { return data_iter_.is_left_border(); }
  OB_INLINE bool is_right_border() { return data_iter_.is_right_border(); }
private:
  int check_range_include_rowkey_array(
      const blocksstable::ObDatumRange range,
      const common::ObIArray<blocksstable::ObDatumRowkey> &endkeys,
      const blocksstable::ObStorageDatumUtils &datum_utils);

private:
  ObMacroBlockDataIterator data_iter_;
  blocksstable::ObDatumRange range_;
  blocksstable::ObMicroBlock micro_block_;
  blocksstable::ObStorageObjectHandle macro_handle_;
  common::ObArenaAllocator allocator_;
  bool is_inited_;

  DISALLOW_COPY_AND_ASSIGN(ObIndexBlockMicroIterator);
};


} // namespace compaction
} // namespace oceanbase

#endif // OCEANBASE_COMPACTION_OB_INDEX_BLOCK_MICRO_ITERATOR_H_
