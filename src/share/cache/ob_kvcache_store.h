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

#ifndef OCEANBASE_CACHE_OB_KVCACHE_STORE_H_
#define OCEANBASE_CACHE_OB_KVCACHE_STORE_H_


#include "lib/allocator/ob_retire_station.h"
#include "lib/allocator/ob_malloc.h"
#include "lib/resource/ob_cache_washer.h"
#include "share/cache/ob_cache_utils.h"
#include "share/cache/ob_kvcache_hazard_pointer.h"
#include "share/cache/ob_kvcache_inst_map.h"
#include "share/cache/ob_kvcache_struct.h"

namespace oceanbase
{
namespace common
{
class HazptrHolder;
class ObKVGlobalCache;
class ObIKVCacheStore
{
public:
  int store(
    const ObIKVCacheKey &key,
    const ObIKVCacheValue &value,
    ObKVCachePair *&kvpair,
    HazptrHolder& hazptr_holder,
    const enum ObKVCachePolicy policy = LRU);
  int alloc_kvpair(
      const int64_t key_size,
      const int64_t value_size,
      ObKVCachePair *&kvpair,
      HazptrHolder& hazptr_holder,
      const enum ObKVCachePolicy policy = LRU);
protected:
  virtual int alloc(const enum ObKVCachePolicy policy,
      const int64_t block_size, ObKVMemBlockHandle *&mb_handle) = 0;
  virtual int free(ObKVMemBlockHandle *mb_handle) = 0;
  virtual ObKVMemBlockHandle *&get_curr_mb(const enum ObKVCachePolicy policy) = 0;
  virtual bool mb_status_match(const enum ObKVCachePolicy policy, ObKVMemBlockHandle *mb_handle) = 0;
  virtual int64_t get_block_size() const = 0;
  virtual int alloc_kvpair_without_retry(
      const int64_t key_size,
      const int64_t value_size,
      ObKVCachePair *&kvpair,
      HazptrHolder &hazptr_holder,
      const enum ObKVCachePolicy policy) = 0;
};

class ObKVCacheStore final : public ObIKVCacheStore,
    public ObIMBHandleAllocator
{
public:
  static constexpr int64_t MAX_CACHE_SIZE = MAX_KVCACHE_MEMORY_SIZE;
  // Preserve the existing cache block capacity (2 MiB - 16 KiB).
  static constexpr int64_t DEFAULT_BLOCK_SIZE = 2080768;
  ObKVCacheStore();
  virtual ~ObKVCacheStore();
  int init(const int64_t max_cache_size,
           const int64_t block_size,
           const int64_t cache_memory_limit);
  void destroy();
  int set_cache_memory_limit(const int64_t cache_memory_limit);
  int refresh_score();
  bool wash();

  int get_washable_size(int64_t &washable_size);
  void flush_washable_mbs();
  int flush_washable_mbs(const bool force_flush = false);

  int sync_wash_mbs(const int64_t wash_size,
                    lib::ObICacheWasher::ObCacheMemBlock *&wash_blocks);

  virtual int alloc_mbhandle(const int64_t block_size,
                             ObKVMemBlockHandle *&mb_handle);
  virtual int alloc_mbhandle(ObKVMemBlockHandle *&mb_handle);
  virtual int free_mbhandle(ObKVMemBlockHandle *mb_handle, const bool do_retire);

  virtual int64_t get_block_size() const { return block_size_; }
  int64_t get_store_size() const { return ATOMIC_LOAD(&global_status_.store_size_); }
  // Copy hot entries into LFU blocks when allocating another block would
  // require eviction. Before then their original blocks already serve hits.
  bool needs_replacement() const
  {
    return !can_reserve_cache_size(get_store_size(), block_size_, ATOMIC_LOAD(&cache_memory_limit_));
  }
  // implement functions of ObIObKVMemBlockHandleMgr
  virtual int alloc(const enum ObKVCachePolicy policy,
      const int64_t block_size, ObKVMemBlockHandle *&mb_handle);
  virtual int free(ObKVMemBlockHandle *mb_handle);
  virtual ObKVMemBlockHandle *&get_curr_mb(const enum ObKVCachePolicy policy);
  virtual bool mb_status_match(const enum ObKVCachePolicy policy, ObKVMemBlockHandle *mb_handle);
  int get_memblock_info(ObIArray<ObKVCacheStoreMemblockInfo> &memblock_infos);
  int print_memblock_info(ObDLink *link);
  static int64_t compute_mb_handle_num(const int64_t max_cache_size, const int64_t block_size)
  {
    return max_cache_size / block_size + 2 * (WASH_THREAD_RETIRE_LIMIT + RETIRE_LIMIT * QClock::MAX_QCLOCK_SLOT_NUM);
  }
  static int64_t compute_fixed_cache_limit(const int64_t cache_memory_limit,
                                           const int64_t block_size)
  {
    return cache_memory_limit > 0 && block_size > 0
        ? cache_memory_limit / block_size * block_size
        : 0;
  }
  static int64_t compute_fixed_wash_size(const int64_t cache_size,
                                         const int64_t cache_memory_limit,
                                         const int64_t block_size)
  {
    return MAX(cache_size - compute_fixed_cache_limit(cache_memory_limit, block_size), 0);
  }
  static bool can_reserve_cache_size(const int64_t cache_size,
                                     const int64_t allocation_size,
                                     const int64_t cache_limit)
  {
    return cache_size >= 0 && allocation_size > 0 && cache_limit > 0
        && cache_size <= cache_limit
        && allocation_size <= cache_limit - cache_size;
  }
private:
  int try_flush_washable_mb(lib::ObICacheWasher::ObCacheMemBlock*& wash_blocks,
            const int64_t size_need_washed = INT64_MAX, const bool force_flush = false);
  int inner_flush_washable_mb(const int64_t size_to_wash, int64_t& size_washed,
    lib::ObICacheWasher::ObCacheMemBlock*& wash_blocks, bool force_flush);
  void free_mbs(lib::ObICacheWasher::ObCacheMemBlock* wash_blocks);
  int inner_push_memblock_info(const ObKVMemBlockHandle &handle, ObIArray<ObKVCacheStoreMemblockInfo> &memblock_infos);
  void purge_mb_handle_retire_station();
  int alloc_kvpair_without_retry(
      const int64_t key_size,
      const int64_t value_size,
      ObKVCachePair *&kvpair,
      HazptrHolder &hazptr_holder,
      const enum ObKVCachePolicy policy);

  static const int64_t SYNC_WASH_MB_TIMEOUT_US = 100 * 1000; // 100ms
  static const int64_t RETIRE_LIMIT = 2;
  static const int64_t WASH_THREAD_RETIRE_LIMIT = 64;
  static const int64_t SUPPLY_MB_NUM_ONCE = 128;
  constexpr static const double  WASH_OUT_SCORE_THRESHOLD = 1e-6;

public:
  static const int64_t MAX_MB_HANDLE_NUM = 
        MAX_CACHE_SIZE / DEFAULT_BLOCK_SIZE
        + 2 * (ObKVCacheStore::WASH_THREAD_RETIRE_LIMIT
               + ObKVCacheStore::RETIRE_LIMIT * OB_MAX_THREAD_NUM);

private:
struct WashCallBack {
  WashCallBack(ObKVCacheStore& store, uint64_t& freed_mem_size) : store_(store), freed_mem_size_(freed_mem_size) {}
  void operator()(ObKVMemBlockHandle *mb_handle);
  ObKVCacheStore& store_;
  uint64_t& freed_mem_size_;
};
struct SyncWashCallBack {
  SyncWashCallBack(ObKVCacheStore& store, HazardList& retire_list, lib::ObICacheWasher::ObCacheMemBlock*& wash_blocks,
      int64_t& size_washed, const int64_t size_to_wash)
      : store_(store),
        retire_list_(retire_list),
        wash_blocks_(wash_blocks),
        size_washed_(size_washed),
        size_to_wash_(size_to_wash)
  {}
  void operator()(ObKVMemBlockHandle *mb_handle);
  ObKVCacheStore& store_;
  HazardList& retire_list_;
  lib::ObICacheWasher::ObCacheMemBlock*& wash_blocks_;
  int64_t& size_washed_;
  const int64_t size_to_wash_;
  
};

struct StoreMBHandleCmp {
  bool operator()(const ObKVMemBlockHandle* a, const ObKVMemBlockHandle* b) const;
};
  struct WashHeap
  {
  public:
    WashHeap();
    virtual ~WashHeap();
    ObKVMemBlockHandle *add(ObKVMemBlockHandle *mb_handle);
    void reset();
    ObKVMemBlockHandle **heap_;
    int64_t heap_size_;
    int64_t mb_cnt_;
  };
private:
  int alloc_mbhandle(
    const enum ObKVCachePolicy policy,
    const int64_t block_size,
    ObKVMemBlockHandle *&mb_handle);
  int reserve_store_size(const int64_t block_size);
  bool try_reserve_store_size(const int64_t block_size,
                              const int64_t cache_limit);
  int pop_mb_handle_with_recovery(const int64_t block_size,
                                  ObKVMemBlockHandle *&mb_handle);
  void compute_wash_size(int64_t &wash_size);
  void wash_mb(ObKVMemBlockHandle *mb_handle);
  void wash_mbs(WashHeap &heap);
  int do_wash_mb(ObKVMemBlockHandle *mb_handle, void *&buf, int64_t &mb_size);
  int init_wash_heap(WashHeap &heap, const int64_t heap_size);
  int prepare_wash_structs();
  void destroy_wash_structs();

  void *alloc_mb(const int64_t block_size);
  void free_mb(void *ptr);

  static QClock &get_qclock()
  {
    static QClock qclock;
    return qclock;
  }
  static RetireStation &get_retire_station()
  {
    static RetireStation retire_station(get_qclock(), RETIRE_LIMIT);
    return retire_station;
  }

  int insert_mb_handle(common::ObDLink *head, ObKVMemBlockHandle *mb_handle);
  int remove_mb_handle(ObKVMemBlockHandle *mb_handle, const bool do_retire);
  void retire_mb_handle(ObKVMemBlockHandle *mb_handle, const bool do_retire);
  void retire_mb_handles(HazardList &retire_list, const bool do_retire);
  void reuse_mb_handles(HazardList &reclaim_list);
  bool try_supply_mb(const int64_t mb_count);
private:
  bool inited_;
  //data structures for store
  int64_t cur_mb_num_;
  int64_t max_mb_num_;
  int64_t max_cache_size_;
  int64_t cache_memory_limit_;
  int64_t block_size_;
  ObKVMemBlockHandle *mb_handles_;
  ObFixedQueue<ObKVMemBlockHandle> mb_handles_pool_;
  ObKVMemBlockHandle *active_mb_handles_[MAX_POLICY];
  ObKVCacheStatus global_status_; // TODO rename me to status_
  ObKVMemBlockList mb_list_;

  static constexpr int64_t WASH_HEAP_SIZE = 64;
  //data structures for wash
  WashHeap wash_heap_;
  lib::ObMutex wash_out_lock_;
  ObWashableSizeInfo washbale_size_info_;
  ObWashableSizeInfo tmp_washbale_size_info_;
  int64_t wash_itid_;
};

uint32_t handle_index_of(ObKVMemBlockHandle* mb_handle);

}//end namespace common
}//end namespace oceanbase

#endif //OCEANBASE_CACHE_OB_KVCACHE_STORE_H_
