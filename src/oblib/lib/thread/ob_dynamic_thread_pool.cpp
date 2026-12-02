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

#include "ob_dynamic_thread_pool.h"
#include "lib/thread/ob_thread_name.h"

namespace oceanbase
{
namespace common
{

ObSimpleDynamicThreadPool::~ObSimpleDynamicThreadPool()
{
}

ObSimpleThreadPoolDynamicMgr &ObSimpleThreadPoolDynamicMgr::get_instance()
{
  static ObSimpleThreadPoolDynamicMgr instance;
  return instance;
}

int ObSimpleThreadPoolDynamicMgr::init()
{
  int ret = OB_SUCCESS;
  if (is_inited_) {
    ret = OB_INIT_TWICE;
    COMMON_LOG(WARN, "cannot init twice", K(ret));
  } else if (OB_FAIL(lib::ThreadPool::init())) {
  } else if (OB_FAIL(lib::ThreadPool::start())) {
  } else {
    is_inited_ = true;
  }
  return ret;
}

void ObSimpleThreadPoolDynamicMgr::stop()
{
  if (is_inited_) {
    lib::ThreadPool::stop();
  }
}

void ObSimpleThreadPoolDynamicMgr::wait()
{
  if (is_inited_) {
    lib::ThreadPool::wait();
  }
}

void ObSimpleThreadPoolDynamicMgr::destroy()
{
  if (is_inited_) {
    stop();
    wait();
    lib::ThreadPool::destroy();
    is_inited_ = false;
  }
}

ObSimpleThreadPoolDynamicMgr::~ObSimpleThreadPoolDynamicMgr()
{
  destroy();
}

void ObSimpleThreadPoolDynamicMgr::run1()
{
  lib::set_thread_name("qth_mgr");
  while (!has_set_stop()) {
    {
      SpinRLockGuard guard(pool_list_lock_);
      for (int i = 0; i < pool_list_.count(); i++) {
        ObSimpleDynamicThreadPool *pool = pool_list_.at(i);
        pool->reap_workers();
      }
    }
    ob_usleep(CHECK_INTERVAL_US, true);
  }
}

int ObSimpleThreadPoolDynamicMgr::bind(ObSimpleDynamicThreadPool *pool)
{
  int ret = OB_SUCCESS;
  if (pool->has_bind_) {
    // already bound
  } else {
    SpinWLockGuard guard(pool_list_lock_);
    if (OB_FAIL(pool_list_.push_back(pool))) {
    } else {
      pool->has_bind_ = true;
      COMMON_LOG(INFO, "bind simple thread pool success", K(*pool));
    }
  }
  return ret;
}

int ObSimpleThreadPoolDynamicMgr::unbind(ObSimpleDynamicThreadPool *pool)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(NULL == pool)) {
    ret = OB_INVALID_ARGUMENT;
    COMMON_LOG(WARN, "unbind pool failed");
  } else if (!pool->has_bind_) {
    // do-nothing
  } else {
    SpinWLockGuard guard(pool_list_lock_);
    int64_t idx = -1;
    for (int64_t i = 0; (i < pool_list_.count()) && (-1 == idx); ++i) {
      if (pool_list_.at(i) == pool) {
        idx = i;
      }
    }
    if ((-1 != idx) && OB_FAIL(pool_list_.remove(idx))) {
      COMMON_LOG(WARN, "failed to remove pool from mgr list", K(ret), K(idx), KP(pool));
    } else {
      pool->has_bind_ = false;
      COMMON_LOG(INFO, "unbind simple thread pool", K(*pool), K(idx));
    }
  }
  return ret;
}

} // namespace common
} // namespace oceanbase
