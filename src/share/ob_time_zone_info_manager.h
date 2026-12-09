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

#ifndef OCEANBASE_SHARE_OB_TIME_ZONE_INFO_MGR_H
#define OCEANBASE_SHARE_OB_TIME_ZONE_INFO_MGR_H

#include "lib/lock/ob_spin_rwlock.h"
#include "common/timezone/ob_timezone_info.h"

namespace oceanbase
{
namespace common
{
namespace sqlclient { class ObMySQLResult; }
class ObMySQLProxy;

class ObTimeZoneInfoManager
{
public:
  explicit ObTimeZoneInfoManager(ObMySQLProxy &sql_proxy) : sql_proxy_(sql_proxy) {}
  int init();
  int fetch_time_zone_info();
  void acquire_snapshot(TimeZoneSnapshot &snapshot);
private:
  static const char *FETCH_TZ_INFO_SQL;
  static int calc_tz_info_offsets(ObTZInfoMap &map);
  static int fill_tz_info_map(sqlclient::ObMySQLResult &result, ObTZInfoMap &previous, ObTZInfoMap &candidate);
  static int insert_rule(const ObTimeZoneInfoPos &zone, ObTZInfoMap &map);
  static int copy_missing_rules(ObTZInfoMap &previous, ObTZInfoMap &candidate);
  static int calc_default_tran_type(const common::ObIArray<ObTZTransitionTypeInfo> &types_with_null,
                             ObTimeZoneInfoPos &type_info);
  static int prepare_tz_info(const common::ObIArray<ObTZTransitionTypeInfo> &types_with_null,
                      ObTimeZoneInfoPos &type_info);

private:
  common::ObMySQLProxy &sql_proxy_;
  SpinRWLock snapshot_lock_;
  TimeZoneSnapshot active_;
private:
  DISALLOW_COPY_AND_ASSIGN(ObTimeZoneInfoManager);
};


}// common
}// oceanbase
#endif
