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
#ifdef _WIN32
#include <condition_variable>
#include <mutex>
#endif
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
public:
  ObCond();
  ~ObCond();
public:
  void signal();
  int wait();
private:
  volatile bool bcond_;
#ifdef _WIN32
  std::condition_variable cond_;
  std::mutex mutex_;
#else
  pthread_cond_t cond_;
  pthread_mutex_t mutex_;
#endif
} __attribute__((aligned(64)));

}
}

#endif //OCEANBASE_COMMON_QUEUE_THREAD_H_
