#include "lib/lock/mutex.h"
#include "lib/oblog/ob_log.h"
#include "lib/ob_abort.h"
using namespace oceanbase::common;
namespace obutil
{
#ifdef _WIN32

ObUtilMutex::ObUtilMutex()
{
}

ObUtilMutex::~ObUtilMutex()
{
}

bool ObUtilMutex::trylock() const
{
  return _mutex.try_lock();
}

void ObUtilMutex::lock() const
{
  _mutex.lock();
}

void ObUtilMutex::lock(LockState&) const
{
}

void ObUtilMutex::unlock() const
{
  _mutex.unlock();
}

void ObUtilMutex::unlock(LockState& state) const
{
  state.mutex = &_mutex;
}

bool ObUtilMutex::will_unlock() const
{
  return true;
}

#else

ObUtilMutex::ObUtilMutex()
{
  const int rt = pthread_mutex_init(&_mutex, NULL);
#if defined(_NO_EXCEPTION)
  if ( rt != 0 ) {
    _OB_LOG_RET(ERROR,OB_ERR_SYS, "%s. rt:%d", "ThreadSyscallException", rt);
  }
  assert( rt == 0 );
#else
  if ( rt != 0 ) {
    throw ThreadSyscallException(__FILE__, __LINE__, rt);
  }
#endif
}

ObUtilMutex::~ObUtilMutex()
{
  const int rt = pthread_mutex_destroy(&_mutex);
#ifndef __APPLE__
  if ( rt != 0 ) {
    _OB_LOG_RET(ERROR,OB_ERR_SYS, "%s. rt: %d", "ThreadSyscallException", rt);
  }
  assert(rt == 0);
#endif
}

bool ObUtilMutex::trylock() const
{
  const int rt = pthread_mutex_trylock(&_mutex);
#ifdef _NO_EXCEPTION
  if ( rt != 0 && rt !=EBUSY ) {
    if ( rt == EDEADLK ) {
      _OB_LOG_RET(ERROR,OB_ERR_SYS, "%s. rt: %d", "ThreadLockedException ", rt);
    } else {
      _OB_LOG_RET(ERROR,OB_ERR_SYS, "%s. rt: %d", "ThreadSyscallException", rt);
    }
    return false;
  }
#else
  if(rt != 0 && rt != EBUSY) {
    if(rt == EDEADLK) {
      throw ThreadLockedException(__FILE__, __LINE__);
    } else {
      throw ThreadSyscallException(__FILE__, __LINE__, rt);
    }
  }
#endif
  return (rt == 0);
}

void ObUtilMutex::lock() const
{
  const int rt = pthread_mutex_lock(&_mutex);
#ifdef _NO_EXCEPTION
  assert( rt == 0 );
  if ( rt != 0 ) {
    if ( rt == EDEADLK ) {
      _OB_LOG_RET(ERROR,OB_ERR_SYS, "%s. rt: %d", "ThreadLockedException ", rt);
    } else {
      _OB_LOG_RET(ERROR,OB_ERR_SYS, "%s. rt: %d", "ThreadSyscallException", rt);
    }
  }
#else
  if( rt != 0 ) {
    if(rt == EDEADLK) {
      throw ThreadLockedException(__FILE__, __LINE__);
    } else {
      throw ThreadSyscallException(__FILE__, __LINE__, rt);
    }
  }
#endif
}

void ObUtilMutex::lock(LockState&) const
{
}

void ObUtilMutex::unlock() const
{
  const int rt = pthread_mutex_unlock(&_mutex);
#ifdef _NO_EXCEPTION
  if ( rt != 0 ) {
    _OB_LOG_RET(ERROR,OB_ERR_SYS, "%s. rt: %d","ThreadSyscallException", rt);
  }
  assert( rt == 0 );
#else
  if ( rt != 0 ) {
    throw ThreadSyscallException(__FILE__, __LINE__, rt);
  }
#endif
}

void ObUtilMutex::unlock(LockState& state) const
{
  state.mutex = &_mutex;
}

bool ObUtilMutex::will_unlock() const
{
  return true;
}
#endif
}//end namespace obutil
