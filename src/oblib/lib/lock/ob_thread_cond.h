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

#ifndef OB_THREAD_COND_H_
#define OB_THREAD_COND_H_

#ifdef _WIN32
#include <condition_variable>
#include <mutex>
#else
#include <pthread.h>
#endif
#include "lib/wait_event/ob_wait_event.h"
#include "lib/ob_define.h"
#include "lib/lock/ob_lock_guard.h"

namespace oceanbase
{
namespace common
{
class ObThreadCond
{
public:
  ObThreadCond()
    : mutex_(),
      cond_(),
      event_no_(0),
      cond_inited_(false),
      mutex_inited_(false),
      is_inited_(false) {}
  virtual ~ObThreadCond()
  {
    destroy();
  }
  int init(const int32_t event_no);
  void destroy();
  int lock()
  {
    int ret = OB_SUCCESS;
    int tmp_ret = 0;
    if (OB_UNLIKELY(!is_inited_)) {
      ret = OB_NOT_INIT;
      COMMON_LOG(WARN, "The thread cond has not been inited, ", K(ret), KCSTRING(lbt()));
#ifdef _WIN32
    } else {
      (void)tmp_ret;
      // std::mutex::lock() throws on error instead of returning errno; callers
      // treat this member as infallible beyond the init check.
      mutex_.lock();
#else
    } else if (OB_UNLIKELY(0 != (tmp_ret = pthread_mutex_lock(&mutex_)))) {
      ret = OB_ERR_SYS;
      COMMON_LOG(WARN, "Fail to lock pthread mutex, ", K(tmp_ret), K(ret));
#endif
    }
    return ret;
  }
  int unlock()
  {
    int ret = OB_SUCCESS;
    int tmp_ret = 0;
    if (OB_UNLIKELY(!is_inited_)) {
      ret = OB_NOT_INIT;
      COMMON_LOG(WARN, "The thread cond has not been inited, ", K(ret), KCSTRING(lbt()));
#ifdef _WIN32
    } else {
      (void)tmp_ret;
      mutex_.unlock();
#else
    } else if (OB_UNLIKELY(0 != (tmp_ret = pthread_mutex_unlock(&mutex_)))) {
      ret = OB_ERR_SYS;
      COMMON_LOG(WARN, "Fail to unlock pthread mutex, ", K(tmp_ret), K(ret));
#endif
    }
    return ret;
  }
  int wait(const uint64_t time_ms = 0)
  {
    return wait_us(time_ms * 1000);
  }
  int wait_us(const uint64_t time_us = 0);
  int signal()
  {
    int ret = OB_SUCCESS;
    int tmp_ret = 0;
    if (OB_UNLIKELY(!is_inited_)) {
      ret = OB_NOT_INIT;
      COMMON_LOG(WARN, "The thread cond has not been inited, ", K(ret));
#ifdef _WIN32
    } else {
      (void)tmp_ret;
      cond_.notify_one();
#else
    } else if (OB_UNLIKELY(0 != (tmp_ret = pthread_cond_signal(&cond_)))) {
      ret = OB_ERR_SYS;
      COMMON_LOG(WARN, "Fail to signal thread cond, ", K(tmp_ret), K(ret));
#endif
    }
    return ret;
  }
  int broadcast()
  {
    int ret = OB_SUCCESS;
    int tmp_ret = 0;
    if (OB_UNLIKELY(!is_inited_)) {
      ret = OB_NOT_INIT;
      COMMON_LOG(WARN, "The thread cond has not been inited, ", K(this), KCSTRING(common::lbt()), K(ret));
#ifdef _WIN32
    } else {
      (void)tmp_ret;
      cond_.notify_all();
#else
    } else if (OB_UNLIKELY(0 != (tmp_ret = pthread_cond_broadcast(&cond_)))) {
      ret = OB_ERR_SYS;
      COMMON_LOG(WARN, "Fail to broadcast thread cond, ", K(tmp_ret), K(ret));
#endif
    }
    return ret;
  }
  bool is_inited() { return is_inited_; } //for reuse, no need init again
private:
#ifdef _WIN32
  std::mutex mutex_;
  std::condition_variable cond_;
#else
  pthread_mutex_t mutex_;
  pthread_cond_t cond_;
#endif
  int32_t event_no_;
  bool cond_inited_;
  bool mutex_inited_;
  bool is_inited_;
private:
  DISALLOW_COPY_AND_ASSIGN(ObThreadCond);
};

typedef lib::ObLockGuard<ObThreadCond> ObThreadCondGuard;

} /* namespace common */
} /* namespace oceanbase */

#endif /* OB_THREAD_COND_H_ */
