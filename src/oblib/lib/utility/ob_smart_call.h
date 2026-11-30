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

#ifndef _OCEANBASE_SMART_CALL_
#define _OCEANBASE_SMART_CALL_

#include <algorithm>
#include "lib/utility/ob_common_utility.h"
#include "lib/utility/utility.h"
#include "lib/thread/protected_stack_allocator.h"

namespace oceanbase
{
namespace common
{
static constexpr int64_t ALL_STACK_LIMIT = 10L << 20;
static constexpr int64_t STACK_PER_EXTEND = (2L << 20) - ACHUNK_PRESERVE_SIZE * 2;
static constexpr int64_t STACK_RESERVED_SIZE = 64L << 10;

static constexpr int64_t STACK_RESERVED_SIZE_LARGE = 192L << 10;
RLOCAL_EXTERN(int64_t, all_stack_size);

size_t get_stack_probe_limit();
int call_with_new_stack(void * arg_, int(*func_) (void*), void *stack_addr, size_t stack_size);

inline int alloc_stack(const size_t stack_size, void *&stack_addr)
{
  int ret = OB_SUCCESS;
  void *ori_stack_addr = nullptr;
  size_t ori_stack_size = 0;
  stack_addr = nullptr;

  if (OB_SUCC(get_stackattr(ori_stack_addr, ori_stack_size))) {
    if (all_stack_size == 0) {
      // Charge the initial probe window against the per-thread expansion budget.
      all_stack_size = std::min(ori_stack_size, get_stack_probe_limit());
    }
    if (all_stack_size + stack_size > ALL_STACK_LIMIT) {
      ret = OB_SIZE_OVERFLOW;
    } else if (OB_ISNULL(stack_addr = lib::g_stack_allocer.smart_call_alloc(stack_size))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      all_stack_size += stack_size;
    }
  }
  return ret;
}

inline void dealloc_stack(void *stack_addr, size_t stack_size)
{
  lib::g_stack_allocer.dealloc(stack_addr);
  all_stack_size -= stack_size;
}


#define CALL_WITH_NEW_STACK(func, stack_addr, stack_size)                 \
  ({                                                                      \
    int ret = OB_SUCCESS;                                                 \
    auto f = [&]() {                                                      \
      int ret = func;                                                     \
      return ret;                                                         \
    };                                                                    \
    int(*func_) (void*) = [](void *arg) { return (*(decltype(f)*)(arg))(); };\
    void * arg_ = &f;                                                     \
    ret = call_with_new_stack(arg_, func_, stack_addr, stack_size);       \
    ret;                                                                  \
  })

#define __SMART_CALL_IMPL(reserved_size, func)                              \
  ({                                                                        \
    int ret = OB_SUCCESS;                                                   \
    bool is_overflow = false;                                               \
    if (OB_FAIL(check_stack_overflow(                                      \
        is_overflow, reserved_size, nullptr,                               \
        ::oceanbase::common::get_stack_probe_limit()))) {                  \
    } else if (!is_overflow) {                                              \
      ret = func;                                                           \
    } else {                                                                \
      const size_t stack_size = STACK_PER_EXTEND;                           \
      void *stack_addr = nullptr;                                           \
      if (OB_SUCC(alloc_stack(stack_size, stack_addr))) {                   \
        DEFER(dealloc_stack(stack_addr, stack_size));                       \
        ret = CALL_WITH_NEW_STACK(func, stack_addr, stack_size);            \
      }                                                                     \
    }                                                                       \
    ret;                                                                    \
  })

#define SMART_CALL(func) __SMART_CALL_IMPL(STACK_RESERVED_SIZE, func)
// Switch earlier for deep entry points such as SQL plan generation and PL compilation.
#define SMART_CALL_LARGE(func) __SMART_CALL_IMPL(STACK_RESERVED_SIZE_LARGE, func)

} // end of namespace common
} // end of namespace oceanbase

#endif /* _OCEANBASE_SMART_CALL_ */
