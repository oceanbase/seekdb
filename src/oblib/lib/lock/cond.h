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

#ifndef COND_H
#define COND_H
#ifdef _WIN32
#include <condition_variable>
#include <mutex>
#else
#include <pthread.h>
#endif
#include <time.h>
#include "lib/lock/mutex.h"
#include "lib/time/Time.h"
#include "lib/ob_define.h"
#include "lib/oblog/ob_log.h"
#include "lib/wait_event/ob_wait_event.h"

namespace obutil
{
template<class T> class ObMonitor;

/**
 * A wrapper class of pthread condition that implements a condition variable.
 * @note The condition variable itself is not thread safe and should be protected
 * by a mutex.
 * See also ObThreadCond which is suitable for most situations.
 */
class ObUtilMutex;
typedef ObUtilMutex Mutex;
class Cond
{
public:

  Cond();
  ~Cond();

  void signal();
  void broadcast();
  bool wait(const Mutex& mutex) const;
  bool timed_wait(const Mutex& mutex, const ObSysTime& timeout) const;
  inline int timed_wait_us(const Mutex& mutex, const int64_t timeout_us) const;
private:
  DISALLOW_COPY_AND_ASSIGN(Cond);
private:

  friend class ObMonitor<Mutex>;

  bool wait_impl(const Mutex& mutex) const;
  bool timed_wait_impl(const Mutex& mutex, const ObSysTime& timeout) const;

#ifdef _WIN32
  mutable std::condition_variable _cond;
#else
  mutable pthread_cond_t _cond;
  mutable pthread_condattr_t _attr;
#endif
};

inline bool
Cond::wait_impl(const Mutex& mutex) const
{
  bool ret = true;
#ifdef _WIN32
  typedef Mutex::LockState LockState;

  LockState state;
  mutex.unlock(state);
  {
    std::unique_lock<std::mutex> ul(*state.mutex, std::adopt_lock);
    _cond.wait(ul);
    (void)ul.release();
  }
  mutex.lock(state);
#else
  typedef Mutex::LockState LockState;

  LockState state;
  mutex.unlock(state);
  const int rc = pthread_cond_wait(&_cond, state.mutex);
  mutex.lock(state);

  if ( 0 != rc ) {
    _OB_LOG(ERROR,"%s","ThreadSyscallException");
    ret = false;
  }
#endif
  return ret;
}

inline bool
Cond::timed_wait_impl(const Mutex& mutex, const ObSysTime& timeout) const
{
  bool ret = true;
  if (timeout < ObSysTime::microSeconds(0)) {
    _OB_LOG(ERROR,"%s","InvalidTimeoutException");
    ret = false;
  } else {
    typedef Mutex::LockState LockState;

    LockState state;
    mutex.unlock(state);

    // Use portable timed wait with relative timeout to avoid clock drift issues on macOS
    // Note: Cond class uses pthread_condattr_setclock(CLOCK_MONOTONIC) on Linux, so pass true
    const int rc = ob_pthread_cond_timedwait_us(&_cond, state.mutex, timeout.toMicroSeconds(), true);
    mutex.lock(state);

    if (rc != 0) {
      if ( rc != ETIMEDOUT ) {
        _OB_LOG(ERROR,"%s","ThreadSyscallException");
        ret = false;
      }
    }
  }
  return ret;
}
}// end namespace

inline int obutil::Cond::timed_wait_us(const Mutex& mutex, const int64_t timeout_us) const
{
  typedef Mutex::LockState LockState;
  LockState state;
  mutex.unlock(state);
  const int rc = ob_pthread_cond_timedwait_us(&_cond, state.mutex, timeout_us, true);
  mutex.lock(state);
  return rc;
}
#endif
