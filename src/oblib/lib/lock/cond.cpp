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

#include "lib/lock/cond.h"
#include "lib/ob_abort.h"

using namespace oceanbase::common;

#ifndef _WIN32
int ob_pthread_cond_timedwait_us(pthread_cond_t *__restrict __cond,
                                 pthread_mutex_t *__restrict __mutex,
                                 int64_t timeout_us,
                                 bool use_monotonic)
{
  int ret = 0;
#if defined(__APPLE__)
  (void)use_monotonic;
  struct timespec reltime;
  reltime.tv_sec = static_cast<time_t>(timeout_us / 1000000);
  reltime.tv_nsec = static_cast<long>((timeout_us % 1000000) * 1000);
  ret = pthread_cond_timedwait_relative_np(__cond, __mutex, &reltime);
#else
  struct timespec abstime;
  clock_gettime(use_monotonic ? CLOCK_MONOTONIC : CLOCK_REALTIME, &abstime);
  abstime.tv_sec += static_cast<time_t>(timeout_us / 1000000);
  abstime.tv_nsec += static_cast<long>((timeout_us % 1000000) * 1000);
  if (abstime.tv_nsec >= 1000000000L) {
    abstime.tv_sec += 1;
    abstime.tv_nsec -= 1000000000L;
  }
  ret = pthread_cond_timedwait(__cond, __mutex, &abstime);
#endif
  return ret;
}
#endif

namespace obutil
{
#ifdef _WIN32

Cond::Cond()
{
}

Cond::~Cond()
{
}

void Cond::signal()
{
  _cond.notify_one();
}

void Cond::broadcast()
{
  _cond.notify_all();
}

#else

Cond::Cond()
{

    int rt = pthread_condattr_init(&_attr);
    if (0 != rt) {
      _OB_LOG_RET(WARN, OB_ERR_SYS, "Failed to init cond attr, err=%d", rt);
    }
    // Set the attribute to use CLOCK_MONOTONIC clock source
    // Note: pthread_condattr_setclock is not available on macOS
    // On macOS, condition variables use the system clock by default
#if defined(__linux__) || defined(__EMSCRIPTEN__)
    rt = pthread_condattr_setclock(&_attr, CLOCK_MONOTONIC);
    if (0 != rt) {
      _OB_LOG_RET(WARN, OB_ERR_SYS, "Failed to set MONOTONIC Clock, err=%d", rt);
    }
#elif defined(__APPLE__)
    // macOS doesn't support pthread_condattr_setclock, use default system clock
    (void)rt; // Suppress unused variable warning
#endif

    rt = pthread_cond_init(&_cond, &_attr);
    if (0 != rt) {
      _OB_LOG_RET(WARN, OB_ERR_SYS, "Failed to init cond, err=%d", rt);
    }
}

Cond::~Cond()
{
  int rt = pthread_condattr_destroy(&_attr);
  if (0 != rt) {
    _OB_LOG_RET(WARN, OB_ERR_SYS, "Failed to destroy cond attr, err=%d", rt);
  }
  rt = pthread_cond_destroy(&_cond);
  if (0 != rt) {
    _OB_LOG_RET(WARN, OB_ERR_SYS, "Failed to destroy cond, err=%d", rt);
  }
}

void Cond::signal()
{
    const int rt = pthread_cond_signal(&_cond);
    if (0 != rt) {
      _OB_LOG_RET(WARN, OB_ERR_SYS, "Failed to signal condition, err=%d", rt);
    }
}

void Cond::broadcast()
{
    const int rt = pthread_cond_broadcast(&_cond);
    if (0 != rt) {
      _OB_LOG_RET(WARN, OB_ERR_SYS, "Failed to broadcast condition, err=%d", rt);
    }
}
#endif
}//end namespace obutil
