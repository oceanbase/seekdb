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

#ifndef OCEABASE_SHARE_THROTTLE_OB_SHARE_RESOURCE_THROTTLE_TOOL_H
#define OCEABASE_SHARE_THROTTLE_OB_SHARE_RESOURCE_THROTTLE_TOOL_H

#include "ob_throttle_unit.h"

#include "lib/time/ob_clock_generator.h"
#include "storage/allocator/ob_memstore_allocator.h"
#include "storage/allocator/ob_tx_data_allocator.h"
#include "storage/allocator/ob_mds_allocator.h"
#include "lib/container/ob_tuple.h"  // ObTuple, previously hidden behind the trans_define include chain, make the dependency explicit
#include "lib/time/ob_clock_generator.h"
#include "lib/container/ob_tuple.h"
#include "storage/allocator/ob_memstore_allocator.h"
#include "storage/allocator/ob_tx_data_allocator.h"
#include "storage/allocator/ob_mds_allocator.h"


namespace oceanbase {
namespace share {

template <typename ALLOCATOR>
struct ModuleThrottleTool 
{
  ALLOCATOR *allocator_;
  ObThrottleUnit<ALLOCATOR> module_throttle_unit_;
  ModuleThrottleTool<ALLOCATOR>()
      : allocator_(nullptr), module_throttle_unit_(ALLOCATOR::throttle_unit_name(), ALLOCATOR::resource_unit_size()) {}

  TO_STRING_KV(KP(allocator_), K(module_throttle_unit_));
};

// The two stage throttle tool, which manages a share resource throttle unit and some module resource throttle unit
template <typename FakeAllocator, typename ...Args>
class ObShareResourceThrottleTool 
{
private:
  static const int64_t DEFAULT_THROTTLE_SLEEP_INTERVAL = 20 * 1000;
private: // Functors for ShareResourceThrottleTool
  struct SumModuleHoldResourceFunctor {
    int64_t sum_;

    SumModuleHoldResourceFunctor() : sum_(0) {}

    template <typename ALLOCATOR,
              typename std::enable_if<
                  std::is_same<typename std::decay<FakeAllocator>::type, typename std::decay<ALLOCATOR>::type>::value,
                  bool>::type = true>
    int operator()(const ModuleThrottleTool<ALLOCATOR> &obj)
    {
      sum_ += 0;
      return OB_SUCCESS;
    }

    template <typename ALLOCATOR,
              typename std::enable_if<
                  !std::is_same<typename std::decay<FakeAllocator>::type, typename std::decay<ALLOCATOR>::type>::value,
                  bool>::type = true>
    int operator()(const ModuleThrottleTool<ALLOCATOR> &obj)
    {
      sum_ += obj.allocator_->hold();
      return OB_SUCCESS;
    }
  };

public:
  ObShareResourceThrottleTool() {}
  ObShareResourceThrottleTool(ObShareResourceThrottleTool &) = delete;
  ObShareResourceThrottleTool &operator= (ObShareResourceThrottleTool &) = delete;

  template <typename HEAD, typename ... OTHERS>
  int init(HEAD *head, OTHERS * ... others);

  template <typename TAIL>
  int init(TAIL *tail);

  template <typename ALLOCATOR>
  void alloc_resource(const int64_t resource_size, const int64_t abs_expire_time, bool &is_throttled);

  template <typename ALLOCATOR>
  void alloc_and_record_resource(int64_t resource_size,
                                 int64_t abs_expire_time,
                                 int64_t &(*throttled_alloc)())
  {
    bool is_throttled = false;
    alloc_resource<ALLOCATOR>(resource_size, abs_expire_time, is_throttled);
    if (OB_UNLIKELY(is_throttled)) {
      throttled_alloc() += resource_size;
    }
  }

  template <typename ALLOCATOR>
  bool has_triggered_throttle();

  template <typename ALLOCATOR>
  bool exceeded_resource_limit(const int64_t alloc_size);
  template <typename ALLOCATOR>
  bool is_throttling(ObThrottleInfoGuard &share_ti_guard, ObThrottleInfoGuard &module_ti_guard);
  
  template <typename ALLOCATOR>
  bool still_throttling(ObThrottleInfoGuard &share_ti_guard, ObThrottleInfoGuard &module_ti_guard);

  template <typename ALLOCATOR>
  int64_t expected_wait_time(ObThrottleInfoGuard &share_ti_guard, ObThrottleInfoGuard &module_ti_guard);

  template <typename ALLOCATOR>
  void do_throttle(const int64_t abs_expire_time);

  template <typename ALLOCATOR>
  void skip_throttle(const int64_t skip_size);

  template <typename ALLOCATOR>
  void skip_throttle(const int64_t skip_size,
                     ObThrottleInfoGuard &share_ti_guard,
                     ObThrottleInfoGuard &module_ti_guard);

  template <typename ALLOCATOR>
  void set_resource_limit(const int64_t resource_limit);
  template <typename ALLOCATOR>
  int64_t get_resource_limit();

  template <typename ALLOCATOR>
  void update_throttle_config(const int64_t resource_limit,
                              const int64_t trigger_percentage,
                              const int64_t max_duration,
                              bool &config_changed);
  
  template <typename ALLOCATOR>
  void enable_adaptive_limit();


  template <typename ALLOCATOR>
  char *unit_name();

  TO_STRING_KV(KP(this), K(module_throttle_tuple_));

private:
  template <typename ALLOCATOR>
  int init_one_(ALLOCATOR *allocator);

private:
  ObTuple<ModuleThrottleTool<FakeAllocator>, ModuleThrottleTool<Args>...> module_throttle_tuple_;

};

}  // namespace share
}  // namespace oceanbase

#ifndef OCEABASE_SHARE_THROTTLE_OB_SHARE_RESOURCE_THROTTLE_TOOL_H_IPP
#define OCEABASE_SHARE_THROTTLE_OB_SHARE_RESOURCE_THROTTLE_TOOL_H_IPP
#include "ob_share_resource_throttle_tool.ipp"
#endif

#endif
