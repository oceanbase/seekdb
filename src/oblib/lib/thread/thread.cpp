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

#define USING_LOG_PREFIX LIB

#include "thread.h"
#include <inttypes.h>
#ifndef _WIN32
#include <pthread.h>
#endif
#ifdef _WIN32
#include <windows.h>
#ifdef ERROR
#undef ERROR
#endif
#include <io.h>
#include <process.h>
#endif
#include "lib/utility/ob_platform_utils.h"  // Platform compatibility layer
#include "lib/rc/context.h"
#include "lib/utility/ob_hang_fatal_error.h"
#include "lib/thread_local/ob_tsi_factory.h"

using namespace oceanbase;
using namespace oceanbase::common;
using namespace oceanbase::lib;
thread_local Thread* Thread::current_thread_ = nullptr;
int64_t Thread::total_thread_count_ = 0;

Thread &Thread::current()
{
  assert(current_thread_ != nullptr);
  return *current_thread_;
}

Thread::Thread(Threads *threads, int64_t idx)
#ifdef _WIN32
    : pth_(nullptr),
#else
    : pth_(0),
#endif
      threads_(threads),
      idx_(idx),
      stop_(true),
      tid_(0),
      thread_list_node_(this),
      cpu_time_(0),
      create_ret_(OB_NOT_RUNNING)
{}

Thread::~Thread()
{
  destroy();
}

int Thread::start()
{
  int ret = OB_SUCCESS;
  const int64_t count = ATOMIC_FAA(&total_thread_count_, 1);
  if (count >= get_max_thread_num() - OB_RESERVED_THREAD_NUM) {
    ret = OB_SIZE_OVERFLOW;
    LOG_ERROR("thread count reach limit", K(ret), "current count", count);
  }
#ifdef _WIN32
  else {
    // Windows: _beginthreadex (Windows UCRT API) instead of CreateThread so
    // the new thread gets CRT per-thread state; keep the pthread_create-style
    // error-code semantics instead of std::thread's throwing constructor.
    // Threads use the stack provided by the platform's default thread
    // attributes. SMART_CALL based stack checks keep working: they query the
    // real stack bounds with GetCurrentThreadStackLimits().
    ATOMIC_STORE(&stop_, false);
    pth_ = reinterpret_cast<void *>(_beginthreadex(nullptr, 0, th_start_win, this, 0, nullptr));
    if (pth_ == nullptr) {
      LOG_ERROR("thread create failed", K(errno));
      ret = OB_ERR_SYS;
      ATOMIC_STORE(&stop_, true);
    } else {
      while (ATOMIC_LOAD(&create_ret_) == OB_NOT_RUNNING) {
        SwitchToThread();
      }
      if (OB_FAIL(create_ret_)) {
      }
    }
  }
#else
  else {
    pthread_attr_t attr;
    bool need_destroy = false;
    int pret = pthread_attr_init(&attr);
    if (pret == 0) {
      need_destroy = true;
      // Set high priority QoS for new threads (platform-independent)
      // On macOS, daemon processes get low QoS priority by default, causing scheduling delays.
      int qos_ret = ob_pthread_attr_set_qos(&attr, ObThreadQoS::USER_INITIATED);
      if (qos_ret != 0) {
        LOG_WARN("ob_pthread_attr_set_qos failed", K(qos_ret));
        // Continue even if QoS setting failed
      }
      // Threads use the stack provided by the platform's default thread attributes.
      // SMART_CALL based stack checks keep working: they query the real stack
      // bounds with pthread_getattr_np()/GetCurrentThreadStackLimits(), so they
      // now see the larger default stack.
    }
    if (pret == 0) {
      ATOMIC_STORE(&stop_, false);
      pret = pthread_create(&pth_, &attr, __th_start, this);
      if (pret != 0) {
        LOG_ERROR("pthread create failed", K(pret), K(errno));
        pth_ = 0;
      } else {
        while (ATOMIC_LOAD(&create_ret_) == OB_NOT_RUNNING) {
          sched_yield();
        }
        if (OB_FAIL(create_ret_)) {
        }
      }
    }
    if (0 != pret) {
      ret = OB_ERR_SYS;
      ATOMIC_STORE(&stop_, true);
    }
    if (need_destroy) {
      pthread_attr_destroy(&attr);
    }
  }
#endif
  if (OB_FAIL(ret)) {
    ATOMIC_FAA(&total_thread_count_, -1);
    destroy();
  }
  return ret;
}

void Thread::stop()
{
  ATOMIC_STORE(&stop_, true);
}

void Thread::run()
{
  IRunWrapper *run_wrapper_ = threads_->get_effective_run_wrapper();
  if (OB_NOT_NULL(run_wrapper_)) {
    {
      ObDisableDiagnoseGuard disable_guard;
      run_wrapper_->pre_run();
    }
    threads_->run(idx_);
    {
      ObDisableDiagnoseGuard disable_guard;
      run_wrapper_->end_run();
    }
  } else {
    threads_->run(idx_);
  }
}

