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
#include <condition_variable>
#include <mutex>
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
  int timed_wait_us(const Mutex& mutex, const int64_t timeout_us) const;
private:
  DISALLOW_COPY_AND_ASSIGN(Cond);
private:

  friend class ObMonitor<Mutex>;

  bool wait_impl(const Mutex& mutex) const;
  bool timed_wait_impl(const Mutex& mutex, const ObSysTime& timeout) const;

  mutable std::condition_variable_any cond_;
};

inline bool
Cond::wait_impl(const Mutex& mutex) const
{
  std::unique_lock<const Mutex> ul(mutex, std::adopt_lock);
  cond_.wait(ul);
  (void)ul.release();
  return true;
}
}// end namespace
#endif
