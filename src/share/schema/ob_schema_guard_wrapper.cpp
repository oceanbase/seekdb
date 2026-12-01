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

#define USING_LOG_PREFIX SHARE_SCHEMA

#include "share/schema/ob_schema_guard_wrapper.h"
#include "share/schema/ob_multi_version_schema_service.h"

using namespace oceanbase::lib;
using namespace oceanbase::common;
using namespace oceanbase::share;
using namespace oceanbase::share::schema;

ObSchemaGuardWrapper::ObSchemaGuardWrapper(ObMultiVersionSchemaService *schema_service)
  : schema_service_(schema_service)
{}

ObSchemaGuardWrapper::~ObSchemaGuardWrapper() {}

int ObSchemaGuardWrapper::init()
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(schema_service_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_service_->get_runtime_schema_guard_with_version_in_inner_table(local_schema_guard_))) {
  }
  return ret;
}

int ObSchemaGuardWrapper::check_inner_stat_() const
{
  return local_schema_guard_.is_inited() ? OB_SUCCESS : OB_NOT_INIT;
}

int ObSchemaGuardWrapper::get_local_schema_version(int64_t &schema_version) const
{
  int ret = OB_SUCCESS;
  schema_version = OB_INVALID_VERSION;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(local_schema_guard_.get_schema_version(schema_version))) {
  }
  return ret;
}

int ObSchemaGuardWrapper::get_foreign_key_id(const uint64_t database_id,
                                             const ObString &foreign_key_name,
                                             uint64_t &foreign_key_id)
{
  int ret = OB_SUCCESS;
  foreign_key_id = OB_INVALID_ID;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(local_schema_guard_.get_foreign_key_id(
                database_id, foreign_key_name, foreign_key_id))) {
  }
  return ret;
}

int ObSchemaGuardWrapper::get_constraint_id(const uint64_t database_id,
                                            const ObString &constraint_name,
                                            uint64_t &constraint_id)
{
  int ret = OB_SUCCESS;
  constraint_id = OB_INVALID_ID;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(local_schema_guard_.get_constraint_id(
                database_id, constraint_name, constraint_id))) {
  }
  return ret;
}

int ObSchemaGuardWrapper::get_mock_fk_parent_table_id(
    const uint64_t database_id, const ObString &table_name,
    uint64_t &mock_fk_parent_table_id)
{
  int ret = OB_SUCCESS;
  mock_fk_parent_table_id = OB_INVALID_ID;
  if (OB_FAIL(check_inner_stat_())) {
  } else {
    const ObMockFKParentTableSchema *mock_fk_parent_table_ptr = NULL;
    if (OB_FAIL(local_schema_guard_.get_mock_fk_parent_table_schema_with_name(database_id, table_name, mock_fk_parent_table_ptr))) {
    } else if (OB_NOT_NULL(mock_fk_parent_table_ptr)) {
      mock_fk_parent_table_id = mock_fk_parent_table_ptr->get_table_id();
    }
  }
  return ret;
}

int ObSchemaGuardWrapper::get_mock_fk_parent_table_schema(
    const uint64_t mock_fk_parent_table_id,
    const ObMockFKParentTableSchema *&mock_fk_parent_table_schema)
{
  int ret = OB_SUCCESS;
  mock_fk_parent_table_schema = nullptr;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(local_schema_guard_.get_mock_fk_parent_table_schema_with_id(mock_fk_parent_table_id,
                mock_fk_parent_table_schema))) {
  }
  return ret;
}

int ObSchemaGuardWrapper::get_table_schema(const uint64_t table_id,
                                           const ObTableSchema *&table_schema)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(local_schema_guard_.get_table_schema( table_id, table_schema))) {
  }
  return ret;
}

int ObSchemaGuardWrapper::get_database_id(const common::ObString &database_name,
                                          uint64_t &database_id)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(local_schema_guard_.get_database_id(database_name, database_id))) {
  }
  return ret;
}

int ObSchemaGuardWrapper::get_database_schema(const uint64_t database_id,
                                              const ObDatabaseSchema *&database_schema)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(local_schema_guard_.get_database_schema( database_id, database_schema))) {
  }
  return ret;
}

