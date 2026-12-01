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

#include "storage/blocksstable/ob_macro_block_struct.h"

namespace oceanbase
{
namespace blocksstable
{
ObMacroBlocksWriteCtx::ObMacroBlocksWriteCtx()
  : macro_block_list_(),
    use_old_macro_block_count_(0)
{
}

ObMacroBlocksWriteCtx::~ObMacroBlocksWriteCtx()
{
  reset();
}

void ObMacroBlocksWriteCtx::clear()
{
  holds_.reset();
  macro_block_list_.reset();
  use_old_macro_block_count_ = 0;
}

void ObMacroBlocksWriteCtx::reset()
{
  clear();
}

int ObMacroBlocksWriteCtx::set(ObMacroBlocksWriteCtx &src)
{
  int ret = OB_SUCCESS;

  if (!is_empty()) {
    ret = OB_NO_EMPTY_ENTRY;
  } else {
    use_old_macro_block_count_ = src.use_old_macro_block_count_;
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < src.macro_block_list_.count(); ++i) {
    if (OB_FAIL(add_macro_block_id(src.macro_block_list_.at(i), src.holds_.at(i)))) {
    }
  }

  if (OB_SUCC(ret)) {
    src.clear();
  } else { // handle failed
    clear();
  }
  return ret;
}

int ObMacroBlocksWriteCtx::deep_copy(ObMacroBlocksWriteCtx *&dst, ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  ObMacroBlocksWriteCtx &src = *this;
  void *buf = nullptr;
  if (OB_ISNULL(buf = allocator.alloc(sizeof(ObMacroBlocksWriteCtx)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    STORAGE_LOG(WARN, "fail to alloc memory", K(ret));
  } else if (OB_ISNULL(dst = new (buf) ObMacroBlocksWriteCtx())) {
    ret = OB_ERR_UNEXPECTED;
    STORAGE_LOG(WARN, "fail to new a ObMacroBlocksWriteCtx", K(ret));
  } else if (OB_FAIL(dst->set(src))) {
  }

  if (OB_FAIL(ret) && OB_UNLIKELY(dst != nullptr)) {
    dst->~ObMacroBlocksWriteCtx();
    allocator.free(buf);
    dst = nullptr;
  }
  return ret;
}

int ObMacroBlocksWriteCtx::append_blocks(ObIArray<MacroBlockId> &ids, ObIArray<BlockHold> &holds) const
{
  int ret = OB_SUCCESS;
  for (int64_t i = 0; OB_SUCC(ret) && i < macro_block_list_.count(); ++i) {
    if (OB_FAIL(ids.push_back(macro_block_list_.at(i)))) {
    } else if (OB_FAIL(holds.push_back(holds_.at(i)))) {
      ids.pop_back();
    }
  }
  return ret;
}

int ObMacroBlocksWriteCtx::add_macro_block_id(storage_io::BlockOwner &blocks, const MacroBlockId &id)
{
  BlockHold hold;
  const int ret = retain_block(blocks, id, hold);
  return ret == OB_SUCCESS ? add_macro_block_id(id, hold) : ret;
}

int ObMacroBlocksWriteCtx::add_macro_block_id(const MacroBlockId &id, const BlockHold &hold)
{
  int ret = OB_SUCCESS;
  if (!id.is_valid() || !hold) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(macro_block_list_.push_back(id))) {
  } else if (OB_FAIL(holds_.push_back(hold))) {
    macro_block_list_.pop_back();
  }
  return ret;
}

int ObMacroBlocksWriteCtx::pop_macro_block_id(MacroBlockId &id)
{
  const int ret = macro_block_list_.pop_back(id);
  if (ret == OB_SUCCESS) { holds_.pop_back(); }
  return ret;
}

} // end namespace blocksstable
} // end namespace oceanbase
