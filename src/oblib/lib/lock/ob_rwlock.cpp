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

#include "ob_rwlock.h"
#include "lib/allocator/ob_malloc.h"

using namespace oceanbase;
using namespace obsys;

#ifdef _WIN32

int ObRLock::lock() const
{
  rlock_->lock_shared();
  return 0;
}

int ObRLock::trylock() const
{
  return rlock_->try_lock_shared() ? 0 : EBUSY;
}

int ObRLock::unlock() const
{
  rlock_->unlock_shared();
  return 0;
}

int ObWLock::lock() const
{
  wlock_->lock();
  return 0;
}

int ObWLock::trylock() const
{
  return wlock_->try_lock() ? 0 : EBUSY;
}

int ObWLock::unlock() const
{
  wlock_->unlock();
  return 0;
}

ObRWLock::ObRWLock(LockMode lockMode)
  : rlock_(&rwlock_),
    wlock_(&rwlock_)
{
  // std::shared_mutex is ready after construction; the Linux-specific
  // pthread_rwlockattr_setkind_np priority modes have no Windows equivalent.
  (void)lockMode;
}

ObRWLock::~ObRWLock()
{
}

#else

int ObRLock::lock() const
{
  return pthread_rwlock_rdlock(rlock_);
}

int ObRLock::trylock() const
{
  return pthread_rwlock_tryrdlock(rlock_);
}

int ObRLock::unlock() const
{
  return pthread_rwlock_unlock(rlock_);
}

int ObWLock::lock() const
{
  return pthread_rwlock_wrlock(wlock_);
}

int ObWLock::trylock() const
{
  return pthread_rwlock_trywrlock(wlock_);
}

int ObWLock::unlock() const
{
  return pthread_rwlock_unlock(wlock_);
}

ObRWLock::ObRWLock(LockMode lockMode)
  : rlock_(&rwlock_),
    wlock_(&rwlock_)
{
  pthread_rwlockattr_t attr;
  pthread_rwlockattr_init(&attr);
  // Note: pthread_rwlockattr_setkind_np is Linux-specific, not available on macOS
  // On macOS, rwlocks use default behavior (no priority mode support)
#ifdef __linux__
  if (lockMode == READ_PRIORITY) {
    pthread_rwlockattr_setkind_np(&attr, PTHREAD_RWLOCK_PREFER_READER_NP);
  } else if (lockMode == WRITE_PRIORITY) {
    pthread_rwlockattr_setkind_np(&attr, PTHREAD_RWLOCK_PREFER_WRITER_NONRECURSIVE_NP);
  }
#elif defined(__APPLE__)
  // macOS doesn't support pthread_rwlockattr_setkind_np, use default behavior
  (void)lockMode; // Suppress unused parameter warning
#endif
  pthread_rwlock_init(&rwlock_, &attr);
}

ObRWLock::~ObRWLock()
{
  pthread_rwlock_destroy(&rwlock_);
}

#endif
