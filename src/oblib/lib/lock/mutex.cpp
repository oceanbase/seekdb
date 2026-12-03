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

#include "lib/lock/mutex.h"

namespace obutil
{

ObUtilMutex::ObUtilMutex()
{
}

ObUtilMutex::~ObUtilMutex()
{
}

bool ObUtilMutex::trylock() const
{
  return mutex_.try_lock();
}

void ObUtilMutex::lock() const
{
  mutex_.lock();
}

void ObUtilMutex::unlock() const
{
  mutex_.unlock();
}

bool ObUtilMutex::will_unlock() const
{
  return true;
}
}//end namespace obutil
