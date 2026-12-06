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

#define USING_LOG_PREFIX SERVER

#include "rust/config.h"
#include "rust/storage_io.h"
#include "observer/ob_server_utils.h"
#include "lib/utility/ob_platform_io.h"
#include "share/ob_server_struct.h"
#include "share/ob_share_util.h"
#include "share/resource/ob_server_resource.h"
#include "storage/ob_file_system_router.h"
#ifndef _WIN32
#include <sys/utsname.h>
#endif
#include "share/ob_version.h"

namespace oceanbase
{
using namespace common;

namespace observer
{

int ObServerUtils::get_server_ip(ObIAllocator *allocator, ObString &ipstr)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(allocator)) {
    ret = OB_ERR_UNEXPECTED;
    SERVER_LOG(WARN, "invalid alloctor pointer is NULL", K(ret));
  } else if (OB_FAIL(share::ObShareUtil::get_server_ip(GCTX.self_addr(), *allocator, ipstr))) {
  }
  return ret;
}

namespace
{

struct StorageVolumes
{
  int64_t data_total = 0;
  int64_t data_available = 0;
  int64_t redo_total = 0;
  int64_t redo_available = 0;
  bool shared = false;
};

int read_storage_volumes(StorageVolumes &volumes)
{
  const char *data = OB_FILE_SYSTEM_ROUTER.get_sstable_dir();
  const char *redo = OB_FILE_SYSTEM_ROUTER.get_clog_dir();
  int64_t data_id = 0;
  int64_t redo_id = 0;
  if (ob_get_disk_space_utf8(data, volumes.data_total, volumes.data_available) != 0 ||
      ob_get_disk_space_utf8(redo, volumes.redo_total, volumes.redo_available) != 0 ||
      ob_get_filesystem_id_utf8(data, data_id) != 0 ||
      ob_get_filesystem_id_utf8(redo, redo_id) != 0) {
    LOG_ERROR_RET(OB_ERR_UNEXPECTED, "failed to read startup storage volumes", K(data), K(redo), K(errno));
    return OB_ERR_UNEXPECTED;
  }
  volumes.shared = data_id == redo_id;
  return OB_SUCCESS;
}

int apply_startup_budget(const StorageVolumes &volumes, bool redo,
                         int64_t &bytes, int64_t &percentage)
{
  const int64_t total = redo ? volumes.redo_total : volumes.data_total;
  const int64_t available = redo ? volumes.redo_available : volumes.data_available;
  const int64_t requested = redo ? config::log_disk_size() : config::datafile_size();
  const int64_t requested_percentage = redo ? config::log_disk_percentage()
                                            : config::datafile_disk_percentage();
  const int64_t minimum_redo = share::ObServerResource::SERVER_MIN_LOG_DISK_SIZE;
  const auto plan = storage_io::plan_startup_capacity(
      redo, total, available, volumes.shared, requested, requested_percentage, minimum_redo);
  if (plan.status == storage_io::StartupCapacityStatus::RedoTooSmall) {
    LOG_ERROR_RET(OB_SERVER_OUTOF_DISK_SPACE, "automatic log disk size is below minimum",
                  K(total), K(available), K(requested_percentage), K(minimum_redo));
    return OB_SERVER_OUTOF_DISK_SPACE;
  }
  if (plan.status != storage_io::StartupCapacityStatus::Ready) {
    LOG_ERROR_RET(OB_INVALID_ARGUMENT, "invalid startup capacity",
                  K(redo), K(total), K(available), K(requested_percentage));
    return OB_INVALID_ARGUMENT;
  }
  if (plan.bytes > total) {
    LOG_WARN_RET(OB_SERVER_OUTOF_DISK_SPACE, "disk size is greater than total disk space",
                 K(redo), K(total), K(requested));
  }
  bytes = plan.bytes;
  percentage = plan.percent;
  LOG_INFO("resolved startup disk capacity", K(redo), K(volumes.shared), K(total), K(available),
           K(bytes), K(percentage));
  return OB_SUCCESS;
}

} // namespace

