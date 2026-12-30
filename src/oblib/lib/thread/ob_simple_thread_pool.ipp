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

#include <type_traits>
#include "lib/thread/ob_thread_name.h"
#include "lib/thread/ob_simple_thread_pool.h"
#ifdef __APPLE__
#include <unistd.h>
#elif defined(_WIN32)
#include <windows.h>
#endif

namespace oceanbase
{
namespace common
{

template <class T>
ObSimpleThreadPoolBase<T>::ObSimpleThreadPoolBase()
    : ObSimpleDynamicThreadPool(),
      is_inited_(false), stop_(false),
      run_wrapper_(nullptr),
      cur_worker_idx_(0)
{
}

template <class T>
ObSimpleThreadPoolBase<T>::~ObSimpleThreadPoolBase()
{
  if (is_inited_) {
    destroy();
  }
}

template <class T>
int ObSimpleThreadPoolBase<T>::init(
    const int64_t thread_num, const int64_t task_num_limit,
    const char *name)
{
  int ret = OB_SUCCESS;
  if (is_inited_) {
    ret = OB_INIT_TWICE;
  } else if (thread_num <= 0 || task_num_limit <= 0 || OB_ISNULL(name)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(queue_.init(task_num_limit, name))) {
  } else {
    is_inited_ = true;
    stop_ = false;
    name_ = name;
    
    if (max_thread_count() < 0) {
      ATOMIC_STORE(&max_thread_cnt_, thread_num);
    }
    if (min_thread_count() < 0) {
      ATOMIC_STORE(&min_thread_cnt_, 0);
    }
    if (OB_FAIL(ObSimpleThreadPoolDynamicMgr::get_instance().bind(this))) {
    }
  }
  if (OB_FAIL(ret)) {
    destroy();
  } else {
    COMMON_LOG(INFO, "simple thread pool init success",
               KCSTRING(name), K(thread_num), K(task_num_limit));
  }
  return ret;
}

template <class T>
void ObSimpleThreadPoolBase<T>::destroy()
{
  stop();
  wait();
  queue_.destroy();
  is_inited_ = false;
}

template <class T>
int ObSimpleThreadPoolBase<T>::push(TaskType *task)
{
  int ret = OB_SUCCESS;
  if (!is_inited_) {
    ret = OB_NOT_INIT;
  } else if (NULL == task) {
    ret = OB_INVALID_ARGUMENT;
  } else if (stop_) {
    ret = OB_IN_STOP_STATE;
  } else {
    ret = queue_.push(task);
    if (OB_SIZE_OVERFLOW == ret) {
      ret = OB_EAGAIN;
    }
    if (this->idle_count() == 0) {
      this->try_expand_one(max_thread_count());
    }
  }
  return ret;
}

template <class T>
bool ObSimpleThreadPoolBase<T>::do_add_worker()
{
  lib::ObMutexGuard g(workers_lock_);
  if (stop_) {
    return false;
  }
  Worker *w = OB_NEW(Worker, "QThWker", this, static_cast<int64_t>(cur_worker_idx_++));
  if (OB_ISNULL(w)) {
    return false;
  }
  if (run_wrapper_ != nullptr) {
    w->set_run_wrapper(run_wrapper_);
  }
  if (OB_SUCCESS != w->init()) {
    OB_DELETE(Worker, "QThWker", w);
    return false;
  }
  // Thread::start publishes creation before entering worker code, so a child
  // waiting for this lock cannot prevent start from returning.
  if (OB_SUCCESS != w->start()) {
    OB_DELETE(Worker, "QThWker", w);
    return false;
  }
  bool ok = workers_.add_last(&w->worker_node_);
  abort_unless(ok);
  return true;
}

template <class T>
int ObSimpleThreadPoolBase<T>::set_adaptive_thread(
    int64_t min_thread_num, int64_t max_thread_num)
{
  int ret = OB_SUCCESS;
  if (min_thread_num < 0 || max_thread_num <= 0
      || min_thread_num > max_thread_num) {
    ret = OB_INVALID_ARGUMENT;
    COMMON_LOG(WARN, "set_adaptive_thread failed",
               KP(this), K(min_thread_num), K(max_thread_num));
  } else {
    if (OB_FAIL(ObSimpleThreadPoolDynamicMgr::get_instance().bind(this))) {
    } else {
      ATOMIC_STORE(&min_thread_cnt_, min_thread_num);
      ATOMIC_STORE(&max_thread_cnt_, max_thread_num);
    }
    COMMON_LOG(INFO, "set adaptive thread success",
               KP(this), K(min_thread_num), K(max_thread_num));
  }
  return ret;
}

template <class T>
int ObSimpleThreadPoolBase<T>::set_thread_count(int64_t n_threads)
{
  int ret = OB_SUCCESS;
  if (n_threads <= 0) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObSimpleThreadPoolDynamicMgr::get_instance().bind(this))) {
  } else {
    commit_bound_thread_count(n_threads);
  }
  return ret;
}

