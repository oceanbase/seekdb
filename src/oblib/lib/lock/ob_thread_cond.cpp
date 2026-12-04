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

#include "lib/lock/ob_thread_cond.h"

namespace oceanbase
{
namespace common
{
int ObThreadCond::init(const int32_t event_no)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
    COMMON_LOG(WARN, "The thread cond has been inited, ", K(this), KCSTRING(common::lbt()), K(ret));
  } else {
    mutex_inited_ = true;
    event_no_ = event_no;
    cond_inited_ = true;
    is_inited_ = true;
  }
  return ret;
}

void ObThreadCond::destroy()
{
  cond_inited_ = false;
  mutex_inited_ = false;
  is_inited_ = false;
}

int ObThreadCond::wait_us(const uint64_t time_us)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
    COMMON_LOG(WARN, "The thread cond has not been inited, ", K(ret), KCSTRING(lbt()));
  } else if (0 == time_us) {
    if (!cond_.wait(mutex_)) {
      ret = OB_ERR_SYS;
    }
  } else {
    const int64_t rel_us = (time_us > static_cast<uint64_t>(INT64_MAX))
        ? INT64_MAX : static_cast<int64_t>(time_us);
    const int rc = cond_.timed_wait_us(mutex_, rel_us);
    if (OB_UNLIKELY(rc != 0)) {
      if (ETIMEDOUT == rc) {
        ret = OB_TIMEOUT;
      } else {
        ret = OB_ERR_SYS;
        COMMON_LOG(WARN, "Fail to timed cond wait, ", K(time_us), K(rc), K(ret));
      }
    }
  }
  return ret;
}

} /* end namespace common */
} /* end namespace oceanbase */
