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

#ifndef OCEANBASE_ALLOCATOR_OB_HEAVY_REF_H_
#define OCEANBASE_ALLOCATOR_OB_HEAVY_REF_H_

#include "lib/allocator/ob_external_ref.h"

namespace oceanbase
{
namespace common
{

class DummyRefPtr {
public:
  DummyRefPtr(): ref_(INT32_MAX) {}
  virtual ~DummyRefPtr() {}
  virtual void on_quiescent() = 0;
  int64_t ref_;
};

template <typename RefPtr = DummyRefPtr>
class ObHeavyRef
{
public:
  enum { REF_LIMIT = ObExternalRef::REF_LIMIT };

  ObHeavyRef() {}
  ~ObHeavyRef() {}
  void* protect(void** paddr) {
    return external_ref_.acquire(paddr);
  }
  void unprotect(void* addr) {
    external_ref_.release(addr);
  }
  void wait_quiescent(void* addr) {
    external_ref_.wait_quiescent(addr);
  }
  RefPtr* acquire(RefPtr** paddr) {
    RefPtr* addr = (RefPtr*)protect((void**)paddr);
    if (NULL != addr) {
      ATOMIC_INC(&addr->ref_);
    }
    unprotect((void*)addr);
    return addr;
  }
  void release(RefPtr* addr) {
    if (NULL != addr) {
      if (0 == ATOMIC_AAF(&addr->ref_, -1)) {
        addr->on_quiescent();
      }
    }
  }
  void retire(RefPtr* ptr) {
    if (NULL != ptr) {
      wait_quiescent(ptr);
      if (0 == ATOMIC_AAF(&ptr->ref_, -(int64_t)INT32_MAX)) {
        ptr->on_quiescent();
      }
    }
  }
private:
  ObExternalRef external_ref_;
};
}; // end namespace common
}; // end namespace oceanbase

#endif /* OCEANBASE_ALLOCATOR_OB_HEAVY_REF_H_ */

