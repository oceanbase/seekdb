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

#include "rust/sql_binding.h"

#include <new>
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "share/schema/ob_schema_struct.h"
#include "share/schema/ob_table_schema.h"

namespace oceanbase::sql::binding
{
using namespace common;
using namespace share::schema;

struct NativeCatalog::State
{
  ObSchemaGetterGuard guard;
};

NativeCatalog::NativeCatalog(std::unique_ptr<State> state) noexcept
    : state_(std::move(state))
{
}

NativeCatalog::~NativeCatalog() = default;

std::unique_ptr<NativeCatalog> open_native_catalog(int64_t &version, int32_t &code) noexcept
{
  auto state = std::unique_ptr<NativeCatalog::State>(new (std::nothrow) NativeCatalog::State);
  if (!state) {
    code = OB_ALLOCATE_MEMORY_FAILED;
    return nullptr;
  }
  auto &service = ObMultiVersionSchemaService::get_instance();
  code = service.get_runtime_schema_guard(state->guard);
  if (OB_SUCCESS == code) {
    code = state->guard.get_schema_version(version);
  }
  std::unique_ptr<NativeCatalog> result;
  if (OB_SUCCESS == code) {
    result.reset(new (std::nothrow) NativeCatalog(std::move(state)));
    if (!result) {
      code = OB_ALLOCATE_MEMORY_FAILED;
    }
  }
  return result;
}

NativeTableFacts NativeCatalog::resolve(uint64_t user_id, rust::Slice<const uint8_t> database,
    rust::Slice<const uint8_t> table, NativeCatalogAccess access) noexcept
{
  NativeTableFacts result{};
  auto &guard = state_->guard;
  const ObString requested_database(static_cast<int32_t>(database.size()),
      reinterpret_cast<const char *>(database.data()));
  const ObString requested_table(static_cast<int32_t>(table.size()),
      reinterpret_cast<const char *>(table.data()));
  const ObUserInfo *user = nullptr;
  const ObDatabaseSchema *db = nullptr;
  const ObTableSchema *schema = nullptr;
  ObSessionPrivInfo principal;
  result.code = guard.get_user_info(user_id, user);
  if (OB_SUCCESS == result.code && nullptr == user) {
    result.code = OB_USER_NOT_EXIST;
  } else if (OB_SUCCESS == result.code && user->get_is_locked()) {
    result.code = OB_ERR_USER_IS_LOCKED;
  } else if (OB_SUCCESS == result.code) {
    result.code = guard.get_database_schema(requested_database, db);
    if (OB_SUCCESS == result.code && nullptr == db) {
      result.code = OB_ERR_BAD_DATABASE;
    }
  }
  if (OB_SUCCESS == result.code) {
    result.code = guard.get_table_schema(db->get_database_id(), requested_table, false, schema);
    if (OB_SUCCESS == result.code && nullptr == schema) {
      result.code = OB_TABLE_NOT_EXIST;
    }
  }
  if (OB_SUCCESS == result.code && (!schema->is_user_table() || schema->is_in_recyclebin()
      || schema->is_user_hidden_table())) {
    result.code = OB_NOT_SUPPORTED;
  }
  if (OB_SUCCESS == result.code) {
    const ObString &database_name = db->get_database_name_str();
    result.code = guard.get_session_priv_info(user_id, database_name, principal);
    if (OB_SUCCESS == result.code) {
      ObSEArray<uint64_t, 1> no_roles;
      const ObPrivSet privileges = access == NativeCatalogAccess::Select ? OB_PRIV_SELECT : OB_PRIV_INSERT;
      const ObNeedPriv required(database_name, schema->get_table_name_str(), OB_PRIV_TABLE_LEVEL,
          privileges, false);
      result.code = guard.check_single_table_priv(principal, no_roles, required);
    }
  }
  if (OB_SUCCESS == result.code) {
    result.database_id = schema->get_database_id();
    result.table_id = schema->get_table_id();
    result.table_version = schema->get_schema_version();
  }
  return result;
}
} // namespace oceanbase::sql::binding
