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

#ifndef  OCEANBASE_LIB_HASH_OB_HASHUTILS_
#define  OCEANBASE_LIB_HASH_OB_HASHUTILS_

#include <stdlib.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <errno.h>
#ifndef _WIN32
#include <pthread.h>
#else
#include <mutex>
#include <condition_variable>
#include <chrono>
#endif
#ifndef _WIN32
#include <sys/time.h>
#else
// Windows: sys/time.h not needed, use winsock2 for timeval and windows.h for time functions
#include <winsock2.h>
#include <windows.h>
#ifdef ERROR
#undef ERROR
#endif

// Windows: implement gettimeofday
inline int gettimeofday(struct timeval* tp, void* tzp) {
  (void)tzp;  // timezone parameter not used
  // Windows epoch: 1601-01-01, Unix epoch: 1970-01-01
  // Difference: 11644473600 seconds
  const uint64_t EPOCH_DIFFERENCE = 11644473600ULL;
  FILETIME file_time;
  GetSystemTimePreciseAsFileTime(&file_time);
  
  // Convert FILETIME (100-nanosecond intervals) to timeval
  uint64_t time = ((uint64_t)file_time.dwHighDateTime << 32) | file_time.dwLowDateTime;
  time /= 10;  // Convert to microseconds
  time -= EPOCH_DIFFERENCE * 1000000ULL;  // Adjust epoch
  
  tp->tv_sec = (long)(time / 1000000ULL);
  tp->tv_usec = (long)(time % 1000000ULL);
  return 0;
}
#endif
#include <algorithm>
#include <typeinfo>
#include <type_traits>
#include "lib/utility/ob_platform_utils.h"  // Platform compatibility layer (includes spinlock compat)
#include "lib/utility/ob_utility.h"
#include "lib/utility/utility.h"
#include "lib/oblog/ob_log.h"
#include "lib/hash_func/murmur_hash.h"
#include "lib/string/ob_string.h"
#include "lib/allocator/ob_malloc.h"
#include "lib/lock/ob_spin_rwlock.h"
#include "lib/lock/ob_latch.h"
#include "lib/utility/ob_print_utils.h"

#define HASH_FATAL    ERROR
#define HASH_WARNING  WARN
#define HASH_NOTICE   INFO
#define HASH_TRACE    DEBUG
#define HASH_DEBUG    DEBUG

#ifndef _PERF_TEST_
#define HASH_WRITE_LOG(_loglevel_, _fmt_, args...) { \
    _OB_LOG(_loglevel_, _fmt_, ##args); \
  }
#define HASH_WRITE_LOG_RET(_loglevel_, errcode, _fmt_, args...) { \
    _OB_LOG_RET(_loglevel_, errcode, _fmt_, ##args); \
  }
#else
#define HASH_WRITE_LOG(_loglevel_, _fmt_, args...) { \
#define HASH_WRITE_LOG_RET(_loglevel_, errcode, _fmt_, args...) { \
  }
#endif



