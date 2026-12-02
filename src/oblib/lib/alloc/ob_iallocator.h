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
#ifndef OCEANBASE_COMMON_IALLOCATOR_BASE_H_
#define OCEANBASE_COMMON_IALLOCATOR_BASE_H_

#include "lib/ob_abort.h"
#include "lib/ob_define.h"
#include "lib/alloc/alloc_struct.h"

namespace oceanbase
{
namespace common
{
using lib::ObMemAttr;
class ObIAllocator
{
public:
  /************************************************************************/
  /*                     New Interface (Under construction)               */
  /************************************************************************/
  // Use attr passed in by set_attr().
  virtual ~ObIAllocator() {};
  virtual void *alloc(const int64_t size) = 0;
  virtual void* alloc(const int64_t size, const ObMemAttr &attr) = 0;
  virtual void* realloc(const void *ptr, const int64_t size, const ObMemAttr &attr)
  {
    UNUSED(ptr);
    UNUSED(size);
    UNUSED(attr);
    return nullptr;
  }
  virtual void *realloc(void *ptr, const int64_t oldsz, const int64_t newsz)
  {
    UNUSED(ptr);
    UNUSED(oldsz);
    UNUSED(newsz);
    return nullptr;
  }
  virtual void free(void *ptr) = 0;
  static bool is_valid_alloc_alignment(const int64_t align)
  {
    return align > 0 && (align & (align - 1)) == 0;
  }

  // An aligned allocation must be released by free_align() on the same allocator.
  // Keep capability stable while allocations using it are live.
  virtual bool supports_alloc_align(const int64_t align) const
  {
    UNUSED(align);
    return false;
  }
  virtual void *alloc_align(const int64_t size, const int64_t align)
  {
    UNUSED(size);
    UNUSED(align);
    return nullptr;
  }
  virtual void *alloc_align(const int64_t size, const int64_t align, const ObMemAttr &attr)
  {
    UNUSED(attr);
    return alloc_align(size, align);
  }
  virtual void free_align(void *ptr) { free(ptr); }
  virtual int64_t total() const
  {
    return 0;
  }
  virtual int64_t used() const
  {
    return 0;
  }
  virtual void reset() {}
  virtual void reuse() {}

  virtual void set_attr(const ObMemAttr &attr) { UNUSED(attr); }

  virtual ObIAllocator &operator=(const ObIAllocator &that) {
    UNUSED(that);
    return *this;
  }
};

extern ObIAllocator *global_default_allocator;
}
}
#endif // OCEANBASE_COMMON_IALLOCATOR_BASE_H_
