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

#include "lib/thread/ob_queue_thread.h"

namespace oceanbase
{
namespace common
{
ObCond::ObCond() : bcond_(false)
{
}

ObCond::~ObCond()
{
}

void ObCond::signal()
{
  if (false == ATOMIC_CAS(&bcond_, false, true)) {
    __sync_synchronize();
    mutex_.lock();
    cond_.signal();
    mutex_.unlock();
  }
}

int ObCond::wait()
{
  int ret = OB_SUCCESS;
  mutex_.lock();
  while (false == ATOMIC_CAS(&bcond_, true, false)) {
    (void)cond_.wait(mutex_);
  }
  mutex_.unlock();
  return ret;
}

}
}
