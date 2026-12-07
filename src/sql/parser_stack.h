// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#pragma once

#include "lib/utility/ob_smart_call.h"

namespace oceanbase::sql {
constexpr size_t ENTRY_RESERVE = 512 * 1024;
constexpr size_t PARSER_STACK_SIZE = (4UL << 20) - ACHUNK_PRESERVE_SIZE * 2;
constexpr size_t HOST_ADMISSION_RESERVE = 68 * 1024;

template <typename Bounds, typename Operation>
int run_parser(Operation &&operation)
{
  using namespace common;
  bool stack_limit = false;
  auto invoke = [&]() -> int {
    stack_limit = false;
    void *address = nullptr;
    size_t size = 0;
    int ret = get_stackattr(address, size);
    if (ret != OB_SUCCESS) return ret;
    const uintptr_t low = reinterpret_cast<uintptr_t>(address);
    if (size == 0 || low > UINTPTR_MAX - size) return OB_ERR_UNEXPECTED;
    return operation(Bounds{low, low + size}, stack_limit);
  };
#if defined(__EMSCRIPTEN__)
  // Native stack switching cannot extend the Wasm execution stack.
  return invoke();
#elif defined(__x86_64__) || defined(__aarch64__)
  void *address = nullptr;
  size_t size = 0;
  int ret = get_stackattr(address, size);
  if (ret != OB_SUCCESS) return ret;
  const uintptr_t low = reinterpret_cast<uintptr_t>(address);
  if (size == 0 || low > UINTPTR_MAX - size) return OB_ERR_UNEXPECTED;
  uintptr_t current;
#if defined(__x86_64__)
  asm volatile("mov %%rsp, %0" : "=r"(current));
#else
  asm volatile("mov %0, sp" : "=r"(current));
#endif
  if (current < low || current > low + size) return OB_SIZE_OVERFLOW;
  const size_t remaining = current - low;
  if (remaining < HOST_ADMISSION_RESERVE) return OB_SIZE_OVERFLOW;
  auto extend = [&](size_t stack_size) -> int {
    void *stack = nullptr;
    int ret = alloc_stack(stack_size, stack);
    if (ret != OB_SUCCESS) return ret;
    DEFER(dealloc_stack(stack, stack_size));
    return CALL_WITH_NEW_STACK(invoke(), stack, stack_size);
  };
  ret = remaining >= ENTRY_RESERVE ? invoke() : extend(STACK_PER_EXTEND);
  return stack_limit && remaining < PARSER_STACK_SIZE ? extend(PARSER_STACK_SIZE) : ret;
#else
  return OB_NOT_SUPPORTED;
#endif
}

} // namespace oceanbase::sql
