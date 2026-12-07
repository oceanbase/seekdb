/*
 * Copyright (c) 2026 OceanBase.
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

#include "common/timezone/ob_timezone_info.h"
#include "rust/pl_runtime.h"

namespace oceanbase::pl
{
using namespace common;

runtime::TimeZoneLookup runtime::time_zone_offset(const ObTimeZoneInfo &zone, std::int64_t seconds,
                                                  bool from_utc, std::int32_t &offset) noexcept
{
  int32_t tz_id = OB_INVALID_INDEX;
  int32_t transition_type = OB_INVALID_INDEX;
  const int code = from_utc ? zone.get_timezone_offset(seconds, offset)
      : zone.get_timezone_sub_offset(seconds, ObString(), offset, tz_id, transition_type);
  return code == OB_SUCCESS ? TimeZoneLookup::Found
      : code == OB_ERR_UNEXPECTED_TZ_TRANSITION ? TimeZoneLookup::InvalidLocalTime
                                               : TimeZoneLookup::Unavailable;
}
}
