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
#include "lib/utility/ob_platform_utils.h"

namespace oceanbase
{
namespace common
{
volatile int64_t max_itid = INVALID_ITID;
volatile int64_t max_used_itid = INVALID_ITID;

struct ItidGuard
{
public:
  ItidGuard() : itid_(INVALID_ITID) {}
  ~ItidGuard()
  {
    if (INVALID_ITID != itid_) {
      free_itid(itid_);
    }
  }
  int64_t itid_;
};

static thread_local ItidGuard t_itid_guard;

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
    t_itid_guard.itid_ = itid;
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
