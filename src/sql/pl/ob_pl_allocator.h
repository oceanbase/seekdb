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

#ifndef  OCEANBASE_SRC_PL_OB_PL_ALLOCATOR_H_
#define  OCEANBASE_SRC_PL_OB_PL_ALLOCATOR_H_

#include "lib/allocator/ob_allocator.h"
#include "lib/allocator/page_arena.h"
#include "ob_pl.h"
#include "ob_pl_user_type.h"
#include "lib/oblog/ob_log_module.h"

namespace oceanbase
{
namespace pl
{

class PlMemEntifyDestroyGuard
{
public:
  PlMemEntifyDestroyGuard(lib::MemoryContext &entity) : ref_(entity) {}
  ~PlMemEntifyDestroyGuard();
private:
  lib::MemoryContext &ref_;
};

class ObPLAllocator1 : public common::ObIAllocator
{
public:
  explicit ObPLAllocator1(common::ObIAllocator *parent_alloc) :
    is_inited_(false),
    memattr_(ObMemAttr(ObCtxIds::DEFAULT_CTX_ID)),
    parent_allocator_(parent_alloc),
    allocator_(nullptr),
    use_malloc_(false) {}

  virtual ~ObPLAllocator1() {
    destroy();
  }
  int init(ObIAllocator *alloc);
  bool is_inited() const { return is_inited_; }

  virtual void *alloc(const int64_t size, const ObMemAttr &attr);
  virtual void *alloc(const int64_t size)
  {
    return alloc(size, memattr_);
  }
  virtual void* realloc(const void *ptr, const int64_t size, const ObMemAttr &attr);
  virtual void free(void *ptr);
  void reset();
  void destroy();

  ObIAllocator* get_allocator()
  {
    return this;
  }

  ObIAllocator* get_actual_allocator()
  {
    return allocator_;
  }

  ObIAllocator* get_parent_allocator() { return parent_allocator_; }

  int64_t get_used()
  {
    int64_t total = 0;
    if (OB_NOT_NULL(allocator_)) {
      total = allocator_->used();
    }
    return total;
  }
  const ObMemAttr &get_attr() { return memattr_; }

  TO_STRING_KV(K_(is_inited), K_(memattr));

private:
  bool is_inited_;
  ObMemAttr memattr_;
  common::ObIAllocator *parent_allocator_;
  common::ObBlockAllocMgr alloc_mgr_;
  common::ObIAllocator *allocator_;
  bool use_malloc_;
};

}
}

#endif //OCEANBASE_SRC_PL_OB_PL_ALLOCATOR_H_
