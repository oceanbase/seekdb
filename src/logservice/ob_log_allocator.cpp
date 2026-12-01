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

#include "ob_log_allocator.h"
#include "logservice/replayservice/ob_replay_status.h"

namespace oceanbase
{
using namespace share;
using namespace logservice;
namespace common
{

ObLogAllocator::ObLogAllocator()
  : total_limit_(INT64_MAX),
    replay_log_task_blk_alloc_(REPLAY_MEM_LIMIT_THRESHOLD),
    replay_log_task_alloc_(ObMemAttr(ObModIds::OB_LOG_REPLAY_TASK), common::OB_MALLOC_BIG_BLOCK_SIZE, replay_log_task_blk_alloc_)
{}

ObLogAllocator::~ObLogAllocator()
{
  OB_LOG(INFO, "~ObLogAllocator");
  destroy();
}

void ObLogAllocator::destroy()
{
  OB_LOG(INFO, "ObLogAllocator destroy");
  replay_log_task_alloc_.destroy();
}

void *ObLogAllocator::alloc(const int64_t size)
{
  return ob_malloc(size, lib::ObMemAttr("LogAlloc"));
}

void *ObLogAllocator::alloc(const int64_t size, const lib::ObMemAttr &attr)
{
  return ob_malloc(size, attr);
}

void ObLogAllocator::free(void *ptr)
{
  ob_free(ptr);
}

void *ObLogAllocator::alloc_replay_task(const int64_t size)
{
  return replay_log_task_alloc_.alloc(size);
}

void *ObLogAllocator::alloc_replay_log_buf(const int64_t size)
{
  return replay_log_task_alloc_.alloc(size);
}

void ObLogAllocator::free_replay_task(logservice::ObLogReplayTask *ptr)
{
  if (OB_LIKELY(NULL != ptr)) {
    ptr->~ObLogReplayTask();
    replay_log_task_alloc_.free(ptr);
  }
}

void ObLogAllocator::free_replay_log_buf(void *ptr)
{
  if (OB_LIKELY(NULL != ptr)) {
    replay_log_task_alloc_.free(ptr);
  }
}

void ObLogAllocator::set_limit(const int64_t total_limit)
{
  if (total_limit > 0 && total_limit != ATOMIC_LOAD(&total_limit_)) {
    ATOMIC_STORE(&total_limit_, total_limit);
    const int64_t replay_limit = std::min(total_limit / 100 * REPLAY_MEM_LIMIT_PERCENT, REPLAY_MEM_LIMIT_THRESHOLD);
    replay_log_task_alloc_.set_limit(replay_limit);
    OB_LOG(INFO, "ObLogAllocator memory limit updated", K(total_limit), K(replay_limit));
  }
}

int64_t ObLogAllocator::get_limit() const
{
  return ATOMIC_LOAD(&total_limit_);
}

}
}