namespace oceanbase
{
namespace common
{
namespace hash
{

template <typename Key, typename Node>
int find_chained_hash_node(const bool inited, const Key &key, Node *head, Node *&node)
{
  node = nullptr;
  if (!inited) {
    return OB_NOT_INIT;
  }
  for (Node *cur = head; nullptr != cur; cur = cur->next_) {
    if (cur->key_ == key) {
      node = cur;
      break;
    }
  }
  return OB_SUCCESS;
}

template <typename Key, typename Node, typename Value>
int insert_chained_hash_node(
    const bool inited, const Key &key, const Value &value, ObIAllocator &allocator, Node *&bucket)
{
  int ret = OB_SUCCESS;
  Node *node = nullptr;
  if (OB_FAIL(find_chained_hash_node(inited, key, bucket, node))) {
  } else if (nullptr != node) {
    ret = OB_HASH_EXIST;
  } else if (OB_ISNULL(node = static_cast<Node *>(allocator.alloc(sizeof(Node))))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    node->key_ = key;
    node->value_ = value;
    node->next_ = bucket;
    bucket = node;
  }
  return ret;
}

template <typename Key, typename Node, typename Value>
int get_chained_hash_value(const bool inited, const Key &key, Node *bucket, Value &value)
{
  int ret = OB_SUCCESS;
  Node *node = nullptr;
  if (OB_FAIL(find_chained_hash_node(inited, key, bucket, node))) {
  } else if (nullptr == node) {
    ret = OB_HASH_NOT_EXIST;
  } else {
    value = node->value_;
  }
  return ret;
}
// Keep native synchronization lifetime inside the owning wrapper, rather than
// making the container decide which platforms need resource cleanup.
// On Windows the pthread-native overloads are gone together with the
// devdeps-pthreads dependency; the generic template fallback below covers
// std::mutex / std::shared_mutex / ob_pthread_spinlock_t / std::condition_variable,
// which are all ready after construction and need no explicit destroy.
#if !defined(_WIN32)
inline int init_hash_sync(pthread_rwlock_t &value) { return pthread_rwlock_init(&value, NULL); }
inline int init_hash_sync(pthread_mutex_t &value) { return pthread_mutex_init(&value, NULL); }
#if !defined(__APPLE__)
// macOS implements pthread_spinlock_t as an alias of pthread_mutex_t.
inline int init_hash_sync(pthread_spinlock_t &value) { return pthread_spin_init(&value, PTHREAD_PROCESS_PRIVATE); }
#endif
inline int init_hash_sync(pthread_cond_t &value) { return pthread_cond_init(&value, NULL); }
#endif
template <typename T> inline int init_hash_sync(T &) { return 0; }

#if !defined(_WIN32)
inline void destroy_hash_sync(pthread_rwlock_t &value) { pthread_rwlock_destroy(&value); }
inline void destroy_hash_sync(pthread_mutex_t &value) { pthread_mutex_destroy(&value); }
#if !defined(__APPLE__)
inline void destroy_hash_sync(pthread_spinlock_t &value) { pthread_spin_destroy(&value); }
#endif
inline void destroy_hash_sync(pthread_cond_t &value) { pthread_cond_destroy(&value); }
#endif
template <typename T> inline void destroy_hash_sync(T &) {}

template <typename T>
class HashSyncIniter
{
public:
  explicit HashSyncIniter(T &value) : initialized_(0 == init_hash_sync(value)) {}
  bool lock_succ() const { return initialized_; }
private:
  bool initialized_;
};

template <typename T, typename Initer = HashSyncIniter<T> >
class HashSync
{
public:
  HashSync() : value_(), initialized_(Initer(value_).lock_succ()) {}
  ~HashSync()
  {
    if (initialized_) {
      destroy_hash_sync(value_);
    }
  }
  bool is_initialized() const { return initialized_; }
  T &get()
  {
    abort_unless(initialized_);
    return value_;
  }
private:
  T value_;
  bool initialized_;
  DISALLOW_COPY_AND_ASSIGN(HashSync);
};

/**
 * Discard error code alias, please use the OB_HASH_XXX macros directly.
 *
enum
{
  HASH_EXIST = OB_HASH_EXIST,
  HASH_NOT_EXIST = OB_HASH_NOT_EXIST,
  HASH_OVERWRITE_SUCC = OB_HASH_OVERWRITE_SUCC,
  HASH_INSERT_SUCC = OB_HASH_INSERT_SUCC,
  HASH_GET_TIMEOUT = OB_HASH_GET_TIMEOUT,
  HASH_PLACEMENT_RETRY = OB_HASH_PLACEMENT_RETRY,
  HASH_FULL = OB_HASH_FULL,

  HASH_INVALID_ARGUMENT = OB_INVALID_ARGUMENT,
  HASH_NOT_INIT = OB_NOT_INIT,
  HASH_INIT_TWICE = OB_INIT_TWICE,
  HASH_CREATE_ERROR = OB_INIT_FAIL,
  HASH_ALLOC_MEM_FAIL = OB_ALLOCATE_MEMORY_FAILED,
  HASH_ERR = OB_ERR_UNEXPECTED, // general error
};
**/

class SpinLocker
{
public:
  explicit SpinLocker(ob_pthread_spinlock_t &spin) : succ_(false), spin_(NULL)
  {
    int pret = ob_pthread_spin_lock(&spin);
    if (0 != pret) {
      HASH_WRITE_LOG_RET(HASH_WARNING, OB_ERR_SYS, "lock spin fail errno=%u", pret);
    } else {
      //HASH_WRITE_LOG(HASH_DEBUG, "lock spin succ spin=%p", &spin);
      spin_ = &spin;
      succ_ = true;
    }
  }
  ~SpinLocker()
  {
    if (NULL != spin_) {
      ob_pthread_spin_unlock(spin_);
      //HASH_WRITE_LOG(HASH_DEBUG, "unlock spin succ spin=%p", spin_);
    }
  }
  bool lock_succ() const
  {
    return succ_;
  }
private:
  SpinLocker() {}
private:
  bool succ_;
  ob_pthread_spinlock_t *spin_;
};

#ifdef _WIN32
class MutexLocker
{
public:
  explicit MutexLocker(std::mutex &mutex) : succ_(false), mutex_(NULL)
  {
    // std::mutex::lock() has no error return; treat the acquisition as always
    // successful, matching the pthreads4w behaviour it replaces.
    mutex.lock();
    mutex_ = &mutex;
    succ_ = true;
  }
  ~MutexLocker()
  {
    if (NULL != mutex_) {
      mutex_->unlock();
    }
  }
  bool lock_succ() const
  {
    return succ_;
  }
private:
  MutexLocker() {}
private:
  bool succ_;
  std::mutex *mutex_;
};
#else
class MutexLocker
{
public:
  explicit MutexLocker(pthread_mutex_t &mutex) : succ_(false), mutex_(NULL)
  {
    int pret = pthread_mutex_lock(&mutex);
    if (0 != pret) {
      HASH_WRITE_LOG_RET(HASH_WARNING, OB_ERR_SYS, "lock mutex fail errno=%u", pret);
    } else {
      //HASH_WRITE_LOG(HASH_DEBUG, "lock mutex succ mutex=%p", &mutex);
      mutex_ = &mutex;
      succ_ = true;
    }
  }
  ~MutexLocker()
  {
    if (NULL != mutex_) {
      (void)pthread_mutex_unlock(mutex_);
      //HASH_WRITE_LOG(HASH_DEBUG, "unlock mutex succ mutex=%p", mutex_);
    }
  }
  bool lock_succ() const
  {
    return succ_;
  }
private:
  MutexLocker() {}
private:
  bool succ_;
  pthread_mutex_t *mutex_;
};
#endif

#ifdef _WIN32
class MutexWaiter
{
public:
  MutexWaiter() {}
  ~MutexWaiter() {}
  int operator()(std::condition_variable &cond, std::mutex &lock, struct timespec &ts)
  {
    // Callers pass an absolute epoch-microseconds deadline in ts (see the
    // microseconds_to_ts users); std::condition_variable waits on a relative
    // duration, so convert it back and clamp to a non-negative wait.
    struct timeval now_tv;
    (void)gettimeofday(&now_tv, NULL);
    const int64_t abs_us = (int64_t)ts.tv_sec * 1000000 + (int64_t)ts.tv_nsec / 1000;
    const int64_t now_us = (int64_t)now_tv.tv_sec * 1000000 + (int64_t)now_tv.tv_usec;
    int64_t rel_us = abs_us - now_us;
    if (rel_us < 0) {
      rel_us = 0;
    }
    // The caller holds the mutex (bucket_lock_cond); adopt_lock hands it to
    // the condition_variable and release() keeps it locked on return, matching
    // the pthread_cond_timedwait contract.
    std::unique_lock<std::mutex> ul(lock, std::adopt_lock);
    const std::cv_status status = cond.wait_for(ul, std::chrono::microseconds(rel_us));
    (void)ul.release();
    return (std::cv_status::timeout == status) ? ETIMEDOUT : 0;
  }
};
#else
class MutexWaiter
{
public:
  MutexWaiter() {}
  ~MutexWaiter() {}
  int operator()(pthread_cond_t &cond, pthread_mutex_t &lock, struct timespec &ts)
  {
    return pthread_cond_timedwait(&cond, &lock, &ts);
  }
};
#endif

#ifdef _WIN32
class MutexBroadCaster
{
public:
  MutexBroadCaster() {}
  ~MutexBroadCaster() {}
  int operator()(std::condition_variable &cond)
  {
    cond.notify_all();
    return 0;
  }
};
#else
class MutexBroadCaster
{
public:
  MutexBroadCaster() {}
  ~MutexBroadCaster() {}
  int operator()(pthread_cond_t &cond)
  {
    return pthread_cond_broadcast(&cond);
  }
};
#endif

#if !defined(_WIN32)
class ReadLocker
{
public:
  explicit ReadLocker(pthread_rwlock_t &rwlock) : succ_(false), rwlock_(NULL)
  {
    int pret = pthread_rwlock_rdlock(&rwlock);
    if (0 != pret) {
      HASH_WRITE_LOG_RET(HASH_WARNING, OB_ERR_SYS, "rdlock rwlock fail errno=%u", pret);
    } else {
      //HASH_WRITE_LOG(HASH_DEBUG, "rdlock rwlock succ rwlock=%p", &rwlock);
      rwlock_ = &rwlock;
      succ_ = true;
    }
  }
  ~ReadLocker()
  {
    if (NULL != rwlock_) {
      pthread_rwlock_unlock(rwlock_);
      //HASH_WRITE_LOG(HASH_DEBUG, "unlock rwlock succ rwlock=%p", rwlock_);
    }
  }
  bool lock_succ() const
  {
    return succ_;
  }
private:
  ReadLocker() {}
private:
  bool succ_;
  pthread_rwlock_t *rwlock_;
};

class WriteLocker
{
public:
  explicit WriteLocker(pthread_rwlock_t &rwlock) : succ_(false), rwlock_(NULL)
  {
    int pret = pthread_rwlock_wrlock(&rwlock);
    if (0 != pret) {
      HASH_WRITE_LOG_RET(HASH_WARNING, OB_ERR_SYS, "wrlock wrlock fail errno=%u", pret);
    } else {
      //HASH_WRITE_LOG(HASH_DEBUG, "wrlock rwlock succ rwlock=%p", &rwlock);
      rwlock_ = &rwlock;
      succ_ = true;
    }
  }
  ~WriteLocker()
  {
    if (NULL != rwlock_) {
      pthread_rwlock_unlock(rwlock_);
      //HASH_WRITE_LOG(HASH_DEBUG, "unlock rwlock succ rwlock=%p", rwlock_);
    }
  }
  bool lock_succ() const
  {
    return succ_;
  }
private:
  WriteLocker() {}
private:
  bool succ_;
  pthread_rwlock_t *rwlock_;
};

class RWLockIniter
{
public:
  explicit RWLockIniter(pthread_rwlock_t &rwlock) : succ_(false)
  {
    if (0 != pthread_rwlock_init(&rwlock, NULL)) {
      HASH_WRITE_LOG_RET(HASH_WARNING, OB_ERR_SYS, "init rwlock fail errno=%u rwlock=%p", errno, (void*)&rwlock);
    } else {
      succ_ = true;
    }
  }
  bool lock_succ() const
  {
    return succ_;
  }
private:
  RWLockIniter();
private:
  bool succ_;
};
#endif // !defined(_WIN32)

class LatchReadLocker
{
public:
  explicit LatchReadLocker(common::ObLatch &rwlock) : succ_(false), rwlock_(NULL)
  {
    int ret = common::OB_SUCCESS;
    if (common::OB_SUCCESS != (ret = rwlock.rdlock(ObLatchIds::HASH_MAP_LOCK))) {
      HASH_WRITE_LOG(HASH_WARNING, "rdlock rwlock fail errno=%u", ret);
    } else {
      rwlock_ = &rwlock;
      succ_ = true;
    }
  }
  ~LatchReadLocker()
  {
    if (NULL != rwlock_) {
      rwlock_->unlock();
    }
  }
  bool lock_succ() const
  {
    return succ_;
  }
private:
  LatchReadLocker() {}
private:
  bool succ_;
  common::ObLatch *rwlock_;
};

class LatchWriteLocker
{
public:
  explicit LatchWriteLocker(common::ObLatch &rwlock) : succ_(false), rwlock_(NULL)
  {
    int ret = common::OB_SUCCESS;
    if (OB_SUCCESS != (ret = rwlock.wrlock(ObLatchIds::HASH_MAP_LOCK))) {
      HASH_WRITE_LOG(HASH_WARNING, "wrlock wrlock fail errno=%u", ret);
    } else {
      rwlock_ = &rwlock;
      succ_ = true;
    }
  }
  ~LatchWriteLocker()
  {
    if (NULL != rwlock_) {
      rwlock_->unlock();
    }
  }
  bool lock_succ() const
  {
    return succ_;
  }
private:
  LatchWriteLocker() {}
private:
  bool succ_;
  common::ObLatch *rwlock_;
};


///


class SpinReadLocker
{
public:
  explicit SpinReadLocker(SpinRWLock &rwlock) : succ_(false), rwlock_(NULL)
  {
    if (0 != rwlock.rdlock()) {
      HASH_WRITE_LOG_RET(HASH_WARNING, OB_ERR_SYS, "rdlock rwlock fail errno=%u", errno);
    } else {
      rwlock_ = &rwlock;
      succ_ = true;
    }
  }
  ~SpinReadLocker()
  {
    if (NULL != rwlock_) {
      rwlock_->unlock();
    }
  }
  bool lock_succ() const
  {
    return succ_;
  }
private:
  SpinReadLocker() {}
private:
  bool succ_;
  SpinRWLock *rwlock_;
};

class SpinWriteLocker
{
public:
  explicit SpinWriteLocker(SpinRWLock &rwlock) : succ_(false), rwlock_(NULL)
  {
    if (0 != rwlock.wrlock()) {
      HASH_WRITE_LOG_RET(HASH_WARNING, OB_ERR_SYS, "wrlock wrlock fail errno=%u", errno);
    } else {
      rwlock_ = &rwlock;
      succ_ = true;
    }
  }
  ~SpinWriteLocker()
  {
    if (NULL != rwlock_) {
      rwlock_->unlock();
    }
  }
  bool lock_succ() const
  {
    return succ_;
  }
private:
  SpinWriteLocker() {}
private:
  bool succ_;
  SpinRWLock *rwlock_;
};

class SpinIniter
{
public:
  explicit SpinIniter(ob_pthread_spinlock_t &spin) : succ_(false)
  {
    if (0 != ob_pthread_spin_init(&spin, PTHREAD_PROCESS_PRIVATE)) {
      HASH_WRITE_LOG_RET(HASH_WARNING, OB_ERR_SYS, "init mutex fail errno=%u spin=%p", errno, (void*)&spin);
    } else {
      succ_ = true;
    }
  }
  bool lock_succ() const
  {
    return succ_;
  }
private:
  SpinIniter();
private:
  bool succ_;
};

#ifdef _WIN32
class MutexIniter
{
public:
  explicit MutexIniter(std::mutex &mutex) : succ_(true)
  {
    (void)mutex;
    // std::mutex is ready after construction; nothing to initialize.
  }
  bool lock_succ() const
  {
    return succ_;
  }
private:
  MutexIniter();
private:
  bool succ_;
};
#else
class MutexIniter
{
public:
  explicit MutexIniter(pthread_mutex_t &mutex) : succ_(false)
  {
    if (0 != pthread_mutex_init(&mutex, NULL)) {
      HASH_WRITE_LOG_RET(HASH_WARNING, OB_ERR_SYS, "init mutex fail errno=%u mutex=%p", errno, (void*)&mutex);
    } else {
      succ_ = true;
    }
  }
  bool lock_succ() const
  {
    return succ_;
  }
private:
  MutexIniter();
private:
  bool succ_;
};
#endif

class NLock
{
public:
  NLock() {}
  ~NLock() {}
};

class NCond
{
public:
  NCond() {}
  ~NCond() {}
};

class NullIniter
{
public:
  explicit NullIniter(NLock &nlock)
  {
    NLock *usr = NULL;
    usr = &nlock;
    UNUSED(usr);
  }
  // Template constructor to accept any lock type (e.g., ObLatch, SpinRWLock)
  // Used by LatchReadWriteDefendMode and SpinReadWriteDefendMode
  template <typename T>
  explicit NullIniter(T &lock)
  {
    UNUSED(lock);
  }
  bool lock_succ() const { return true; }
private:
  NullIniter();
};

class NullLocker
{
public:
#ifndef _WIN32
  explicit NullLocker(pthread_mutex_t &mutex)
  {
    pthread_mutex_t *usr = NULL;
    usr = &mutex;
    UNUSED(usr);
    //HASH_WRITE_LOG(HASH_DEBUG, "nulllocker lock succ mutex=%p", &mutex);
  }
#endif
  explicit NullLocker(NLock &nlock)
  {
    NLock *usr = NULL;
    usr = &nlock;
    UNUSED(usr);
    //HASH_WRITE_LOG(HASH_DEBUG, "nulllocker lock succ nlock=%p", &nlock);
  }
  ~NullLocker()
  {
    //HASH_WRITE_LOG(HASH_DEBUG, "nulllocker unlock succ");
  }
  bool lock_succ() const
  {
    return true;
  }
private:
  NullLocker() {}
};

template <class T>
class NWaiter
{
public:
  NWaiter() {}
  ~NWaiter() {}
  int operator()(NCond &cond, T &lock, struct timespec &ts)
  {
    UNUSED(cond);
    UNUSED(lock);
    UNUSED(ts);
    return 0;
  }
};

class NBroadCaster
{
public:
  NBroadCaster() {}
  ~NBroadCaster() {}
  int operator()(NCond &cond)
  {
    UNUSED(cond);
    return 0;
  }
};

struct LatchReadWriteDefendMode
{
  typedef LatchReadLocker readlocker;
  typedef LatchWriteLocker writelocker;
  typedef common::ObLatch lock_type;
  typedef NCond cond_type;
  typedef NullIniter lock_initer;
  typedef NWaiter<lock_type> cond_waiter;
  typedef NBroadCaster cond_broadcaster;
};

// On macOS and Windows, pthread_rwlock has known issues that can cause deadlocks or EINVAL.
// Use mutex-based locking as a safer alternative (sacrifices some read concurrency for stability).
#if defined(__APPLE__) || defined(_WIN32)
struct ReadWriteDefendMode
{
  typedef MutexLocker readlocker;   // Use mutex for read (safe, but no concurrent reads)
  typedef MutexLocker writelocker;  // Use mutex for write
#ifdef _WIN32
  typedef std::mutex lock_type;
#else
  typedef pthread_mutex_t lock_type;
#endif
  typedef NCond cond_type;
  typedef MutexIniter lock_initer;
  typedef NWaiter<lock_type> cond_waiter;
  typedef NBroadCaster cond_broadcaster;
};
#else
struct ReadWriteDefendMode
{
  typedef ReadLocker readlocker;
  typedef WriteLocker writelocker;
  typedef pthread_rwlock_t lock_type;
  typedef NCond cond_type;
  typedef RWLockIniter lock_initer;
  typedef NWaiter<lock_type> cond_waiter;
  typedef NBroadCaster cond_broadcaster;
};
#endif
struct SpinReadWriteDefendMode
{
  typedef SpinReadLocker readlocker;
  typedef SpinWriteLocker writelocker;
  typedef SpinRWLock lock_type;
  typedef NCond cond_type;
  typedef NullIniter lock_initer;
  typedef NWaiter<lock_type> cond_waiter;
  typedef NBroadCaster cond_broadcaster;
};
#ifdef _WIN32
struct SpinMutexDefendMode
{
  typedef NullLocker readlocker;
  typedef SpinLocker writelocker;
  typedef ob_pthread_spinlock_t lock_type;
  typedef NCond cond_type;
  typedef SpinIniter lock_initer;
  typedef NWaiter<lock_type> cond_waiter;
  typedef NBroadCaster cond_broadcaster;
};
#else
struct SpinMutexDefendMode
{
  typedef NullLocker readlocker;
  typedef SpinLocker writelocker;
  typedef pthread_spinlock_t lock_type;
  typedef NCond cond_type;
  typedef SpinIniter lock_initer;
  typedef NWaiter<lock_type> cond_waiter;
  typedef NBroadCaster cond_broadcaster;
};
#endif
#ifdef _WIN32
struct MultiWriteDefendMode
{
  typedef MutexLocker readlocker;
  typedef MutexLocker writelocker;
  typedef std::mutex lock_type;
  typedef std::condition_variable cond_type;
  typedef MutexIniter lock_initer;
  typedef MutexWaiter cond_waiter;
  typedef MutexBroadCaster cond_broadcaster;
};
#else
struct MultiWriteDefendMode
{
  typedef MutexLocker readlocker;
  typedef MutexLocker writelocker;
  typedef pthread_mutex_t lock_type;
  typedef pthread_cond_t cond_type;
  typedef MutexIniter lock_initer;
  typedef MutexWaiter cond_waiter;
  typedef MutexBroadCaster cond_broadcaster;
};
#endif
struct NoPthreadDefendMode
{
  typedef NullLocker readlocker;
  typedef NullLocker writelocker;
  typedef NLock lock_type;
  typedef NCond cond_type;
  typedef NullIniter lock_initer;
  typedef NWaiter<lock_type> cond_waiter;
  typedef NBroadCaster cond_broadcaster;
};

////////////////////////////////////////////////////////////////////////////////////////////////////

inline int64_t tv_to_microseconds(const timeval &tp)
{
  return (((int64_t) tp.tv_sec) * 1000000 + (int64_t) tp.tv_usec);
}

inline int64_t get_cur_microseconds_time()
{
  struct timeval tp;
  (void)gettimeofday(&tp, NULL);
  return tv_to_microseconds(tp);
}

inline timespec microseconds_to_ts(const int64_t microseconds)
{
  struct timespec ts;
  ts.tv_sec = microseconds / 1000000;
  ts.tv_nsec = (microseconds % 1000000) * 1000;
  return ts;
}

////////////////////////////////////////////////////////////////////////////////////////////////////

enum { PRIME_NUM = 28 };
extern const int64_t PRIME_LIST[];

inline int64_t cal_next_prime(const int64_t n)
{
  int64_t prime = n;
  if (n > 0) {
    const int64_t *first = PRIME_LIST;
    const int64_t *last = PRIME_LIST + PRIME_NUM;
    const int64_t *pos = std::lower_bound(first, last, n);
    prime = ((pos == last) ? * (last - 1) : *pos);
  }
  return prime;
}

////////////////////////////////////////////////////////////////////////////////////////////////////

template <class T>
struct pre_proc
{
  T &operator()(T &t) const
  {
    return t;
  }
};

////////////////////////////////////////////////////////////////////////////////////////////////////

template <class _key>
struct equal_to
{
  bool operator()(const _key &a, const _key &b) const
  {
    return (a == b);
  }
};

template <class _key>
struct equal_to <_key *>
{
  bool operator()(_key *a, _key *b) const
  {
    return (*a == *b);
  }
};

template <class _key>
struct equal_to <const _key *>
{
  bool operator()(const _key *a, const _key *b) const
  {
    return (*a == *b);
  }
};




////////////////////////////////////////////////////////////////////////////////////////////////////

template <class _key>
struct hash_func
{
  int operator()(const _key &key, uint64_t &res) const
  {
    return key.hash(res);
  }
};
template <class _key>
struct hash_func <_key *>
{
  int operator()(_key *key, uint64_t &res) const
  {
    return key->hash(res);
  }
};
template <class _key>
struct hash_func <const _key *>
{
  int operator()(const _key *key, uint64_t &res) const
  {
    return key->hash(res);
  }
};
template <>
struct hash_func <ObString>
{
  int operator()(const ObString &key, uint64_t &res) const
  {
    res = murmurhash(key.ptr(), key.length(), 0);
    return OB_SUCCESS;
  }
};
template <>
struct hash_func <const char *>
{
  int operator()(const char *key, uint64_t &res) const
  {
    res = murmurhash(key, static_cast<int32_t>(strlen(key)), 0);
    return OB_SUCCESS;
  }
};
template <>
struct hash_func <char *>
{
  int operator()(const char *key, uint64_t &res) const
  {
    res = murmurhash(key, static_cast<int32_t>(strlen(key)), 0);
    return OB_SUCCESS;
  }
};
template <>
struct hash_func <std::pair<int, uint32_t> >
{
  int operator()(std::pair<int, uint32_t> key, uint64_t &res) const
  {
    res = key.first + key.second;
    return OB_SUCCESS;
  }
};
template<>
struct hash_func <std::pair<uint64_t, uint64_t> >
{
  int operator()(std::pair<uint64_t, uint64_t> key, uint64_t &res) const
  {
    res = (uint64_t)(int64_t)(key.first + key.second);
    return OB_SUCCESS;
  }
};




#define _HASH_FUNC_SPEC(type) \
  template <> \
  struct hash_func <type> \
  { \
    int operator() (const type &key, uint64_t &res) const \
    { \
      res = (uint64_t)(int64_t)key; \
      return OB_SUCCESS; \
    } \
  };
_HASH_FUNC_SPEC(int8_t);
_HASH_FUNC_SPEC(uint8_t);
_HASH_FUNC_SPEC(int16_t);
_HASH_FUNC_SPEC(uint16_t);
_HASH_FUNC_SPEC(int32_t);
_HASH_FUNC_SPEC(uint32_t);
_HASH_FUNC_SPEC(int64_t);
_HASH_FUNC_SPEC(uint64_t);
#if defined(__APPLE__) || (defined(__EMSCRIPTEN__) && __SIZEOF_LONG__ == 4)
// These ABIs use long for pointer-sized integers, distinct from int32_t/int64_t.
_HASH_FUNC_SPEC(unsigned long);
_HASH_FUNC_SPEC(long);
#endif

////////////////////////////////////////////////////////////////////////////////////////////////////

struct HashNullObj
{
};

template <class _key_type, class _value_type>
struct HashMapPair
{
  typedef _key_type first_type;
  typedef _value_type second_type;
  first_type first;
  second_type second;
  HashMapPair() : first(), second() {}
  //HashMapPair(const first_type &a, const second_type &b) : first(a), second(b) {}

