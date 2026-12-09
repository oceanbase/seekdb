// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#include "rust/native_sql.h"

#include <new>

#include "common/ob_timeout_ctx.h"
#include "share/ob_timezone_mgr.h"
#include "share/schema/ob_multi_version_schema_service.h"

namespace oceanbase::sql::binding
{
using namespace common;
using namespace share::schema;

struct TimeZoneSnapshot::State
{
  ObTimeZoneInfoPos zone{};
};

TimeZoneSnapshot::TimeZoneSnapshot(std::unique_ptr<State> state) noexcept
  : state_(std::move(state))
{
}

TimeZoneSnapshot::~TimeZoneSnapshot() = default;

int32_t TimeZoneSnapshot::offset_at(int64_t seconds, bool from_utc, int32_t &offset) const noexcept
{
  const ObTimeZoneInfoPos &zone = state_->zone;
  int32_t zone_id = OB_INVALID_INDEX;
  int32_t transition_type = OB_INVALID_INDEX;
  return from_utc ? zone.get_timezone_offset(seconds, offset)
                  : zone.get_timezone_sub_offset(seconds, ObString(), offset, zone_id, transition_type);
}

std::unique_ptr<TimeZoneSnapshot> snapshot_time_zone(
    rust::Slice<const uint8_t> name, bool refresh, int32_t &code) noexcept
{
  ObTZMapWrap map;
  ObTimeZoneInfoManager *manager = nullptr;
  code = refresh ? OTTZ_MGR.refresh_timezone_info() : OB_SUCCESS;
  if (OB_SUCCESS == code) {
    code = OTTZ_MGR.get_timezone(map, manager);
  }
  if (OB_SUCCESS != code) {
    return nullptr;
  }
  auto state = std::unique_ptr<TimeZoneSnapshot::State>(new (std::nothrow) TimeZoneSnapshot::State());
  if (!state) {
    code = OB_ALLOCATE_MEMORY_FAILED;
    return nullptr;
  }
  const ObString zone_name(static_cast<int32_t>(name.size()),
                           reinterpret_cast<const char *>(name.data()));
  code = manager->find_time_zone_info(zone_name, state->zone);
  if (OB_SUCCESS != code) {
    return nullptr;
  }
  auto snapshot = std::unique_ptr<TimeZoneSnapshot>(new (std::nothrow) TimeZoneSnapshot(std::move(state)));
  if (!snapshot) {
    code = OB_ALLOCATE_MEMORY_FAILED;
  }
  return snapshot;
}

int32_t physical_schema_version(int64_t &version) noexcept
{
  const int code = ObMultiVersionSchemaService::get_instance().get_runtime_refreshed_schema_version(version);
  return code == OB_SUCCESS && version == OB_INVALID_VERSION ? OB_ERR_UNEXPECTED : code;
}

int32_t refresh_physical_catalog(int64_t expected_version, int64_t deadline) noexcept
{
  int ret = OB_SUCCESS;
  int64_t refreshed = OB_INVALID_VERSION;
  ObTimeoutCtx timeout;
  auto &cache = ObMultiVersionSchemaService::get_instance();
  if (OB_FAIL(timeout.set_abs_timeout(deadline))) {
  } else if (timeout.is_timeouted()) {
    ret = OB_TIMEOUT;
  } else if (OB_FAIL(cache.refresh_and_add_schema())) {
  } else if (OB_FAIL(cache.get_runtime_refreshed_schema_version(refreshed))) {
  } else if (refreshed < expected_version) {
    ret = OB_SCHEMA_EAGAIN;
  }
  return ret;
}


} // namespace oceanbase::sql::binding