template <class T>
void ObSimpleThreadPoolBase<T>::commit_bound_thread_count(int64_t n_threads)
{
  if (min_thread_count() > n_threads) { ATOMIC_STORE(&min_thread_cnt_, n_threads); }
  ATOMIC_STORE(&max_thread_cnt_, n_threads);
}

template <class T>
void ObSimpleThreadPoolBase<T>::stop()
{
  {
    lib::ObMutexGuard g(workers_lock_);
    stop_ = true;
    DLIST_FOREACH_NORET(wnode, workers_) {
      wnode->get_data()->stop();
    }
  }
  notify_stop();
}

template <class T>
void ObSimpleThreadPoolBase<T>::wait()
{
  // Unbind waits for an active manager reap, before taking list ownership.
  IGNORE_RETURN ObSimpleThreadPoolDynamicMgr::get_instance().unbind(this);
  WorkerList retired;
  {
    lib::ObMutexGuard g(workers_lock_);
    workers_.move(retired);
  }
  destroy_workers(retired);
}

template <class T>
void ObSimpleThreadPoolBase<T>::reap_workers()
{
  WorkerList retired;
  {
    lib::ObMutexGuard g(workers_lock_);
    DLIST_FOREACH_REMOVESAFE_NORET(wnode, workers_) {
      Worker *w = wnode->get_data();
      if (ATOMIC_LOAD(&w->has_set_stop())) {
        workers_.remove(wnode);
        abort_unless(retired.add_last(wnode));
      }
    }
  }
  destroy_workers(retired);
}

template <class T>
void ObSimpleThreadPoolBase<T>::destroy_workers(WorkerList &workers)
{
  while (WorkerNode *node = workers.remove_first()) {
    Worker *w = node->get_data();
    w->wait();
    w->destroy();
    OB_DELETE(Worker, "QThWker", w);
  }
}

template <class T>
void ObSimpleThreadPoolBase<T>::Worker::run1()
{
  if (NULL != pool_->name_) {
    lib::set_thread_name(pool_->name_, idx_);
  }
  pool_->cur_worker_idx_ = idx_;
  pool_->run1();
  // Worker is exiting — mark stopped for Mgr to reap
  ATOMIC_STORE(&this->has_set_stop(), true);
}

template <class T>
void ObSimpleThreadPoolBase<T>::run1()
{
  int64_t idle_since = 0;
  while (!stop_ && !lib::Thread::current().has_set_stop()) {
    QElemType *task = NULL;
    bool expand = false;
    int ret = this->pop_with_idle([&]() {
      if constexpr (std::is_same_v<T, ObLightyQueue>) {
        return queue_.pop(task, QUEUE_WAIT_TIME, &stop_);
      } else {
        return queue_.pop(task, QUEUE_WAIT_TIME);
      }
    }, expand);

    if (OB_SUCC(ret)) {
      if (OB_NOT_NULL(task)) {
        idle_since = 0;
        if (expand) {
          this->try_expand_one(max_thread_count());
        }
        handle(static_cast<TaskType *>(task));
      }
    } else if (OB_ENTRY_NOT_EXIST == ret) {
      int64_t now = ObTimeUtility::current_time();
      if (idle_since == 0) {
        idle_since = now;
      } else if (now - idle_since >= SHRINK_TIMEOUT_US) {
        if (this->try_shrink_one(min_thread_count())) {
          return;  // Worker::run1 will set has_set_stop
        }
        idle_since = 0;
      }
    }
  }

  if (stop_) {
    int ret = OB_SUCCESS;
    QElemType *task = NULL;
    while (OB_SUCC(queue_.pop(task))) {
      handle_drop(static_cast<TaskType *>(task));
    }
  }
}

} // namespace common
} // namespace oceanbase