  int init(const first_type &a, const second_type &b)
  {
    int ret = OB_SUCCESS;
    if (OB_UNLIKELY(OB_SUCCESS != (ret = copy_assign(first, a)))) {
    } else if (OB_UNLIKELY(OB_SUCCESS != (ret = copy_assign(second, b)))) {
    }
    return ret;
  }

  int assign(const HashMapPair &other)
  {
    int ret = OB_SUCCESS;
    if (OB_UNLIKELY(OB_SUCCESS != (ret = copy_assign(first, other.first)))) {
    } else if (OB_UNLIKELY(OB_SUCCESS != (ret = copy_assign(second, other.second)))) {
    }
    return ret;
  }

  int overwrite(const HashMapPair &pair)
  {
    int ret = OB_SUCCESS;
    if (OB_UNLIKELY(OB_SUCCESS != (ret = copy_assign(second, pair.second)))) {
    }
    return ret;
  }
  TO_STRING_KV(K(first), K(second));

private:
  DISALLOW_COPY_AND_ASSIGN(HashMapPair);
};

struct NormalPairTag
{
};
struct HashMapPairTag
{
};

template <class T, class K = T>
struct PairTraits
{
  typedef NormalPairTag PairTag;
};
template <class T, class K>
struct PairTraits <HashMapPair<T, K> >
{
  typedef HashMapPairTag PairTag;
};

template <class Pair>
int copy(Pair &dest, const Pair &src, NormalPairTag)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(OB_SUCCESS != (ret = copy_assign(dest, src)))) {
  }
  return ret;
}
template <class Pair>
int copy(Pair &dest, const Pair &src)
{
  return do_copy(dest, src, typename PairTraits<Pair>::PairTag());
}
template <class Pair>
int do_copy(Pair &dest, const Pair &src, NormalPairTag)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(OB_SUCCESS != (ret = copy_assign(dest, src)))) {
  }
  return ret;
}
template <class Pair>
int do_copy(Pair &dest, const Pair &src, HashMapPairTag)
{
  return dest.overwrite(src);
}

