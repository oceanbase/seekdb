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
#include "share/ob_errno.h"
#include "ob_timezone_mgr.h"

using namespace oceanbase::common;


namespace oceanbase {
namespace omt {

void ObTimezoneMgr::ReloadWorker::handle(void *task)
{
  auto &mgr = *static_cast<ObTimezoneMgr *>(task);
  int ret = OB_SUCCESS;
  if (OB_FAIL(mgr.tz_info_mgr_->fetch_time_zone_info())) {
    LOG_ERROR("failed to reload local time zone rules", KR(ret));
  } else {
    LOG_INFO("finished reloading local time zone rules");
  }
  mgr.busy_.store(false);
}

ObTimezoneMgr::~ObTimezoneMgr()
{
}

ObTimezoneMgr &ObTimezoneMgr::get_instance()
{
  static ObTimezoneMgr ob_timezone_mgr;
  return ob_timezone_mgr;
}

int ObTimezoneMgr::init(ObMySQLProxy &sql_proxy)
{
  int ret = OB_SUCCESS;
  if (OB_NOT_NULL(tz_info_mgr_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_ISNULL(tz_info_mgr_ = OB_NEW(ObTimeZoneInfoManager, "Timezone", sql_proxy))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(tz_info_mgr_->init())) {
    ob_delete(tz_info_mgr_);
  }
  return ret;
}

int ObTimezoneMgr::start()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(tz_info_mgr_->fetch_time_zone_info())) {
    LOG_WARN("failed to load time zone rules during startup", KR(ret));
  } else if (OB_FAIL(worker_.init(1, 1, "TimezoneReload"))) {
    LOG_WARN("failed to start time zone reload worker", KR(ret));
  }
  return ret;
}

int ObTimezoneMgr::schedule_reload()
{
  int ret = OB_SUCCESS;
  if (busy_.exchange(true)) {
    ret = OB_OP_NOT_ALLOW;
    LOG_USER_ERROR(OB_OP_NOT_ALLOW, "concurrent time zone reload");
  } else if (OB_FAIL(worker_.push(this))) {
    busy_.store(false);
  }
  return ret;
}

void ObTimezoneMgr::stop()
{
  worker_.stop();
}

void ObTimezoneMgr::wait()
{
  worker_.wait();
}

void ObTimezoneMgr::destroy()
{
  worker_.destroy();
  ob_delete(tz_info_mgr_);
  busy_.store(false);
}

int ObTimezoneMgr::get_timezone_map(TimeZoneSnapshot &snapshot)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(tz_info_mgr_)) {
    ret = OB_NOT_INIT;
  } else {
    tz_info_mgr_->acquire_snapshot(snapshot);
  }
  return ret;
}

} //omt
} //oceanbase
