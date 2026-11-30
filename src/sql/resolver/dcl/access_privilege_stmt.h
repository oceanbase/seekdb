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

#pragma once

#include "lib/string/ob_strings.h"
#include "share/ob_priv_common.h"
#include "share/schema/ob_priv_type.h"
#include "share/schema/ob_schema_struct.h"
#include "sql/resolver/ddl/ob_ddl_stmt.h"

namespace oceanbase
{
namespace sql
{

class AccessPrivilegeStmt : public ObDDLStmt
{
public:
  void set_priv_set(ObPrivSet priv_set) { priv_set_ = priv_set; }
  ObPrivSet get_priv_set() const { return priv_set_; }
  void set_grant_level(share::schema::ObPrivLevel level) { grant_level_ = level; }
  share::schema::ObPrivLevel get_grant_level() const { return grant_level_; }
  void set_object_type(share::schema::ObObjectType type) { object_type_ = type; }
  share::schema::ObObjectType get_object_type() const { return object_type_; }

  int set_database_name(const common::ObString &database)
  {
    database_ = database;
    return common::OB_SUCCESS;
  }

  int set_table_name(const common::ObString &table)
  {
    table_ = table;
    return common::OB_SUCCESS;
  }

  const common::ObString &get_database_name() const { return database_; }
  const common::ObString &get_table_name() const { return table_; }
  int add_grantee(const common::ObString &grantee) { return grantees_.add_string(grantee); }
  const common::ObStrings &get_grantees() const { return grantees_; }
  const share::ObRawPrivArray &get_priv_array() const { return sys_priv_array_; }
  const share::ObRawObjPrivArray &get_obj_priv_array() const { return obj_priv_array_; }
  void set_table_schema_version(int64_t schema_version) { table_schema_version_ = schema_version; }
  int64_t get_table_schema_version() { return table_schema_version_; }

protected:
  explicit AccessPrivilegeStmt(common::ObIAllocator *name_pool)
    : ObDDLStmt(name_pool, stmt::T_GRANT)
  {}

private:
  ObPrivSet priv_set_ = 0;
  share::schema::ObPrivLevel grant_level_ = share::schema::OB_PRIV_INVALID_LEVEL;
  common::ObString database_;
  common::ObString table_;
  common::ObStrings grantees_;
  share::schema::ObObjectType object_type_ = share::schema::ObObjectType::INVALID;

  share::ObRawPrivArray sys_priv_array_;
  share::ObRawObjPrivArray obj_priv_array_;
  int64_t table_schema_version_ = 0;
};

}  // namespace sql
}  // namespace oceanbase
