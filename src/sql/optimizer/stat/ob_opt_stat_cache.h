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

#include "share/cache/ob_kv_storecache.h"

namespace oceanbase
{
namespace common
{

template <typename Stat, typename Cache, typename Handle>
class ObOptStatCache : public ObKVCache<typename Stat::Key, Stat>
{
public:
  int get_value(const typename Stat::Key &key, Handle &handle)
  {
    int ret = OB_SUCCESS;
    if (OB_FAIL(this->get(key, handle.stat_, handle.handle_))) {
      if (OB_ENTRY_NOT_EXIST != ret) {
        COMMON_LOG(WARN, "fail to get value from cache", K(ret), K(key));
      }
    } else {
      handle.cache_ = static_cast<Cache *>(this);
    }
    return ret;
  }

  int put_and_fetch_value(const typename Stat::Key &key, const Stat &value, Handle &handle)
  {
    return this->put_and_fetch(key, value, handle.stat_, handle.handle_, true /* overwrite */);
  }
};

template <typename Stat, typename Cache>
struct ObOptStatCacheHandle
{
  const Stat *stat_ = nullptr;
  Cache *cache_ = nullptr;
  ObKVCacheHandle handle_;

  ~ObOptStatCacheHandle()
  {
    stat_ = nullptr;
    cache_ = nullptr;
  }

  void reset()
  {
    stat_ = nullptr;
    cache_ = nullptr;
    handle_.reset();
  }

  TO_STRING_KV(K(stat_));

protected:
  void move_from(ObOptStatCacheHandle &other)
  {
    stat_ = other.stat_;
    cache_ = other.cache_;
    handle_.move_from(other.handle_);
    other.reset();
  }
};

} // namespace common
} // namespace oceanbase
