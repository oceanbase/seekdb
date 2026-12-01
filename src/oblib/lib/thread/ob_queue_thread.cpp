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
#ifdef _WIN32
  // std::condition_variable/std::mutex are ready after construction.
#else
  pthread_mutex_init(&mutex_, NULL);
  if (0 != pthread_cond_init(&cond_, NULL)) {
    _OB_LOG_RET(ERROR, common::OB_ERR_SYS, "pthread_cond_init failed");
  }
#endif
}

ObCond::~ObCond()
{
#ifndef _WIN32
  pthread_mutex_destroy(&mutex_);
  pthread_cond_destroy(&cond_);
#endif
}

void ObCond::signal()
{
  if (false == ATOMIC_CAS(&bcond_, false, true)) {
    __sync_synchronize();
#ifdef _WIN32
    std::lock_guard<std::mutex> guard(mutex_);
    cond_.notify_one();
#else
    (void)pthread_mutex_lock(&mutex_);
    (void)pthread_cond_signal(&cond_);
    (void)pthread_mutex_unlock(&mutex_);
#endif
  }
}

int ObCond::wait()
{
  int ret = OB_SUCCESS;
#ifdef _WIN32
  std::unique_lock<std::mutex> ul(mutex_);
  while (false == ATOMIC_CAS(&bcond_, true, false)) {
    cond_.wait(ul);
  }
#else
  pthread_mutex_lock(&mutex_);
  while (false == ATOMIC_CAS(&bcond_, true, false)) {
    int tmp_ret = pthread_cond_wait(&cond_, &mutex_);
    if (ETIMEDOUT == tmp_ret) {
      ret = OB_TIMEOUT;
      break;
    }
  }
  pthread_mutex_unlock(&mutex_);
#endif
  return ret;
}

}
}