int ObServerUtils::get_log_disk_info_in_config(int64_t& log_disk_size,
                                               int64_t& log_disk_percentage,
                                               int64_t& total_log_disk_size)
{
  StorageVolumes volumes;
  int ret = read_storage_volumes(volumes);
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(apply_startup_budget(volumes, true, log_disk_size, log_disk_percentage))) {
  } else {
    total_log_disk_size = volumes.redo_total;
  }
  return ret;
}

int ObServerUtils::get_data_disk_info_in_config(int64_t& data_disk_size,
                                                int64_t& data_disk_percentage)
{
  StorageVolumes volumes;
  int ret = read_storage_volumes(volumes);
  if (OB_SUCC(ret)) {
    ret = apply_startup_budget(volumes, false, data_disk_size, data_disk_percentage);
  }
  return ret;
}

int ObServerUtils::calculate_startup_disk_sizes(int64_t& data_disk_size,
                                                int64_t& log_disk_size,
                                                int64_t& data_disk_percentage,
                                                int64_t& log_disk_percentage)
{
  StorageVolumes volumes;
  int ret = read_storage_volumes(volumes);
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(apply_startup_budget(volumes, false, data_disk_size, data_disk_percentage))) {
  } else {
    ret = apply_startup_budget(volumes, true, log_disk_size, log_disk_percentage);
  }
  return ret;
}

const char *ObServerUtils::build_syslog_file_info()
{
  int ret = OB_SUCCESS;
  const static int64_t max_info_len = 512;
  static char info[max_info_len];

#ifdef _WIN32
  const char *os_sysname = "Windows";
  const char *os_release = "10";
  const char *os_machine = "x86_64";
#else
  struct utsname uts;
  if (0 != ::uname(&uts)) {
    ret = OB_ERR_SYS;
    LOG_WARN("call uname failed");
  }
  const char *os_sysname = uts.sysname;
  const char *os_release = uts.release;
  const char *os_machine = uts.machine;
#endif

  int gmtoff_hour = 0;
  int gmtoff_minute = 0;
  if (OB_SUCC(ret)) {
    time_t t = time(NULL);
    struct tm lt;
#ifdef _WIN32
    if (0 != localtime_s(&lt, &t)) {
      ret = OB_ERR_SYS;
      LOG_WARN("call localtime failed");
    } else {
      TIME_ZONE_INFORMATION tzi;
      GetTimeZoneInformation(&tzi);
      long bias_seconds = -tzi.Bias * 60L;
      gmtoff_hour = static_cast<int>((std::abs(bias_seconds) / 3600) * (bias_seconds < 0 ? -1 : 1));
      gmtoff_minute = static_cast<int>(std::abs(bias_seconds) % 3600 / 60);
    }
#else
    if (NULL == localtime_r(&t, &lt)) {
      ret = OB_ERR_SYS;
      LOG_WARN("call localtime failed");
    } else {
      gmtoff_hour = (std::abs(lt.tm_gmtoff) / 3600) * (lt.tm_gmtoff < 0 ? -1 : 1);
      gmtoff_minute = std::abs(lt.tm_gmtoff) % 3600 / 60;
    }
#endif
  }

  if (OB_SUCC(ret)) {
    int n = snprintf(info, max_info_len,
                     "observer version: %s, revision: %s, "
                     "sysname: %s, os release: %s, machine: %s, tz GMT offset: %02d:%02d",
                     PACKAGE_NAME " " PACKAGE_VERSION, build_version(),
                     os_sysname, os_release, os_machine, gmtoff_hour, gmtoff_minute);
    if (n <= 0) {
      ret = OB_ERR_SYS;
      LOG_WARN("snprintf failed");
    }
  }

  return OB_SUCCESS == ret ? info : nullptr;
}

} // namespace observer
} // namespace oceanbase
