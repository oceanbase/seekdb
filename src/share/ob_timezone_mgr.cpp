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

#define USING_LOG_PREFIX SERVER_OMT
#include "ob_timezone_mgr.h"

using namespace oceanbase::common;


namespace oceanbase {
namespace omt {

ObTimezoneMgr::~ObTimezoneMgr()
{
}

ObTimezoneMgr &ObTimezoneMgr::get_instance()
{
  static ObTimezoneMgr ob_timezone_mgr;
  return ob_timezone_mgr;
}

int ObTimezoneMgr::init()
{
  int ret = OB_SUCCESS;
  if (OB_NOT_NULL(tz_info_mgr_)) {
    ret = OB_INIT_TWICE;
  } else {
    tz_info_mgr_ = OB_NEW(ObTimeZoneInfoManager, "Timezone");
    if (OB_ISNULL(tz_info_mgr_)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(tz_info_mgr_->init())) {
    }
    if (OB_FAIL(ret)) {
      ob_delete(tz_info_mgr_);
    }
  }
  return ret;
}

void ObTimezoneMgr::destroy()
{
  ob_delete(tz_info_mgr_);
}

int ObTimezoneMgr::refresh_timezone_info()
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(tz_info_mgr_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(tz_info_mgr_->fetch_time_zone_info())) {
  }
  return ret;
}

int ObTimezoneMgr::get_timezone(
    ObTZMapWrap &timezone_wrap,
    ObTimeZoneInfoManager *&tz_info_mgr)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(tz_info_mgr_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    timezone_wrap.set_tz_map(tz_info_mgr_->get_tz_info_map());
    tz_info_mgr = tz_info_mgr_;
  }
  return ret;
}

int ObTimezoneMgr::get_timezone_map(ObTZMapWrap &timezone_wrap)
{
  ObTimeZoneInfoManager *tz_info_mgr = NULL;
  return get_timezone(timezone_wrap, tz_info_mgr);
}

} //omt
} //oceanbase