template <class _pair_type>
struct pair_first
{
  typedef typename _pair_type::first_type type;
  const type &operator()(const _pair_type &pair) const
  {
    return pair.first;
  }
};

template <class _pair_type>
struct pair_second
{
  typedef typename _pair_type::second_type type;
  const type &operator()(const _pair_type &pair) const
  {
    return pair.second;
  }
};

////////////////////////////////////////////////////////////////////////////////////////////////////

struct BigArrayTag
{
};
struct NormalPointerTag
{
};

struct DefaultBigArrayAllocator
{
  void *alloc(const int64_t sz)
  {
    void *p = NULL;
    if (sz > 0) {
      p = ob_malloc(sz, ObModIds::OB_HASH_BUCKET);
    }
    return p;
  }
  void free(void *p)
  {
    if (NULL != p) {
      ob_free(p);
      p = NULL;
    }
  }
};
template <class T, class Allocer = DefaultBigArrayAllocator>
class BigArrayTemp
{
  class Block
  {
  public:
    Block() : array_(NULL), allocer_(NULL), item_count_(0) {}
    ~Block() { destroy(); }
  public:
    int create(const int64_t array_size, Allocer *allocer)
    {
      int ret = 0;
      if (NULL != array_) {
        ret = -1;
      } else if (0 == array_size || NULL == allocer) {
        ret = -1;
      } else if (NULL == (array_ = (T *)allocer->alloc(array_size * sizeof(T)))) {
        HASH_WRITE_LOG(HASH_WARNING, "alloc fail size=%" PRId64 " array_size=%" PRId64 "", array_size * sizeof(T),
                       array_size);
        ret = -1;
      } else {
        for (int64_t i = 0; i < array_size; ++i) {
          new (&array_[i]) T();
        }
        allocer_ = allocer;
        item_count_ = array_size;
      }
      return ret;
    }
    void destroy()
    {
      if (NULL != allocer_ && NULL != array_) {
        if (!std::is_trivially_destructible<T>::value) {
          for (int64_t i = 0; i < item_count_; ++i) {
            array_[i].~T();
          }
        }
        allocer_->free(array_);
      }
      array_ = NULL;
      allocer_ = NULL;
      item_count_ = 0;
    }
  public:
    T &operator[](const int64_t pos)
    {
      T &ret = array_[pos];
      return ret;
    }
    const T &operator[](const int64_t pos) const
    {
      T &ret = array_[pos];
      return ret;
    }
  private:
    T *array_;
    Allocer *allocer_;
    int64_t item_count_;
  };
public:
  typedef BigArrayTag ArrayTag;
  typedef BigArrayTemp<T, Allocer> array_type;
public:
  BigArrayTemp() : blocks_(NULL), array_size_(0), blocks_num_(0) {}
  ~BigArrayTemp() { destroy(); }
public:
  bool inited() const
  {
    return (NULL != blocks_);
  }
  int create(const int64_t total_size, const int64_t array_size = INT32_MAX)
  {
    int ret = 0;
    if (0 >= total_size || 0 >= array_size) {
      ret = -1;
    } else if (!is_2exp(array_size)) {
      HASH_WRITE_LOG(HASH_WARNING, "array_size=%" PRId64 " invalid,  must be 2exp", array_size);
      ret = -1;
    } else {
      if (INT32_MAX == array_size) {
        blocks_num_ = 1;
        array_size_ = total_size;
      } else {
        blocks_num_ = common::upper_align(total_size, array_size) / array_size;
        array_size_ = array_size;
      }
      if (NULL == (blocks_ = (Block *)allocer_.alloc(blocks_num_ * sizeof(Block)))) {
        HASH_WRITE_LOG(HASH_WARNING, "alloc blocks fail blocks_num=%" PRId64 " array_size=%" PRId64 "", blocks_num_,
                       array_size_);
        ret = -1;
      } else {
        for (int64_t i = 0; i < blocks_num_; ++i) {
          new (&blocks_[i]) Block();
        }
        for (int64_t i = 0; i < blocks_num_; i++) {
          if (0 != blocks_[i].create(array_size_, &allocer_)) {
            ret = -1;
            break;
          }
        }
      }
    }
    if (0 != ret) {
      destroy();
    }
    return ret;
  }
  void destroy()
  {
    if (NULL != blocks_) {
      for (int64_t i = 0; i < blocks_num_; i++) {
        blocks_[i].~Block();
      }
      allocer_.free(blocks_);
    }
    blocks_ = NULL;
    array_size_ = 0;
    blocks_num_ = 0;
  }
  T &operator[](const int64_t pos)
  {
    int64_t block_pos = pos / array_size_;
    //int64_t array_pos = pos % array_size_;
    int64_t array_pos = mod_2exp(pos, array_size_);
    return blocks_[block_pos][array_pos];
  }
  const T &operator[](const int64_t pos) const
  {
    int64_t block_pos = pos / array_size_;
    //int64_t array_pos = pos % array_size_;
    int64_t array_pos = mod_2exp(pos, array_size_);
    return blocks_[block_pos][array_pos];
  }
public:
  static bool is_2exp(const int64_t n)
  {
    return !(n & (n - 1));
  }
  static int64_t mod_2exp(const int64_t input, const int64_t align)
  {
    return input & (align - 1);
  }
private:
  Block *blocks_;
  Allocer allocer_;
  int64_t array_size_;
  int64_t blocks_num_;
};

