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

#include "share/rc/ob_server_runtime.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "share/schema/ob_schema_struct.h"
#include "share/schema/ob_sys_variable_mgr.h"

namespace oceanbase::sql::binding
{
using namespace common;
using namespace share::schema;

int32_t native_catalog_stamp(NativeCatalogStamp &stamp) noexcept
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard guard;
  ObNameCaseMode mode = OB_NAME_CASE_INVALID;
  if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(guard))) {
  } else if (OB_FAIL(guard.get_schema_version(stamp.version))) {
  } else if (OB_FAIL(guard.get_runtime_name_case_mode(mode))) {
  } else {
    stamp.tenant_id = OB_SERVER_RUNTIME_ID;
    stamp.case_mode = static_cast<int32_t>(mode);
  }
  return ret;
}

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

} // namespace oceanbase::sql::binding
