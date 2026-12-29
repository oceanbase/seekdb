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

#include "lib/queue/ob_lighty_queue.h"


#include "lib/utility/utility.h"

namespace oceanbase
{
namespace common
{
void ObLightyCond::signal()
{
  (void)ATOMIC_FAA(&futex_.uval(), 1);
  if (ATOMIC_LOAD(&n_waiters_) > 0) {
    futex_.wake(INT32_MAX);
  }
}

void ObLightyCond::wait(const uint32_t cmp, const int64_t timeout)
{
  if (timeout > 0) {
    (void)ATOMIC_FAA(&n_waiters_, 1);
    (void)futex_.wait(cmp, timeout);
    (void)ATOMIC_FAA(&n_waiters_, -1);
  }
}

int ObLightyQueue::init(const uint64_t capacity,
                        const lib::ObLabel &label) {
  int ret = OB_SUCCESS;
  uint64_t n_cond = calc_n_cond(capacity);
  ObMemAttr attr;
  
  attr.label_ = label;
  if (is_inited()) {
    ret = OB_INIT_TWICE;
  } else if (NULL == (data_ = (void**)ob_malloc(capacity * sizeof(void*) + n_cond * sizeof(Cond), attr))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    memset(data_, 0, capacity * sizeof(void*));
    capacity_ = capacity;
    n_cond_ = n_cond;
    cond_ = (Cond*)(data_ + capacity);
    for(int i = 0; i < n_cond; i++) {
      new(cond_ + i)Cond();
    }
  }
  return ret;
}

void ObLightyQueue::wake_all()
{
  if (NULL != cond_) {
    for (uint64_t i = 0; i < n_cond_; i++) {
      cond_[i].signal();
    }
  }
}

void ObLightyQueue::destroy()
{
  if (NULL != data_) {
    ob_free(data_);
    data_ = NULL;
    cond_ = NULL;
  }
}

void ObLightyQueue::clear()
{
  void* p = NULL;
  while(OB_SUCCESS == pop(p, 0))
    ;
}

int ObLightyQueue::push(void* p)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(data_)) {
    ret = OB_NOT_INIT;
  } else {
    uint64_t limit = 0;
    uint64_t seq = inc_if_lt(&push_, &pop_, capacity_, limit);
    if (seq < limit) {
      store(seq, p);
      get_cond(seq).signal();
    } else {
      ret = OB_SIZE_OVERFLOW;
    }
  }
  return ret;
}

int ObLightyQueue::pop(void*& p, int64_t timeout)
{
  return pop(p, timeout, nullptr);
}

int ObLightyQueue::pop(void*& p, int64_t timeout, const std::atomic<bool> *stop)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(data_)) {
    ret = OB_NOT_INIT;
  } else {
    void* DUMMY = (void*)(~0ULL);
    uint64_t seq = ATOMIC_FAA(&pop_, 1);
    if (ATOMIC_LOAD(&push_) <= seq) {
      if (timeout > 0) {
        wait_push(seq, timeout, stop);
      }
      // A timed out or interrupted consumer still owns its sequence number.
      // Complete it with a dummy only if no producer reserved the slot.
      while (push_bounded(DUMMY, seq + 1) < seq) {
        PAUSE();
      }
    }
    if (DUMMY == (p = fetch(seq))) {
      p = NULL;
      ret = OB_ENTRY_NOT_EXIST;
    }
  }
  return ret;
}

uint64_t ObLightyQueue::push_bounded(void* p, uint64_t limit)
{
  uint64_t seq = inc_if_lt(&push_, limit);
  if (seq < limit) {
    store(seq, p);
    get_cond(seq).signal();
  }
  return seq;
}

uint64_t ObLightyQueue::inc_if_lt(uint64_t *addr, uint64_t *limit_addr, uint64_t delta, uint64_t &limit)
{
  uint64_t ov = 0;
  uint64_t nv = ATOMIC_LOAD(addr);
  limit = ATOMIC_LOAD(limit_addr) + delta;
  while (((ov = nv) < limit || ov < (limit = ATOMIC_LOAD(limit_addr) + delta))
         && ov != (nv = ATOMIC_VCAS(addr, ov, ov + 1))) {
    PAUSE();
  }
  return nv;
}

void ObLightyQueue::wait_push(uint64_t seq, int64_t timeout, const std::atomic<bool> *stop)
{
  const int64_t deadline = get_us() + timeout;
  Cond &cond = get_cond(seq);
  do {
    // Sample the futex sequence before checking stop so a concurrent
    // wake_all() cannot be lost between the check and the wait.
    const uint32_t wait_id = cond.get_seq();
    if (ATOMIC_LOAD(&push_) > seq || (stop != nullptr && stop->load())) {
      break;
    }
    cond.wait(wait_id, timeout);
    timeout = deadline - get_us();
  } while (timeout > 0);
}

int64_t ObLightyQueue::get_us()
{
  return ::oceanbase::common::ObTimeUtility::current_time();
}

uint64_t ObLightyQueue::inc_if_lt(uint64_t* addr, uint64_t b)
{
  uint64_t ov = ATOMIC_LOAD(addr);
  uint64_t nv = 0;
  while(ov < b && ov != (nv = ATOMIC_VCAS(addr, ov, ov + 1))) {
    ov = nv;
  }
  return ov;
}

void* ObLightyQueue::fetch(uint64_t seq)
{
  void* p = NULL;
  void** addr = data_ + idx(seq);
  while(NULL == ATOMIC_LOAD(addr) || NULL == (p = ATOMIC_TAS(addr, NULL))) {
    PAUSE();
  }
  return p;
}

void ObLightyQueue::store(uint64_t seq, void* p)
{
  void** addr = data_ + idx(seq);
  while(!ATOMIC_BCAS(addr, NULL, p)) {
    PAUSE();
  }
}

static int64_t get_us() { return ::oceanbase::common::ObTimeUtility::current_time(); }

int LightyQueue::init(const uint64_t capacity, const lib::ObLabel &label)
{
  ObMemAttr attr(label);
  return queue_.init(capacity, global_default_allocator, attr);
}

int LightyQueue::push(void *data, const int64_t timeout)
{
  int ret = OB_SUCCESS;
  int64_t abs_timeout = (timeout > 0 ? (get_us() + timeout) : 0);
  int64_t wait_timeout = 0;
  while (true) { // WHITESCAN: OB_CUSTOM_ERROR_COVERED
    uint32_t seq = cond_.get_seq();
    if (OB_SUCCESS == (ret = queue_.push(data))) {
      break;
    } else if (timeout <= 0 || (wait_timeout = abs_timeout - get_us()) <= 0) {
      ret = OB_TIMEOUT;
      break;
    } else {
      cond_.wait(seq, wait_timeout);
    }
  }
  if (OB_SUCCESS == ret) {
    cond_.signal();
  }
  return ret;
}

int LightyQueue::pop(void *&data, const int64_t timeout)
{
  int ret = OB_SUCCESS;
  int64_t abs_timeout = (timeout > 0 ? (get_us() + timeout) : 0);
  int64_t wait_timeout = 0;
  while (true) { // WHITESCAN: OB_CUSTOM_ERROR_COVERED
    uint32_t seq = cond_.get_seq();
    if (OB_SUCCESS == (ret = queue_.pop(data))) {
      break;
    } else if (timeout <= 0 || (wait_timeout = abs_timeout - get_us()) <= 0) {
      break;
    } else {
      cond_.wait(seq, wait_timeout);
    }
  }
  if (OB_SUCCESS == ret) {
    cond_.signal();
  }
  return ret;
}



}; // end namespace common
}; // end namespace oceanbase
