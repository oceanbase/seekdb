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

#ifndef OCEANBASE_ALLOCATOR_OB_GMEMSTORE_ALLOCATOR_H_
#define OCEANBASE_ALLOCATOR_OB_GMEMSTORE_ALLOCATOR_H_
#include "ob_handle_list.h"
#include "ob_fifo_arena.h"
#include "lib/lock/ob_spin_lock.h"
#include "storage/throttle/ob_share_throttle_define.h"

namespace oceanbase
{
namespace memtable
{
};

namespace share
{

// record the throttled alloc size of memstore in this thread
OB_INLINE int64_t &memstore_throttled_alloc()
{
  RLOCAL_INLINE(int64_t, throttled_alloc);
  return throttled_alloc;
}

class ObMemstoreAllocator
{
public:
  DEFINE_CUSTOM_FUNC_FOR_THROTTLE(Memstore);

  typedef ObSpinLock Lock;
  typedef ObSpinLockGuard LockGuard;
  typedef ObMemstoreAllocator GAlloc;
  typedef ObFifoArena Arena;
  typedef ObHandleList HandleList;
  typedef HandleList::Handle ListHandle;
  typedef Arena::Handle ArenaHandle;

public:
  ObMemstoreAllocator()
      : throttle_tool_(nullptr), lock_(common::ObLatchIds::MEMSTORE_ALLOCATOR_LOCK), hlist_(), arena_() {}
  ~ObMemstoreAllocator() {}
public:
  int init();
  int start() { return OB_SUCCESS; }
  void stop() {}
  void wait() {}
  void destroy() {}
public:
  int64_t get_active_memstore_used() {
    int64_t hazard = hlist_.hazard();
    return  hazard == INT64_MAX? 0: (arena_.allocated() - hazard);
  }
  int64_t get_freezable_active_memstore_used() {
    int64_t hazard = hlist_.hazard();
    return  hazard == INT64_MAX? 0: (arena_.retired() - hazard);
  }
  int64_t get_max_cached_memstore_size() const {
    return arena_.get_max_cached_memstore_size();
  }
  int64_t hold() const { return get_memstore_quota_used(); }
  int64_t get_memstore_quota_used() const { return arena_.hold(); }
  int64_t get_frozen_memstore_pos() const {
    int64_t hazard = hlist_.hazard();
    return  hazard == INT64_MAX? 0: hazard;
  }
  int64_t get_memstore_reclaimed_pos() const { return arena_.reclaimed(); }
  int64_t get_memstore_allocated_pos() const { return arena_.allocated(); }
  int64_t get_retire_clock() const { return arena_.retired(); }

public:
  void set_nway_per_group(const int64_t nway);
  int set_memstore_threshold();

private:
  int set_memstore_threshold_without_lock();
private:
  share::TxShareThrottleTool *throttle_tool_;
  Lock lock_;
  HandleList hlist_;
  Arena arena_;
};

};     // namespace share
};     // namespace oceanbase

#endif /* OCEANBASE_ALLOCATOR_OB_GMEMSTORE_ALLOCATOR_H_ */
