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

#ifndef OCEANBASE_TIMEZONE_MGR_H_
#define OCEANBASE_TIMEZONE_MGR_H_

#include "share/ob_lease_struct.h"
#include "share/rc/ob_context.h"
#include "share/ob_time_zone_info_manager.h"


namespace oceanbase {
namespace share
{
namespace schema
{
class ObMultiVersionSchemaService;
}
}
namespace omt {

class ObTimezoneMgr
{
public:
  virtual ~ObTimezoneMgr();
  ObTimezoneMgr(const ObTimezoneMgr &timezone) = delete;
  ObTimezoneMgr & operator=(const ObTimezoneMgr &) = delete;

  static ObTimezoneMgr &get_instance();
  int init();

  // observer and liboblog get time-zone map with the following function.
  int get_timezone_map(common::ObTZMapWrap &timezone_wrap);
  int get_timezone(common::ObTZMapWrap &timezone_wrap,
                   common::ObTimeZoneInfoManager *&tz_info_mgr);
  void destroy();

  int refresh_timezone_info();
private:
  ObTimezoneMgr() = default;
  common::ObTimeZoneInfoManager *tz_info_mgr_ = nullptr;
};

} // omt
} // oceanbase

#define OTTZ_MGR (::oceanbase::omt::ObTimezoneMgr::get_instance())

#endif