template <class T>
class BigArray : public BigArrayTemp<T, DefaultBigArrayAllocator>
{
};

template <class T>
struct NormalPointer
{
  typedef T *array_type;
};

template <class Array>
struct ArrayTraits
{
  typedef typename Array::ArrayTag ArrayTag;
};
template <class Array>
struct ArrayTraits<Array *>
{
  typedef NormalPointerTag ArrayTag;
};
template <class Array>
struct ArrayTraits<const Array *>
{
  typedef NormalPointerTag ArrayTag;
};

template <class Array>
void construct(Array &array)
{
  do_construct(array, typename ArrayTraits<Array>::ArrayTag());
}

template <class Array>
void do_construct(Array &array, BigArrayTag)
{
  UNUSED(array);
}

template <class Array>
void do_construct(Array &array, NormalPointerTag)
{
  array = NULL;
}

template <class Array, class BucketAllocator>
int create(Array &array, const int64_t total_size, const int64_t array_size, const int64_t item_size,
           BucketAllocator &alloc)
{
  return do_create(array, total_size, array_size, item_size, typename ArrayTraits<Array>::ArrayTag(),
                   alloc);
}

template <class Array, class BucketAllocator>
int do_create(Array &array, const int64_t total_size, const int64_t array_size, const int64_t item_size, BigArrayTag,
              BucketAllocator &alloc)
{
  UNUSED(item_size);
  UNUSED(alloc);
  return array.create(total_size, array_size);
}

