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

namespace obutil
{

Cond::Cond()
{
}

Cond::~Cond()
{
}

void Cond::signal()
{
  cond_.notify_one();
}

void Cond::broadcast()
{
  cond_.notify_all();
}

bool Cond::wait(const Mutex& mutex) const
{
  return wait_impl(mutex);
}

bool Cond::timed_wait_impl(const Mutex& mutex, const ObSysTime& timeout) const
{
  bool ret = true;
  if (timeout < ObSysTime::microSeconds(0)) {
    _OB_LOG(ERROR,"%s","InvalidTimeoutException");
    ret = false;
  } else {
    std::unique_lock<const Mutex> ul(mutex, std::adopt_lock);
    (void)cond_.wait_for(ul, std::chrono::microseconds(timeout.toMicroSeconds()));
    (void)ul.release();
  }
  return ret;
}

int Cond::timed_wait_us(const Mutex& mutex, const int64_t timeout_us) const
{
  std::unique_lock<const Mutex> ul(mutex, std::adopt_lock);
  const bool timed_out =
      std::cv_status::timeout == cond_.wait_for(ul, std::chrono::microseconds(timeout_us));
  (void)ul.release();
  return timed_out ? ETIMEDOUT : 0;
}
}//end namespace obutil