int ObSchemaGuardWrapper::get_table_id(const uint64_t database_id,
                                       const uint64_t session_id,
                                       const ObString &table_name,
                                       uint64_t &table_id,
                                       ObTableType &table_type,
                                       int64_t &schema_version)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else {
    const ObSimpleTableSchemaV2 *table_schema = nullptr;
    local_schema_guard_.set_session_id(session_id);
    if (OB_FAIL(local_schema_guard_.get_simple_table_schema( database_id, table_name, false/*is_index*/, table_schema))) {
    } else if (OB_NOT_NULL(table_schema)) {
      table_id = table_schema->get_table_id();
      table_type = table_schema->get_table_type();
      schema_version = table_schema->get_schema_version();
    }
  }
  return ret;
}

#ifndef GET_OBJ_SCHEMA_VERSIONS
#define GET_OBJ_SCHEMA_VERSIONS(OBJECT_NAME, SCHEMA_TYPE) \
  int ObSchemaGuardWrapper::get_##OBJECT_NAME##_schema_versions(const common::ObIArray<uint64_t> &obj_ids, \
                                                                common::ObIArray<ObSchemaIdVersion> &versions) \
  { \
    int ret = OB_SUCCESS; \
    if (OB_FAIL(check_inner_stat_())) { \
      LOG_WARN("not init", KR(ret)); \
    } else { \
      int64_t version = OB_INVALID_VERSION; \
      ObSchemaIdVersion idversion; \
      for (int i = 0; OB_SUCC(ret) && i < obj_ids.count(); ++i) { \
        version = OB_INVALID_VERSION; \
        idversion.reset(); \
        if (OB_FAIL(local_schema_guard_.get_schema_version( SCHEMA_TYPE, obj_ids.at(i), version))) { \
          LOG_WARN("fail to get table schema versions", KR(ret), K(obj_ids)); \
        } else if (OB_FAIL(idversion.init(obj_ids.at(i), version))) { \
          LOG_WARN("fail to init idversion", KR(ret), K(obj_ids), K(version)); \
        } else if (OB_FAIL(versions.push_back(idversion))) { \
          LOG_WARN("fail to push back", KR(ret)); \
        } \
      } \
    } \
    return ret; \
  }

  GET_OBJ_SCHEMA_VERSIONS(table, TABLE_SCHEMA);
  GET_OBJ_SCHEMA_VERSIONS(mock_fk_parent_table, MOCK_FK_PARENT_TABLE_SCHEMA);
#undef GET_OBJ_SCHEMA_VERSIONS
#endif

int ObSchemaGuardWrapper::get_obj_privs(const uint64_t obj_id,
                                        const ObObjectType obj_type,
                                        common::ObIArray<ObObjPriv> &obj_privs)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else {
    ObArray<const ObObjPriv*> obj_privs_pointer;
    if (OB_FAIL(local_schema_guard_.get_obj_priv_with_obj_id(obj_id, static_cast<uint64_t>(obj_type), obj_privs_pointer, true /*reset flag*/))) {
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < obj_privs_pointer.count(); ++i) {
        if (OB_ISNULL(obj_privs_pointer.at(i))) {
          ret = OB_ERR_UNEXPECTED;
        } else if(OB_FAIL(obj_privs.push_back(*(obj_privs_pointer.at(i))))) {
        }
      }
    }
  }
  return ret;
}

int ObSchemaGuardWrapper::get_trigger_info(const uint64_t trigger_id,
                                           const ObTriggerInfo *&trigger_info)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(local_schema_guard_.get_trigger_info( trigger_id, trigger_info))) {
  }
  return ret;
}

int ObSchemaGuardWrapper::get_sys_variable_schema(const ObSysVariableSchema *&sys_var_schema)
{
  int ret = OB_SUCCESS;
  sys_var_schema = nullptr;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(local_schema_guard_.get_sys_variable_schema( sys_var_schema))) {
  }
    
  return ret;
}
