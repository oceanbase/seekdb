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

#ifndef  OCEANBASE_COMMON_QUEUE_THREAD_H_
#define  OCEANBASE_COMMON_QUEUE_THREAD_H_
#ifdef __linux__
#include <sys/epoll.h>
#endif
#include "lib/ob_define.h"
#include "lib/queue/ob_fixed_queue.h"
#include "lib/allocator/page_arena.h"
#include "lib/lock/ob_drw_lock.h"
#include "lib/net/ob_addr.h"
#include "lib/metrics/ob_counter.h"

namespace oceanbase
{
namespace common
{
class ObCond
{
  static const int64_t SPIN_WAIT_NUM = 0;
  static const int64_t BUSY_INTERVAL = 1000;
public:
  explicit ObCond(const int64_t spin_wait_num = SPIN_WAIT_NUM);
  ~ObCond();
public:
  void signal();
  int timedwait(const int64_t time_us);
  int wait();
private:
  const int64_t spin_wait_num_;
  volatile bool bcond_;
  int64_t last_waked_time_;
  pthread_cond_t cond_;
  pthread_mutex_t mutex_;
} __attribute__((aligned(64)));

}
}

#endif //OCEANBASE_COMMON_QUEUE_THREAD_H_
