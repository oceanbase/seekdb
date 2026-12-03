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


#include "rust/config.h"
#include "ob_share_throttle_define.h"
#include "lib/alloc/alloc_func.h"
#include "lib/ob_define.h"
#include "storage/throttle/ob_throttle_info.h"
#include "share/config/ob_server_config.h"


namespace oceanbase {

namespace share {

void read_writing_throttle_config(int64_t &trigger_percentage, int64_t &max_duration)
{
  trigger_percentage = config::writing_throttling_trigger_percentage();
  max_duration = config::writing_throttling_maximum_duration();
}

int64_t BlockAllocatorThrottlePolicy::resource_unit_size()
{
  return common::OB_MALLOC_NORMAL_BLOCK_SIZE;
}

void BlockAllocatorThrottlePolicy::adaptive_update_limit(int64_t,
                                                         int64_t configured_limit,
                                                         int64_t &resource_limit,
                                                         int64_t &,
                                                         bool &is_updated)
{
  is_updated = resource_limit != configured_limit;
  resource_limit = configured_limit;
}

int64_t FakeAllocatorForTxShare::resource_unit_size()
{
  static const int64_t SHARE_RESOURCE_UNIT_SIZE = 2L * 1024L * 1024L; /* 2MB */
  return SHARE_RESOURCE_UNIT_SIZE;
}

int64_t get_tx_share_memory_limit()
{
  static constexpr int64_t LOW_RESOURCE_MEMORY_BUDGET = (32LL << 30) / 5; // 6.4 GiB
  static constexpr int64_t MEMORY_FRACTION_DENOMINATOR = 16;
  static constexpr int64_t SMALL_TX_SHARE_MEMORY_NUMERATOR = 11; // 68.75%
  static constexpr int64_t LARGE_TX_SHARE_MEMORY_NUMERATOR = 13; // 81.25%
  const int64_t memory_budget = lib::get_memory_budget();
  const int64_t numerator = memory_budget <= LOW_RESOURCE_MEMORY_BUDGET
      ? SMALL_TX_SHARE_MEMORY_NUMERATOR
      : LARGE_TX_SHARE_MEMORY_NUMERATOR;
  return memory_budget / MEMORY_FRACTION_DENOMINATOR * numerator
      + memory_budget % MEMORY_FRACTION_DENOMINATOR * numerator
          / MEMORY_FRACTION_DENOMINATOR;
}

void FakeAllocatorForTxShare::init_throttle_config(int64_t &resource_limit,
                                                   int64_t &trigger_percentage,
                                                   int64_t &max_duration)
{
  resource_limit = get_tx_share_memory_limit();
  read_writing_throttle_config(trigger_percentage, max_duration);
}

void FakeAllocatorForTxShare::adaptive_update_limit(const int64_t holding_size,
                                                    const int64_t config_specify_resource_limit,
                                                    int64_t &resource_limit,
                                                    int64_t &last_update_limit_ts,
                                                    bool &is_updated)
{
  UNUSEDx(holding_size, config_specify_resource_limit, resource_limit,
          last_update_limit_ts);
  is_updated = false;
}

void PrintThrottleUtil::pirnt_throttle_info(const int err_code,
                                            const char *throttle_unit_name,
                                            const int64_t sleep_time,
                                            const int64_t left_interval,
                                            const int64_t expected_wait_time,
                                            const int64_t abs_expire_time,
                                            const ObThrottleInfoGuard &share_ti_guard,
                                            const ObThrottleInfoGuard &module_ti_guard,
                                            bool &has_printed_lbt)
{
  int ret = err_code;
  const int64_t WARN_LOG_INTERVAL = 1LL * 60L * 1000L * 1000L /* one minute */;
  if (sleep_time > (WARN_LOG_INTERVAL) && TC_REACH_TIME_INTERVAL(WARN_LOG_INTERVAL)) {
    SHARE_LOG(WARN,
              "[Throttling] Attention!! Sleep More Than One Minute!!",
              "Throttle Unit Name",
              throttle_unit_name,
              K(sleep_time),
              K(left_interval),
              K(expected_wait_time),
              K(abs_expire_time),
              KPC(share_ti_guard.throttle_info()),
              KPC(module_ti_guard.throttle_info()));
    if (!has_printed_lbt) {
      has_printed_lbt = true;
      SHARE_LOG(INFO,
                "[Throttling] (report write throttle info) LBT Info",
                "Throttle Unit Name",
                throttle_unit_name,
                K(lbt()));
    }
  }
}

void PrintThrottleUtil::print_throttle_statistic(const int err_code,
                                                 const char *throttle_unit_name,
                                                 const int64_t sleep_time,
                                                 const int64_t throttle_memory_size)
{
  int ret = err_code;
  const int64_t THROTTLE_LOG_INTERVAL = 1L * 1000L * 1000L; /*one seconds*/
  if (sleep_time > 0 && REACH_TIME_INTERVAL(THROTTLE_LOG_INTERVAL)) {
    SHARE_LOG(INFO,
              "[Throttling] (report write throttle info) Time Info",
              "Throttle Unit Name",
              throttle_unit_name,
              "Throttle Sleep Time(us)",
              sleep_time,
              "Throttle Memory Size",
              throttle_memory_size);
  }
}

}  // namespace share
}  // namespace oceanbase
