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

#include <cstddef>
#include <exception>

extern "C" int wasm_switch_data_stack(int (*callback)(void *), void *arg, void *low, void *high);

namespace oceanbase
{
namespace common
{

int wasm_call_with_new_stack(void *arg, int (*func)(void *), void *stack_addr, size_t stack_size)
{
  struct StackCall
  {
    int (*func)(void *);
    void *arg;
    std::exception_ptr exception;
  } call{func, arg, {}};

  // Exceptions must return through the assembly trampoline before unwinding
  // any caller on the old data stack.
  const int result = wasm_switch_data_stack([](void *context) noexcept -> int {
    auto &call = *static_cast<StackCall *>(context);
    try {
      return call.func(call.arg);
    } catch (...) {
      call.exception = std::current_exception();
      return 0;
    }
  }, &call, stack_addr, static_cast<char *>(stack_addr) + stack_size);
  if (call.exception) {
    std::rethrow_exception(call.exception);
  }
  return result;
}

} // namespace common
} // namespace oceanbase
