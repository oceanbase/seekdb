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

#ifndef _ALLOC_STRUCT_H_
#define _ALLOC_STRUCT_H_

#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <type_traits>
#include "lib/ob_define.h"
#include "lib/utility/ob_macro_utils.h"
#include "lib/utility/ob_mod_define.h"
#include "lib/utility/ob_platform_utils.h"

namespace oceanbase
{
namespace lib
{

#define ALIGN_UP(x, y) (((x) + ((y) - 1)) / (y) * (y))

inline uint64_t align_up(uint64_t x, uint64_t align)
{
  return (x + (align - 1)) / align * align;
}

inline uint64_t align_up2(uint64_t x, uint64_t align)
{
  return (x + (align - 1)) & ~(align - 1);
}

static ssize_t get_page_size()
{
  return ob_get_page_size();
}

struct ObMemAttr
{
  uint64_t ctx_id_;
  explicit ObMemAttr(uint64_t ctx_id = 0)
      : ctx_id_(ctx_id)
  {}
  int64_t to_string(char* buf, const int64_t buf_len) const;
};

// Marks roaring-bitmap allocations that should be charged to the vector index
// instead of the shared roaring memory pool. jemalloc does not consume labels,
// so this is an explicit flag rather than a memory-label prefix.
class VectorIndexAllocGuard
{
public:
  VectorIndexAllocGuard() { ++depth(); }
  ~VectorIndexAllocGuard() { --depth(); }
  static bool active() { return depth() > 0; }
private:
  static int &depth()
  {
    static thread_local int depth = 0;
    return depth;
  }
};

} // end namespace lib
} // end namespace oceanbase

#endif /* _ALLOC_STRUCT_H_ */
