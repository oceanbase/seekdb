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
#include "lib/utility/ob_common_utility.h"
#include <inttypes.h>
#include <pthread.h>
#include <stdio.h>
#ifdef _WIN32
#include <windows.h>
#endif
#include "lib/alloc/malloc_hook.h"
#include "lib/utility/ob_sort.h"
#include "lib/utility/ob_smart_call.h"
#ifdef __EMSCRIPTEN__
#include <emscripten/stack.h>
#endif

using namespace oceanbase::lib;

namespace oceanbase
{
namespace common
{
#ifndef __EMSCRIPTEN__
static _RLOCAL(StackBounds, native_stack_bounds);
// Native callbacks reached through inline assembly observe this pointer.
static _RLOCAL(const StackBounds *volatile, extended_stack_bounds);
#endif

constexpr static int64_t reserved_stack_size = 32L << 10;
STATIC_ASSERT(reserved_stack_size < STACK_RESERVED_SIZE,
    "default reserved stack size should be less than stack size reserved in smart call");

int64_t get_reserved_stack_size()
{
  return reserved_stack_size;
}


int check_stack_overflow(bool &is_overflow,
                         int64_t reserved_size/* default equals 'reserved_stack_size' variable*/,
                         int64_t *used_size/*nullptr*/)
{
#ifdef __EMSCRIPTEN__
  // Inspect the actual Wasm data stack. A C local may be optimized out or sit
  // above the current SP, and cached native pthread attributes do not describe
  // a browser Worker's linear-memory stack.
  const uintptr_t low = emscripten_stack_get_end();
  const uintptr_t high = emscripten_stack_get_base();
  const uintptr_t current = emscripten_stack_get_current();
  is_overflow = true;
  if (used_size != nullptr) { *used_size = 0; }
  if (reserved_size < 0) { return OB_INVALID_ARGUMENT; }
  if (high <= low || current < low || current > high ||
      static_cast<uint64_t>(reserved_size) > high - low) {
    return OB_ERR_UNEXPECTED;
  }
  if (used_size != nullptr) { *used_size = high - current; }
  is_overflow = current - low < static_cast<uint64_t>(reserved_size);
  return OB_SUCCESS;
#else
  int ret = OB_SUCCESS;
  is_overflow = false;
  size_t stack_size = 0;
  char *stack_eof = NULL;
  void *cur_stack = NULL;
  void *stack_start = NULL;
  if (OB_FAIL(get_stack_probe_bounds(stack_start, stack_size))) {
    LOG_ERROR("get stack attributes fail", K(ret));
    is_overflow = true;
  } else {
    stack_eof = static_cast<char *>(stack_start) + stack_size;
    cur_stack = &stack_start;
    if (OB_UNLIKELY(static_cast<int64_t>(stack_size) < reserved_size)) { //stack size is the whole stack size
      ret = OB_ERR_UNEXPECTED;
      is_overflow = true;
      COMMON_LOG(ERROR, "stack size smaller than reserved_stack_size ",
          K(ret), K(stack_size), K(reserved_size));
    } else if (OB_UNLIKELY(stack_eof < static_cast<char *>(cur_stack))) {
      is_overflow = true;
      ret = OB_ERR_UNEXPECTED;
      COMMON_LOG(ERROR, "stack incorrect params", K(ret), KP(stack_eof), KP(cur_stack));
    } else {
      int64_t cur_stack_used = stack_eof - (static_cast<char *>(cur_stack));
      if (used_size != nullptr) {
        *used_size = cur_stack_used;
      }
      if (OB_UNLIKELY(cur_stack_used > (static_cast<int64_t>(stack_size) - reserved_size))) {
        is_overflow = true;
        COMMON_LOG(WARN, "stack possible overflow", KP(cur_stack), KP(stack_eof),
            KP(stack_start), K(stack_size), K(reserved_size), K(cur_stack_used), KCSTRING(lbt()));
      }
    }
  }
  return ret;
#endif
}

#if !defined(__EMSCRIPTEN__) && (defined(__linux__) || defined(__APPLE__) || defined(_WIN32))

#if defined(__x86_64__) || defined(__aarch64__)
static constexpr size_t INITIAL_STACK_SIZE = 256L << 10;
#endif

static int get_native_stackattr(void *&stackaddr, size_t &stacksize)
{
  int ret = OB_SUCCESS;
  const bool in_hook_bak = in_hook();
  in_hook() = true;
  DEFER(in_hook() = in_hook_bak);
#ifdef __linux__
  pthread_attr_t attr;
  if (OB_UNLIKELY(0 != pthread_getattr_np(pthread_self(), &attr))) {
    ret = OB_ERROR;
    COMMON_LOG(ERROR, "cannot get thread params", K(ret), KERRMSG);
  } else {
    if (OB_UNLIKELY(0 != pthread_attr_getstack(&attr, &stackaddr, &stacksize))) {
      ret = OB_ERROR;
      COMMON_LOG(ERROR, "cannot get thread stack params", K(ret), KERRMSG);
    }
    if (OB_UNLIKELY(0 != pthread_attr_destroy(&attr))) {
      ret = OB_ERROR;
      COMMON_LOG(ERROR, "destroy thread attr failed", K(ret), KERRMSG);
    }
  }
#elif defined(__APPLE__)
  stacksize = pthread_get_stacksize_np(pthread_self());
  void *stacktop = pthread_get_stackaddr_np(pthread_self());
  // macOS reports the stack top. The caller expects the lowest address.
  stackaddr = static_cast<char *>(stacktop) - stacksize;
#elif defined(_WIN32)
  ULONG_PTR low_limit = 0, high_limit = 0;
  GetCurrentThreadStackLimits(&low_limit, &high_limit);
  stackaddr = reinterpret_cast<void *>(low_limit);
  stacksize = high_limit - low_limit;
#endif
  return ret;
}
#endif

int check_startup_stack(const char *startup_thread_name)
{
  int ret = OB_SUCCESS;
#if !defined(__EMSCRIPTEN__) && (defined(__linux__) || defined(__APPLE__) || defined(_WIN32)) \
    && (defined(__x86_64__) || defined(__aarch64__))
  static const auto check_stack = [](const char *thread_name) {
    void *stackaddr = nullptr;
    size_t stacksize = 0;
    int ret = get_native_stackattr(stackaddr, stacksize);
    if (OB_FAIL(ret)) {
      fprintf(stderr, "seekdb cannot start: could not query the %s stack (error %d).\n",
              thread_name, ret);
    } else if (stacksize < INITIAL_STACK_SIZE) {
      ret = OB_NOT_SUPPORTED;
      fprintf(stderr, "seekdb cannot start: %s stack has %zu bytes, requires at least %zu bytes.\n",
              thread_name, stacksize, INITIAL_STACK_SIZE);
    }
    return ret;
  };
  ret = check_stack(startup_thread_name);
  if (OB_SUCC(ret)) {
    static int worker_ret;
    pthread_attr_t attr;
    pthread_t worker;
    int err = pthread_attr_init(&attr);
    if (err == 0) {
      // Use initialized default pthread attributes, as Thread::start() does.
      err = pthread_create(&worker, &attr, [](void *) -> void * {
        worker_ret = check_stack("default worker thread");
        return nullptr;
      }, nullptr);
      pthread_attr_destroy(&attr);
    }
    if (err != 0) {
      ret = OB_ERR_SYS;
      fprintf(stderr, "seekdb cannot start: could not create the stack probe thread (pthread error %d).\n", err);
    } else if (0 != (err = pthread_join(worker, nullptr))) {
      ret = OB_ERR_SYS;
      fprintf(stderr, "seekdb cannot start: could not join the stack probe thread (pthread error %d).\n", err);
    } else {
      ret = worker_ret;
    }
  }
#else
  (void)startup_thread_name;
#endif
  return ret;
}

int get_stackattr(void *&stackaddr, size_t &stacksize)
{
#ifdef __EMSCRIPTEN__
  const uintptr_t low = emscripten_stack_get_end();
  const uintptr_t high = emscripten_stack_get_base();
  stackaddr = reinterpret_cast<void *>(low);
  stacksize = high > low ? high - low : 0;
  return stacksize > 0 ? OB_SUCCESS : OB_ERR_UNEXPECTED;
#else
  int ret = OB_SUCCESS;
  const StackBounds &bounds = extended_stack_bounds == nullptr
      ? native_stack_bounds : *extended_stack_bounds;
  if (OB_LIKELY(bounds.address != nullptr)) {
    stackaddr = bounds.address;
    stacksize = bounds.size;
  }
#if defined(__linux__) || defined(__APPLE__) || defined(_WIN32)
  else if (OB_SUCC(ret = get_native_stackattr(stackaddr, stacksize))) {
    native_stack_bounds = {stackaddr, stacksize};
  }
#endif
  return ret;
#endif
}

int get_stack_probe_bounds(void *&stackaddr, size_t &stacksize)
{
  const int ret = get_stackattr(stackaddr, stacksize);
#if !defined(__EMSCRIPTEN__) && (defined(__linux__) || defined(__APPLE__) || defined(_WIN32)) \
    && (defined(__x86_64__) || defined(__aarch64__))
  if (ret == OB_SUCCESS && extended_stack_bounds == nullptr && stacksize > INITIAL_STACK_SIZE) {
    // Keep the real stack top and limit only the initial probe window.
    stackaddr = static_cast<char *>(stackaddr) + (stacksize - INITIAL_STACK_SIZE);
    stacksize = INITIAL_STACK_SIZE;
  }
#endif
  return ret;
}

#ifndef __EMSCRIPTEN__
const StackBounds *exchange_extended_stack_bounds(const StackBounds *bounds)
{
  const StackBounds *previous = extended_stack_bounds;
  extended_stack_bounds = bounds;
  return previous;
}
#endif

ObFatalErrExtraInfoGuard::ObFatalErrExtraInfoGuard()
{
  last_ = get_val();
  get_val() = this;
}

ObFatalErrExtraInfoGuard::~ObFatalErrExtraInfoGuard()
{
  get_val() = last_;
}

ObFatalErrExtraInfoGuard *&ObFatalErrExtraInfoGuard::get_val()
{
  RLOCAL(ObFatalErrExtraInfoGuard *, value_ptr);
  return value_ptr;
}

const ObFatalErrExtraInfoGuard *ObFatalErrExtraInfoGuard::get_thd_local_val_ptr()
{
  return ObFatalErrExtraInfoGuard::get_val();
}

int64_t ObFatalErrExtraInfoGuard::to_string(char* buf, const int64_t buf_len) const
{
  int64_t pos = 0;
  J_OBJ_START();
  J_OBJ_END();
  return pos;
}
__thread bool ObBasicTimeGuard::tl_enable_time_guard = true;
__thread ObBasicTimeGuard *ObBasicTimeGuard::tl_time_guard = NULL;
int64_t ObBasicTimeGuard::to_string(char *buf, const int64_t buf_len) const
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  if (click_count_ > 0) {
    const int64_t click_count = click_count_ < MAX_CLICK_COUNT ? click_count_ : MAX_CLICK_COUNT;
    ClickInfo click_infos[click_count];
    MEMCPY(click_infos, click_infos_, sizeof(click_infos));
    lib::ob_sort(click_infos, click_infos + click_count, ClickInfo::compare);
    ret = databuff_printf(buf, buf_len, pos,
        "owner: %s, click_count: %" PRId64 ", time dist:[%s=%d",
        owner_, click_count_, click_infos[0].mod_, click_infos[0].cost_time_);
    for (int i = 1; OB_SUCC(ret) && i < click_count; ++i) {
      ret = databuff_printf(buf, buf_len, pos, ", %s=%d",
          click_infos[i].mod_, click_infos[i].cost_time_);
    }
    if (OB_SUCC(ret)) {
      ret = databuff_printf(buf, buf_len, pos, "], seq:[%d",
          click_infos[0].seq_);
    }
    for (int i = 1; OB_SUCC(ret) && i < click_count; ++i) {
      ret = databuff_printf(buf, buf_len, pos, ", %d",
          click_infos[i].seq_);
    }
    if (OB_SUCC(ret)) {
      ret = databuff_printf(buf, buf_len, pos, "]");
    }
  }
  if (OB_FAIL(ret)) pos = 0;
  return pos;
}
} // end of namespace common
} // end of namespace oceanbse
