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
#include "ob_weak_read_util.h"
#include "share/ob_server_struct.h"
#include "storage/tx/ob_timestamp_service.h"
#include "storage/tx/ob_ts_mgr.h"
namespace oceanbase
{
using namespace common;
using namespace share;
namespace transaction
{

// following bellow, weak read version calulate as 'now - max_stale_time', to support weak read version increase
// 1. no partitions in server
// 2. all partitions offline
// 3. all partitions delay too much or in invalid status
int ObWeakReadUtil::generate_min_weak_read_version(SCN &scn)
{
  int ret = OB_SUCCESS;
  
  int64_t max_stale_time = 0;
  // generating min weak version version should statisfy following constraint
  // 1. not smaller than max_stale_time_for_weak_consistency - DEFAULT_MAX_STALE_BUFFER_TIME
  // 2. not bigger than readable snapshot version
  int64_t buffer_time = std::max(
          std::min(static_cast<int64_t>(config::weak_read_version_refresh_interval()),
                   static_cast<int64_t>(DEFAULT_REPLICA_KEEPALIVE_INTERVAL)),
          static_cast<int64_t>(DEFAULT_MAX_STALE_BUFFER_TIME));

  if (share::server_is_recovery_mode()) {
    max_stale_time = config::max_stale_time_for_weak_consistency()
                     + transaction::ObTimestampService::TIMESTAMP_RECOVERY_SAFETY_RANGE
                     - buffer_time;
  } else {
    max_stale_time = config::max_stale_time_for_weak_consistency() - buffer_time;
  }

  max_stale_time = std::max(max_stale_time, static_cast<int64_t>(DEFAULT_REPLICA_KEEPALIVE_INTERVAL));
  SCN tmp_scn;
  if (OB_FAIL(OB_TS_MGR.get_gts(tmp_scn))) {
  } else {
    // the unit of max_stale_time is us, we should change to ns
    scn.convert_from_ts(tmp_scn.convert_to_ts() - max_stale_time);
  }

  return ret;
}

bool ObWeakReadUtil::enable_monotonic_weak_read()
{
  return config::enable_monotonic_weak_read();
}

int64_t ObWeakReadUtil::max_stale_time_for_weak_consistency()
{
  return config::max_stale_time_for_weak_consistency();
}

}// transaction
}// oceanbase
