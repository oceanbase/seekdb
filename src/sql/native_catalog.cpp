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

#include "common/ob_timeout_ctx.h"
#include "share/schema/ob_multi_version_schema_service.h"
#if !defined(__linux__) || defined(__ANDROID__)
#include "share/schema/ob_schema_getter_guard.h"
#include "share/schema/ob_schema_struct.h"
#include "share/schema/ob_sys_variable_mgr.h"
#endif

namespace oceanbase::sql::binding
{
using namespace common;
using namespace share::schema;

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
  } else if (OB_FAIL(cache.publish_local_schema_refresh(true, refreshed))) {
  }
  return ret;
}

#if !defined(__linux__) || defined(__ANDROID__)
int32_t read_greeting_autocommit(bool &enabled) noexcept
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard guard;
  const ObSimpleSysVariableSchema *settings = nullptr;
  if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(guard))) {
  } else if (OB_FAIL(guard.get_sys_variable_schema(settings))) {
  } else if (settings == nullptr || settings->get_autocommit() == -1) {
    ret = OB_SCHEMA_EAGAIN;
  } else if (settings->get_autocommit() != 0 && settings->get_autocommit() != 1) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    enabled = settings->get_autocommit() == 1;
  }
  return ret;
}
#endif

} // namespace oceanbase::sql::binding
