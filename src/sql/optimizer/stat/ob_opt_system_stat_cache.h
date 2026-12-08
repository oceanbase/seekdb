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

#ifndef _OB_OPT_SYSTEM_STAT_CACHE_H_
#define _OB_OPT_SYSTEM_STAT_CACHE_H_

#include "sql/optimizer/stat/ob_opt_stat_cache.h"
#include "sql/optimizer/stat/ob_opt_system_stat.h"

namespace oceanbase {
namespace common {

struct ObOptSystemStatHandle;

class ObOptSystemStatCache : public ObOptStatCache<ObOptSystemStat, ObOptSystemStatCache, ObOptSystemStatHandle>
{
};

struct ObOptSystemStatHandle : public ObOptStatCacheHandle<ObOptSystemStat, ObOptSystemStatCache>
{
};

}
}



#endif /* _OB_OPT_SYSTEM_STAT_CACHE_H_ */
