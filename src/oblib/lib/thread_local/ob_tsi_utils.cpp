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

#include "ob_tsi_utils.h"
#include "lib/utility/utility.h"
#include "lib/utility/ob_platform_utils.h"  // ffsl() on Windows; windows.h on _WIN32

namespace oceanbase
{
namespace common
{
volatile int64_t max_itid = INVALID_ITID;
volatile int64_t max_used_itid = INVALID_ITID;

// This class defines a class which is used to free thread local itid
// when thread exits.
class FreeItid {
#ifdef _WIN32
  // pthread_key_t is gone on Windows (devdeps-pthreads removed). FlsAlloc
  // provides the same per-thread slot with an exit callback (TlsAlloc would
  // not invoke one when a thread exits).
  static DWORD the_key;
public:
  static void WINAPI free_itid_cb(void *arg)
  {
    int64_t itid_plus_1 = reinterpret_cast<int64_t>(arg);
    if (itid_plus_1 != INVALID_ITID) {
      free_itid(itid_plus_1-1);
    }
  }
  FreeItid() {
    the_key = FlsAlloc(&FreeItid::free_itid_cb);
    ret_ = (FLS_OUT_OF_INDEXES == the_key) ? OB_ERR_SYS : OB_SUCCESS;
  }
  ~FreeItid()
  {
    if (OB_SUCCESS == ret_) {
      (void)FlsFree(the_key);
    }
  }
  int set_itid(int64_t itid) {
    int ret = ret_;
    if (OB_SUCC(ret)) {
      if (itid != INVALID_ITID) {
        (void)FlsSetValue(the_key, (void*)(itid+1));
      } else {
        (void)FlsSetValue(the_key, (void*)(INVALID_ITID));
      }
    }
    return ret;
  }
#else
  static pthread_key_t the_key;
public:
  FreeItid() {
    int ret = pthread_key_create(&the_key, [](void *arg) {
      int64_t itid_plus_1 = reinterpret_cast<int64_t>(arg);
      if (itid_plus_1 != INVALID_ITID) {
        free_itid(itid_plus_1-1);
      }
    });
    if (ret != 0) {
      ret_ = OB_ERR_SYS;
    } else {
      ret_ = OB_SUCCESS;
    }
  }
  ~FreeItid()
  {
    if (OB_SUCCESS == ret_) {
      pthread_key_delete(the_key);
    }
  }
  int set_itid(int64_t itid) {
    int ret = ret_;
    if (OB_SUCC(ret)) {
      if (itid != INVALID_ITID) {
        pthread_setspecific(the_key, (void*)(itid+1));
      } else {
        pthread_setspecific(the_key, (void*)(INVALID_ITID));
      }
    }
    return ret;
  }
#endif
  int ret_;
};
#ifdef _WIN32
DWORD FreeItid::the_key;
#else
pthread_key_t FreeItid::the_key;
#endif

// Construct early so ~FreeItid is registered with atexit before libc may
// re-enter OB malloc hooks from nested __cxa_atexit during static init.
static FreeItid g_free_itid __attribute__((init_priority(101)));

static bool itid_lock = 0;

uint64_t itid_slots[1024] = {};
int64_t alloc_itid()
{
  int64_t idx = INVALID_ITID;
  int pos = 0;
  int i = 0;
  while (idx < 0 && i != 1024) {
    for (i = 0; i < 1024; i++) {
      uint64_t slot = ATOMIC_LOAD(&itid_slots[i]);
      if ((pos = ffsl(~slot)) > 0) {
        if (ATOMIC_BCAS(&itid_slots[i], slot, slot | (1ULL << (pos - 1)))) {
          idx = 64 * i + pos - 1;
          break;
        } else {
          break;
        }
      }
    }
  }
  if (OB_UNLIKELY(idx < 0)) {
    ob_abort();
  }
  while (!ATOMIC_BCAS(&itid_lock, 0, 1)) {
  }
  max_itid = std::max(idx, ATOMIC_LOAD(&max_itid));
  if (idx > ATOMIC_LOAD(&max_used_itid)) {
    ATOMIC_STORE(&max_used_itid, idx);
  }
  itid_lock = 0;

  return idx;
}

void defer_free_itid(int64_t &itid)
{
  if (itid != INVALID_ITID) {
    int ret = OB_SUCCESS;
    if (OB_FAIL(g_free_itid.set_itid(itid))) {
      free_itid(itid);
      itid = INVALID_ITID;
    }
  }
}

void free_itid(int64_t itid)
{
  while (true) {
    uint64_t slot = ATOMIC_LOAD(&itid_slots[itid/64]);
    if (ATOMIC_BCAS(&itid_slots[itid/64], slot, slot & ~(1ULL << itid%64))) {
      break;
    }
  }
  while (!ATOMIC_BCAS(&itid_lock, 0, 1)) {
  }
  if (itid >= ATOMIC_LOAD(&max_itid)) {
    max_itid = detect_max_itid();
  }
  itid_lock = 0;
}

int64_t detect_max_itid()
{
  int64_t idx = INVALID_ITID;
  for (int i = 1023; i >= 0; i--) {
    uint64_t slot = ATOMIC_LOAD(&itid_slots[i]);
    if (slot != 0) {
      // Use __builtin_clzll: slot is uint64_t, and `unsigned long` is only
      // 32-bit on Windows LLP64 which would make __builtin_clzl truncate.
      int pos = __builtin_clzll(slot);
      idx = 64 * i + (64 - pos - 1);
      break;
    }
  }
  return idx;
}

} // end namespace common
} // end namespace oceanbase
