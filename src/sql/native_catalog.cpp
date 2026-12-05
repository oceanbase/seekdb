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
#include "share/schema/ob_column_schema.h"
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

namespace
{
int read_stamp(ObSchemaGetterGuard &guard, NativeCatalogStamp &stamp)
{
  int ret = OB_SUCCESS;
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

rust::Vec<uint8_t> copy_name(const ObString &source)
{
  rust::Vec<uint8_t> name;
  name.reserve(source.length());
  for (int32_t i = 0; i < source.length(); ++i) {
    name.push_back(static_cast<uint8_t>(source.ptr()[i]));
  }
  return name;
}

// Stable wire bits shared with the Rust catalog.
uint8_t privilege_bits(ObPrivSet raw)
{
  return ((raw & OB_PRIV_SELECT) != 0 ? 1 : 0)
       | ((raw & OB_PRIV_INSERT) != 0 ? 2 : 0)
       | ((raw & OB_PRIV_UPDATE) != 0 ? 4 : 0);
}
} // namespace

NativeCatalog::NativeCatalog(std::unique_ptr<State> state) noexcept
    : state_(std::move(state))
{
}

NativeCatalog::~NativeCatalog() = default;

int32_t native_catalog_stamp(NativeCatalogStamp &stamp) noexcept
{
  ObSchemaGetterGuard guard;
  return read_stamp(guard, stamp);
}

std::unique_ptr<NativeCatalog> open_native_catalog(NativeCatalogStamp &stamp, int32_t &code) noexcept
{
  auto state = std::unique_ptr<NativeCatalog::State>(new (std::nothrow) NativeCatalog::State);
  if (!state) {
    code = OB_ALLOCATE_MEMORY_FAILED;
    return nullptr;
  }
  code = read_stamp(state->guard, stamp);
  std::unique_ptr<NativeCatalog> result;
  if (OB_SUCCESS == code) {
    result.reset(new (std::nothrow) NativeCatalog(std::move(state)));
    if (!result) {
      code = OB_ALLOCATE_MEMORY_FAILED;
    }
  }
  return result;
}

int32_t NativeCatalog::databases(rust::Vec<NativeDatabaseDefinition> &out) noexcept
{
  int ret = OB_SUCCESS;
  ObSEArray<const ObDatabaseSchema *, 16> databases;
  if (OB_FAIL(state_->guard.get_database_schemas_in_runtime(databases))) {
  } else {
    out.reserve(databases.count());
    for (const auto *database : databases) {
      if (nullptr == database) {
        return OB_ERR_UNEXPECTED;
      }
      out.push_back({database->get_database_id(), database->get_schema_version(),
          copy_name(database->get_database_name_str()), database->is_in_recyclebin()});
    }
  }
  return ret;
}

int32_t NativeCatalog::tables(uint64_t database_id, rust::Vec<NativeTableDefinition> &out) noexcept
{
  int ret = OB_SUCCESS;
  ObSEArray<const ObSimpleTableSchemaV2 *, 32> tables;
  if (OB_FAIL(state_->guard.get_table_schemas_in_database(database_id, tables))) {
  } else {
    out.reserve(tables.count());
    for (const auto *table : tables) {
      if (nullptr == table) {
        return OB_ERR_UNEXPECTED;
      }
      out.push_back({table->get_table_id(), table->get_schema_version(),
          copy_name(table->get_table_name_str()), table->is_user_table(), table->is_user_hidden_table(),
          table->is_in_recyclebin(), table->is_index_table()});
    }
  }
  return ret;
}

int32_t NativeCatalog::columns(uint64_t table_id, int64_t &materialized_version,
    rust::Vec<NativeColumnDefinition> &out) noexcept
{
  const ObTableSchema *table = nullptr;
  int ret = state_->guard.get_table_schema(table_id, table);
  if (OB_SUCC(ret) && nullptr == table) {
    ret = OB_TABLE_NOT_EXIST;
  }
  if (OB_SUCC(ret)) {
    materialized_version = table->get_schema_version();
    out.reserve(table->get_column_count());
    for (int64_t i = 0; i < table->get_column_count(); ++i) {
      const auto *column = table->get_column_schema_by_idx(i);
      if (nullptr == column) {
        return OB_ERR_UNEXPECTED;
      }
      NativeColumnType type = NativeColumnType::Other;
      switch (column->get_data_type()) {
        case ObInt32Type: type = NativeColumnType::Signed32; break;
        case ObIntType: type = NativeColumnType::Signed64; break;
        case ObVarcharType:
          if (column->get_collation_type() == CS_TYPE_BINARY) {
            type = NativeColumnType::Varbinary;
          }
          break;
        default: break;
      }
      const auto size = column->get_data_length();
      out.push_back({copy_name(column->get_column_name_str()), type,
          size > 0 ? static_cast<uint32_t>(size) : 0U, column->get_rowkey_position(),
          column->is_nullable(), column->is_user_visible_column(), column->is_generated_column()});
    }
  }
  return ret;
}

int32_t NativeCatalog::principal(uint64_t id, NativePrincipal &out) noexcept
{
  auto &guard = state_->guard;
  const ObUserInfo *user = nullptr;
  ObSEArray<const ObDBPriv *, 8> db_grants;
  ObSEArray<const ObTablePriv *, 8> table_grants;
  int ret = OB_SUCCESS;
  if (OB_FAIL(guard.get_user_info(id, user))) {
  } else if (nullptr == user) {
    out.found = false;
  } else if (OB_FAIL(guard.get_db_priv_with_user_id(id, db_grants))) {
  } else if (OB_FAIL(guard.get_table_priv_with_user_id(id, table_grants))) {
  } else {
    out.found = true;
    out.locked = user->get_is_locked();
    out.is_role = user->is_role();
    out.privileges = privilege_bits(user->get_priv_set());
    for (uint64_t role : user->get_role_id_array()) {
      out.roles.push_back(role);
    }
    out.grants.reserve(db_grants.count() + table_grants.count());
    for (const auto *grant : db_grants) {
      if (nullptr == grant) {
        return OB_ERR_UNEXPECTED;
      }
      out.grants.push_back({copy_name(grant->get_database_name_str()), {}, privilege_bits(grant->get_priv_set())});
    }
    for (const auto *grant : table_grants) {
      if (nullptr == grant) {
        return OB_ERR_UNEXPECTED;
      }
      out.grants.push_back({copy_name(grant->get_database_name_str()),
          copy_name(grant->get_table_name_str()), privilege_bits(grant->get_priv_set())});
    }
  }
  return ret;
}
} // namespace oceanbase::sql::binding
