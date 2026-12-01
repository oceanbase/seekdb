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

#ifndef _OB_OPT_TABLE_STAT_CACHE_H_
#define _OB_OPT_TABLE_STAT_CACHE_H_

#include "sql/optimizer/stat/ob_opt_stat_cache.h"
#include "sql/optimizer/stat/ob_opt_table_stat.h"

namespace oceanbase {
namespace common {

struct ObOptTableStatHandle;

class ObOptTableStatCache : public ObOptStatCache<ObOptTableStat, ObOptTableStatCache, ObOptTableStatHandle>
{
};

struct ObOptTableStatHandle : public ObOptStatCacheHandle<ObOptTableStat, ObOptTableStatCache>
{
  void move_from(ObOptTableStatHandle &other)
  {
    ObOptStatCacheHandle::move_from(other);
  }
  int assign(const ObOptTableStatHandle &other)
  {
    int ret = OB_SUCCESS;
    if (OB_FAIL(handle_.assign(other.handle_))) {
      COMMON_LOG(WARN, "fail to assign kv cache handle", K(ret));
      reset();
    } else {
      this->stat_ = other.stat_;
      this->cache_ = other.cache_;
    }
    return ret;
  }
};

}
}



#endif /* _OB_OPT_TABLE_STAT_CACHE_H_ */
