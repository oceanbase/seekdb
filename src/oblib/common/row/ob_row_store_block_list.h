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

#include "lib/ob_errno.h"
#include <stdint.h>

namespace oceanbase
{
namespace common
{

template <typename Block>
class RowStoreBlockList
{
public:
  void reset()
  {
    first_ = nullptr;
    last_ = nullptr;
    count_ = 0;
    used_mem_size_ = 0;
  }

  Block *get_first() { return first_; }
  Block *get_last() { return last_; }
  const Block *get_first() const { return first_; }
  const Block *get_last() const { return last_; }
  int64_t get_block_count() const { return count_; }
  int64_t get_used_mem_size() const { return used_mem_size_; }

protected:
  int append_nonnull_block(Block *block)
  {
    if (nullptr == last_) {
      if (nullptr != first_) {
        return OB_ERR_UNEXPECTED;
      }
      first_ = block;
    } else {
      last_->set_next_block(block);
    }
    last_ = block;
    used_mem_size_ += block->get_block_size();
    ++count_;
    return OB_SUCCESS;
  }

  Block *first_ = nullptr;
  Block *last_ = nullptr;
  int64_t count_ = 0;
  int64_t used_mem_size_ = 0;
};

} // namespace common
} // namespace oceanbase