void Thread::wait()
{
#ifdef _WIN32
  if (pth_ != nullptr) {
    DWORD wait_ret = WaitForSingleObject(static_cast<HANDLE>(pth_), INFINITE);
    if (wait_ret != WAIT_OBJECT_0) {
      LOG_ERROR("WaitForSingleObject failed", K(wait_ret), K(errno));
      ob_abort();
    }
    CloseHandle(static_cast<HANDLE>(pth_));
    pth_ = nullptr;
  }
#else
  int ret = 0;
  if (pth_ != 0) {
    if (0 != (ret = pthread_join(pth_, nullptr))) {
      LOG_ERROR("pthread_join failed", K(ret), K(errno));
      ob_abort();
    } else {
      reset_pth();
    }
  }
#endif
}

void Thread::reset_pth()
{
#ifdef _WIN32
  pth_ = nullptr;
#else
  pth_ = 0;
#endif
}

int Thread::try_wait()
{
  int ret = OB_SUCCESS;
#ifdef _WIN32
  if (pth_ != nullptr) {
#else
  if (pth_ != 0) {
#endif
    int pret = 0;
#if defined(__APPLE__) || defined(__ANDROID__)
    if (pthread_kill(pth_, 0) == 0) {
      ret = OB_EAGAIN;
    } else {
      if (0 != (pret = pthread_join(pth_, nullptr))) {
        ret = OB_EAGAIN;
        LOG_WARN("pthread_join failed", K(pret), K(errno), K(ret), K(oceanbase::lib::Thread::tid_));
      } else {
        reset_pth();
      }
    }
#elif defined(_WIN32)
    {
      DWORD wait_ret = WaitForSingleObject(static_cast<HANDLE>(pth_), 0);
      if (wait_ret == WAIT_OBJECT_0) {
        // The thread has finished; close the handle to reap it.
        CloseHandle(static_cast<HANDLE>(pth_));
        pth_ = nullptr;
      } else {
        ret = OB_EAGAIN;
      }
    }
#elif defined(__linux__) || defined(__EMSCRIPTEN__)
    if (0 != (pret = pthread_tryjoin_np(pth_, nullptr))) {
      ret = OB_EAGAIN;
      if (EBUSY != pret) {
        LOG_WARN("pthread_tryjoin_np failed", K(pret), K(errno), K(ret), K(oceanbase::lib::Thread::tid_));
      }
    } else {
      reset_pth();
    }
#endif
  }
  return ret;
}

void Thread::destroy()
{
#ifdef _WIN32
  if (pth_ != nullptr) {
#else
  if (pth_ != 0) {
#endif
    wait();
  }
}

void* Thread::__th_start(void *arg)
{
  Thread * const th = reinterpret_cast<Thread*>(arg);
  // Set high QoS for this thread (platform-independent)
  // On macOS, threads in a daemon process inherit low QoS priority which causes scheduling delays.
  ob_set_thread_qos(ObThreadQoS::USER_INITIATED);
#ifdef __APPLE__
  // On macOS, also remove background state explicitly and signal thread start early
  // to prevent the parent thread from spin-waiting with low scheduling priority.
  setpriority(PRIO_DARWIN_THREAD, 0, 0);
  ATOMIC_STORE(&th->create_ret_, OB_SUCCESS);
#endif
  current_thread_ = th;
  th->tid_ = gettid();

  int ret = OB_SUCCESS;
  if (OB_ISNULL(th)) {
    ret = OB_INVALID_ARGUMENT;
    LOG_ERROR("invalid argument", K(th), K(ret));
  } else {
    MemoryContext *mem_context = GET_TSI0(MemoryContext);
    if (OB_ISNULL(mem_context)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      LOG_ERROR("null ptr", K(ret));
    } else if (OB_FAIL(ROOT_CONTEXT->CREATE_CONTEXT(*mem_context,
                       ContextParam().set_properties(RETURN_MALLOC_DEFAULT)
                                     .set_label("ThreadRoot")))) {
    } else {
      WITH_CONTEXT(*mem_context) {
#if !defined(__APPLE__)
        ATOMIC_STORE(&th->create_ret_, OB_SUCCESS);
#endif
        th->run();
      }
    }
    if (mem_context != nullptr && *mem_context != nullptr) {
      DESTROY_CONTEXT(*mem_context);
    }
  }
  if (OB_FAIL(ret)) {
    ATOMIC_STORE(&th->create_ret_, ret);
  }
  ATOMIC_FAA(&total_thread_count_, -1);
  return nullptr;
}

#ifdef _WIN32
unsigned __stdcall Thread::th_start_win(void *th)
{
  // Adapts the void*-returning POSIX entry to the unsigned __stdcall entry
  // required by _beginthreadex. The return value is unused; wait()/try_wait()
  // reap the thread through the handle.
  (void)__th_start(th);
  return 0;
}
#endif

#ifdef __APPLE__
#include <mach/thread_info.h>
#include <mach/mach.h>
#endif

namespace oceanbase
{
namespace lib
{
int OB_WEAK_SYMBOL get_max_thread_num()
{
  return 4096;
}
}
}