template <class Array, class BucketAllocator>
int do_create(Array &array, const int64_t total_size, const int64_t array_size, const int64_t item_size,
              NormalPointerTag, BucketAllocator &alloc)
{
  UNUSED(array_size);
  int ret = 0;
  if (OB_UNLIKELY(total_size <= 0 || item_size <= 0)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (NULL == (array = (Array)alloc.alloc(total_size * item_size))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    _OB_LOG(WARN, "alloc memory failed,size:%" PRId64 "", total_size * item_size);
  } else {
    typedef typename std::remove_pointer<Array>::type ItemType;
    for (int64_t i = 0; i < total_size; ++i) {
      new (&array[i]) ItemType();
    }
  }
  return ret;
}

template <class Array>
bool inited(const Array &array)
{
  return do_inited(array, typename ArrayTraits<Array>::ArrayTag());
}

template <class Array>
bool do_inited(const Array &array, BigArrayTag)
{
  return array.inited();
}

template <class Array>
bool do_inited(const Array &array, NormalPointerTag)
{
  return (NULL != array);
}

template <class Array, class BucketAllocator>
void destroy(Array &array, BucketAllocator &alloc, const int64_t item_count)
{
  do_destroy(array, typename ArrayTraits<Array>::ArrayTag(), alloc, item_count);
}

template <class Array, class BucketAllocator>
void do_destroy(Array &array, BigArrayTag, BucketAllocator &, const int64_t item_count)
{
  UNUSED(item_count);
  array.destroy();
}

template <class Array, class BucketAllocator>
void do_destroy(Array &array, NormalPointerTag, BucketAllocator &alloc, const int64_t item_count)
{
  if (NULL != array) {
    typedef typename std::remove_pointer<Array>::type ItemType;
    if (!std::is_trivially_destructible<ItemType>::value) {
      for (int64_t i = 0; i < item_count; ++i) {
        array[i].~ItemType();
      }
    }
    alloc.free(array);
    array = NULL;
  }
}

////////////////////////////////////////////////////////////////////////////////////////////////////

struct DefaultSimpleAllocerAllocator
{
public:
  explicit DefaultSimpleAllocerAllocator(const lib::ObLabel &label = ObModIds::OB_HASH_NODE)
  {
    
    attr_.label_ = label;
  }
  void *alloc(const int64_t sz)
  {
    void *p = NULL;
    if (sz > 0) {
      p = ob_malloc(sz, attr_);
    }
    return p;
  }
  void free(void *p)
  {
    if (NULL != p) {
      ob_free(p);
      p = NULL;
    }
  }
  void set_attr(const ObMemAttr &attr) { attr_ = attr; }
  void set_label(const lib::ObLabel &label) { attr_.label_ = label; }
private:
  ObMemAttr attr_;
};

template <class T, int64_t NODE_NUM>
struct SimpleAllocerBlock;

template <class T, int64_t NODE_NUM>
struct SimpleAllocerNode
{
  typedef SimpleAllocerNode<T, NODE_NUM> Node;
  typedef SimpleAllocerBlock<T, NODE_NUM> Block;

  T data;
  uint32_t magic1;
  Node *next;
  Block *block;
  uint32_t magic2;
};

template <class T, int64_t NODE_NUM>
struct SimpleAllocerBlock
{
  typedef SimpleAllocerNode<T, NODE_NUM> Node;
  typedef SimpleAllocerBlock<T, NODE_NUM> Block;

  int32_t ref_cnt;
  int32_t cur_pos;
  Node nodes[NODE_NUM];
  Node *node_free_list;
  Block *prev;
  Block *next;
};

template <class T, const int NODE_PAGE_SIZE=common::OB_MALLOC_NORMAL_BLOCK_SIZE>
struct NodeNumTraits
{
  /*
     24 :  sizeof(SimpleAllocerBlock 's members except nodes)
     32 :  sizeof(SimpleAllocerNode's members except data)
     128:  for robust
  */
  static const int32_t NODE_NUM = ((NODE_PAGE_SIZE - 24 - 128) < (32 + sizeof(T))) ? 1 : ((NODE_PAGE_SIZE -
                                   24 - 128) /
                                  (32 + sizeof(T)));
};
/*
block_free_list_:
  Block C: node1->node2->node3...
    ^
    |
  Block B: node1->node2->node3...
    ^
    |
  Block A: node1->node2->node3...

alloc:
  1. fetch from block_free_list_
  2. fetch from block_remainder_
  3. alloc new block

free:
  check reference of block, zero-block will be destroy, block has 4 status:
  1. in the block_free_list_
  2. is the block_remainder_
  3. in the block_remainder_ && is the block_remainder_
  4. neither
*/
template <class T,
          int32_t NODE_NUM = NodeNumTraits<T>::NODE_NUM,
          class DefendMode = SpinMutexDefendMode,
          class Allocer = DefaultSimpleAllocerAllocator>
class SimpleAllocer
{
  typedef SimpleAllocerNode<T, NODE_NUM> Node;
  typedef SimpleAllocerBlock<T, NODE_NUM> Block;
  const static uint32_t NODE_MAGIC1 = 0x89abcdef;
  const static uint32_t NODE_MAGIC2 = 0x12345678;
  typedef typename DefendMode::writelocker mutexlocker;
  typedef typename DefendMode::lock_type lock_type;
  typedef typename DefendMode::lock_initer lock_initer;
public:
  SimpleAllocer() : leak_check_(true), block_remainder_(NULL), block_free_list_(NULL)
                  , blocks_(NULL), nblocks_(0), nblocks_limit_(0)
  {}
  ~SimpleAllocer()
  {
    Block *cur = blocks_;
    while (cur) {
      Block *next = cur->next;
      allocer_.free(cur);
      cur = next;
    }
    blocks_ = NULL;
    nblocks_ = 0;
    nblocks_limit_ = 0;
    if (leak_check_) {
      if (NULL != block_remainder_ ||
          NULL != block_free_list_) {
        HASH_WRITE_LOG_RET(HASH_FATAL, OB_ERR_UNEXPECTED, "SimpleAllocer memory leak");
      }
    }
  }
  void set_leak_check(const bool check) { leak_check_ = check; }
  void set_attr(const ObMemAttr &attr) { allocer_.set_attr(attr); }
  void set_label(const lib::ObLabel &label) { allocer_.set_label(label); }
  int reserve(int64_t node_num)
  {
    int ret = OB_SUCCESS;
    if (!lock_.is_initialized()) {
      HASH_WRITE_LOG_RET(HASH_WARNING, OB_NOT_INIT, "allocator lock is not initialized");
      return OB_NOT_INIT;
    }
    mutexlocker locker(lock_.get());
    int needed = node_num / NODE_NUM;
    while (nblocks_ > needed) {
      Block *next  = blocks_->next;
      allocer_.free(blocks_);
      blocks_ = next;
      nblocks_--;
    }
    while (OB_SUCC(ret) && nblocks_ < needed) {
      Block *block = NULL;
      if (NULL == (block = (Block *)allocer_.alloc(sizeof(Block)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
        HASH_WRITE_LOG_RET(HASH_WARNING, OB_ERR_UNEXPECTED, "new block fail");
      } else {
        block->next = blocks_;
        blocks_ = block;
        nblocks_++;
      }
    }
    if (OB_SUCC(ret)) nblocks_limit_ = needed;
    return ret;
  }
  template <class ... TYPES>
  T *alloc(TYPES&... args)
  {
    T *ret = NULL;
    if (!lock_.is_initialized()) {
      HASH_WRITE_LOG_RET(HASH_WARNING, OB_NOT_INIT, "allocator lock is not initialized");
      return NULL;
    }
    mutexlocker locker(lock_.get());
    if (NULL != block_free_list_) {
      Block *block = block_free_list_;
      Node *node = block->node_free_list;
      if (NODE_MAGIC1 != node->magic1 || NODE_MAGIC2 != node->magic2 || NULL == node->block) {
        HASH_WRITE_LOG_RET(HASH_FATAL, OB_ERR_UNEXPECTED, "magic broken magic1=%x magic2=%x", node->magic1, node->magic2);
      } else {
        block->node_free_list = node->next;
        if (block->node_free_list == NULL) {
          take_off_from_fl(block);
        }
        node->block->ref_cnt++;
        ret = &(node->data);
      }
    } else {
      Block *block = block_remainder_;
      if (NULL == block || block->cur_pos >= (int32_t)NODE_NUM) {
        if (NULL == (block = alloc_block())) {
          HASH_WRITE_LOG_RET(HASH_WARNING, OB_ERR_UNEXPECTED, "new block fail");
        } else {
          block->ref_cnt = 0;
          block->cur_pos = 0;
          block->prev = block->next = NULL;
          block->node_free_list = NULL;
          block_remainder_ = block;
        }
      }
      if (NULL != block) {
        Node *node = &block->nodes[block->cur_pos];
        block->cur_pos++;
        block->ref_cnt++;
        node->magic1 = NODE_MAGIC1;
        node->next = NULL;
        node->block = block;
        node->magic2 = NODE_MAGIC2;
        ret = &(node->data);
      }
    }
    if (NULL != ret) {
      new(ret) T(args...);
    }
    return ret;
  }
  void free(T *data)
  {
    if (!lock_.is_initialized()) {
      HASH_WRITE_LOG_RET(HASH_WARNING, OB_NOT_INIT, "allocator lock is not initialized");
      return;
    }
    mutexlocker locker(lock_.get());
    if (NULL == data) {
      HASH_WRITE_LOG_RET(HASH_WARNING, OB_INVALID_ARGUMENT, "invalid param null pointer");
    } else {
      Node *node = (Node *)data;
      if (NODE_MAGIC1 != node->magic1 || NODE_MAGIC2 != node->magic2) {
        HASH_WRITE_LOG_RET(HASH_FATAL, OB_ERR_UNEXPECTED, "magic broken magic1=%x magic2=%x", node->magic1, node->magic2);
      } else {
        data->~T();
        Block *block = node->block;
        block->ref_cnt--;
        if (0 == block->ref_cnt) {
          if (block == block_remainder_) {
            block_remainder_ = NULL;
          }
          // non-NULL means this block is in the freelist
          if (block->next != NULL) {
            take_off_from_fl(block);
          }
          free_block(block);
        } else {
          node->next = block->node_free_list;
          block->node_free_list = node;
          // NULL means this block isn't in the freelist
          if (block->next == NULL) {
            add_to_fl(block);
          }
        }
      }
    }
  }
  void add_to_fl(Block *block)
  {
    if (block_free_list_ == NULL) {
      block->prev = block->next = block;
      block_free_list_ = block;
    } else {
      block->prev = block_free_list_->prev;
      block->next = block_free_list_;
      block_free_list_->prev->next = block;
      block_free_list_->prev = block;
      block_free_list_ = block;
    }
  }
  void take_off_from_fl(Block *block)
  {
    if (block == block->next) {
      abort_unless(block == block_free_list_);
      block->prev = block->next = NULL;
      block_free_list_ = NULL;
    } else {
      block->prev->next = block->next;
      block->next->prev = block->prev;
      block_free_list_ = block->next;
      block->prev = block->next = NULL;
    }
  }
  int get_nblocks() const { return nblocks_; }
private:
  Block *alloc_block()
  {
    Block *block = NULL;
    if (nblocks_ > 0) {
      block = blocks_;
      blocks_ = blocks_->next;
      nblocks_--;
    } else {
      block = (Block *)allocer_.alloc(sizeof(Block));
    }
    return block;
  }
  void free_block(Block *block)
  {
    if (nblocks_ < nblocks_limit_) {
      block->next = blocks_;
      blocks_ = block;
      nblocks_++;
    } else {
      allocer_.free(block);
    }
  }
private:
  bool leak_check_;
  Block *block_remainder_;
  Block *block_free_list_;
  Block *blocks_;
  int64_t nblocks_;
  int64_t nblocks_limit_;
  HashSync<lock_type, lock_initer> lock_;
  Allocer allocer_;
};
}
}
}

#endif //OCEANBASE_COMMON_HASH_HASHUTILS_H_
