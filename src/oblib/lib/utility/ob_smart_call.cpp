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

#define USING_LOG_PREFIX COMMON

#include "lib/utility/ob_smart_call.h"
#include "lib/utility/ob_common_utility.h"

namespace oceanbase
{
namespace common
{

#ifdef __EMSCRIPTEN__
int wasm_call_with_new_stack(void *arg, int (*func)(void *), void *stack_addr, size_t stack_size);
#endif

namespace
{

#if defined(__x86_64__) && defined(_WIN32)
OB_NOINLINE int jump_call(void * arg_, int(*func_) (void*), void* stack_addr)
{
  int ret = 0;
  __asm__ __volatile__ (
    "leaq  -0x10(%3), %3\n\t"                      /* reserve space for old RSP on new stack, 0x10 for align */
    "movq  %%rsp, (%3)\n\t"                        /* store RSP in new stack */
    "movq  %3, %%rsp\n\t"                          /* jump to new stack */
    "subq  $0x20, %%rsp\n\t"                       /* allocate 32-byte shadow space (Win64 ABI) */
    "movq  %1, %%rcx\n\t"                          /* Win64 ABI: first arg in RCX */
    "call *%2\n\t"                                 /* run the second arg func_ */
    "movq  0x20(%%rsp), %%rsp\n\t"                 /* jump back to old stack */
    :"=a" (ret)                                    /* specify rax assigned to ret */
    :"r"(arg_), "r"(func_), "r"(stack_addr)
    :"rcx", "rdx", "r8", "r9", "r10", "r11", "memory"
  );
  return ret;
}
#elif defined(__x86_64__)
OB_NOINLINE int jump_call(void * arg_, int(*func_) (void*), void* stack_addr)
{
  int ret = 0;
  __asm__ __volatile__ ( 
    "leaq  -0x10(%3), %3\n\t"                      /* reserve space for old RSP on new stack, 0x10 for align */
    "movq  %%rsp, (%3)\n\t"                        /* store RSP in new stack */
    "movq  %3, %%rsp\n\t"                          /* jump to new stack */
    "call *%2\n\t"                                 /* run the second arg func_ */
    "popq  %%rsp\n\t"                              /* jump back to old stack */
    :"=a" (ret)                                    /* specify rax assigned to ret */
    :"D"(arg_), "r"(func_), "r"(stack_addr)        /* specify rdi assigned to arg_ */
    :"memory"
  );
  return ret;
}
#elif defined(__aarch64__)
OB_NOINLINE int jump_call(void * arg_, int(*func_) (void*), void* stack_addr)
{
  register int64_t ret __asm__("x0") = 0;          /* specify x0 assigned to ret */
  register void* x0 __asm__("x0") = arg_;          /* specify x0 assigned to arg_ */
  __asm__ __volatile__ (
    "sub  %3, %3, #0x20\n\t"                       /* reserve space for old sp on new stack, 0x10 for align */
    "stp  x29, x30, [%3, #0x10]\n\t"               /* x29, x30 may not be stored in the innest function. */
    "mov  x9, sp\n\t"                              /* transit SP by x9 */
    "str  x9, [%3, #0x00]\n\t"                     /* store SP in new stack */          
    "mov  sp, %3\n\t"                              /* jump SP to new stack */
    "blr  %2\n\t"                                  /* run the second arg func_ */
    "ldp  x29, x30, [sp, #0x10]\n\t"               /* restore x29, x30 */
    "ldr  x9, [sp, #0x00]\n\t"                     /* jump back to old stack */
    "mov  sp, x9\n\t"                              /* transit SP by x9 */
    :"=r" (ret)                                    /* output */
    :"r"(x0), "r"(func_), "r"(stack_addr)          /* input*/   
    :"x9", "memory"                                /* specify x9 is used */
  );
  return (int) ret;
}
#endif

} // namespace

int call_with_new_stack(void * arg_, int(*func_) (void*), void *stack_addr, size_t stack_size)
{
  int ret = OB_SUCCESS;
#if defined(__x86_64__) || defined(__aarch64__)
  void *ori_stack_addr = nullptr;
  size_t ori_stack_size = 0;
  if (OB_FAIL(get_stackattr(ori_stack_addr, ori_stack_size))) {
  } else {
    // To prevent the check_stack_overflow call before the jump
    // Do not introduce other code between the two set_stackattr
    set_stackattr(stack_addr, stack_size);
    DEFER(set_stackattr(ori_stack_addr, ori_stack_size));
#ifdef _WIN32
    // Windows SEH validates RSP against TIB StackBase/StackLimit when
    // dispatching exceptions. Without updating TIB, any exception on the
    // new heap-allocated stack is undispatchable, causing std::terminate.
    NT_TIB *tib = reinterpret_cast<NT_TIB *>(NtCurrentTeb());
    void *ori_tib_base = tib->StackBase;
    void *ori_tib_limit = tib->StackLimit;
    tib->StackBase = static_cast<char *>(stack_addr) + stack_size;
    tib->StackLimit = stack_addr;
    DEFER(tib->StackBase = ori_tib_base; tib->StackLimit = ori_tib_limit);
#endif
    ret = jump_call(arg_, func_, (char *)stack_addr + stack_size);
  }
#elif defined(__EMSCRIPTEN__)
  ret = wasm_call_with_new_stack(arg_, func_, stack_addr, stack_size);
#else
  ret = func_(arg_);
#endif
  return ret;
}

_RLOCAL(int64_t, all_stack_size);

} // namespace common
} // namespace oceanbase
