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

#pragma once

#include <new>
#include "lib/alloc/ob_iallocator.h"
#include "lib/string/ob_string.h"

namespace oceanbase
{
namespace storage
{

struct FtsParserConfig
{
  common::ObString name_;
  common::ObString properties_;

  int assign(common::ObIAllocator &alloc, const common::ObString &name,
             const common::ObString &properties)
  {
    int ret = common::OB_SUCCESS;
    FtsParserConfig next;
    if (OB_FAIL(common::ob_write_string(alloc, name, next.name_))) {
    } else if (OB_FAIL(common::ob_write_string(alloc, properties, next.properties_))) {
    }
    if (OB_SUCC(ret)) {
      reset(alloc);
      *this = next;
    } else {
      next.reset(alloc);
    }
    return ret;
  }

  void reset(common::ObIAllocator &alloc)
  {
    if (nullptr != name_.ptr()) {
      alloc.free(name_.ptr());
    }
    if (nullptr != properties_.ptr()) {
      alloc.free(properties_.ptr());
    }
    name_.reset();
    properties_.reset();
  }

  static int set(common::ObIAllocator &alloc, const common::ObString &name,
                 const common::ObString &properties, FtsParserConfig *&config)
  {
    int ret = common::OB_SUCCESS;
    if (nullptr != config) {
      ret = config->assign(alloc, name, properties);
    } else {
      void *buf = alloc.alloc(sizeof(FtsParserConfig));
      if (nullptr == buf) {
        ret = common::OB_ALLOCATE_MEMORY_FAILED;
      } else {
        auto *next = new (buf) FtsParserConfig();
        if (OB_FAIL(next->assign(alloc, name, properties))) {
          next->~FtsParserConfig();
          alloc.free(buf);
        } else {
          config = next;
        }
      }
    }
    return ret;
  }

  static void release(common::ObIAllocator &alloc, FtsParserConfig *&config)
  {
    if (nullptr != config) {
      config->reset(alloc);
      config->~FtsParserConfig();
      alloc.free(config);
      config = nullptr;
    }
  }
};

} // namespace storage
} // namespace oceanbase
