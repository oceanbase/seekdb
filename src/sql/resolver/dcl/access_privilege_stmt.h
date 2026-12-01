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

#include "rust/sql_command.h"
#include "share/ob_rpc_struct.h"
#include "sql/resolver/ddl/command_stmt.h"

namespace oceanbase::sql
{
inline share::schema::ObPrivLevel access_privilege_level(command::AccessScope scope)
{
  using namespace share::schema;
  switch (scope) {
    case command::AccessScope::Global: return OB_PRIV_USER_LEVEL;
    case command::AccessScope::Database: return OB_PRIV_DB_LEVEL;
    case command::AccessScope::Table: return OB_PRIV_TABLE_LEVEL;
    case command::AccessScope::Routine: return OB_PRIV_ROUTINE_LEVEL;
  }
  return OB_PRIV_INVALID_LEVEL;
}

inline share::schema::ObObjectType access_privilege_object(command::AccessObject kind)
{
  using share::schema::ObObjectType;
  switch (kind) {
    case command::AccessObject::Invalid: return ObObjectType::INVALID;
    case command::AccessObject::Wildcard: return ObObjectType::MAX_TYPE;
    case command::AccessObject::Table: return ObObjectType::TABLE;
    case command::AccessObject::Index: return ObObjectType::INDEX;
    case command::AccessObject::Procedure: return ObObjectType::PROCEDURE;
    case command::AccessObject::Function: return ObObjectType::FUNCTION;
  }
  return ObObjectType::INVALID;
}

class PrivilegeChangeStmt final : public DdlCommandStmt<command::PrivilegeChangeBinding, obcall::ObGrantArg>
{
public:
  command::DispatchRoute dispatch_route() const override { return command::DispatchRoute::PrivilegeChange; }
  PrivilegeChangeStmt() : DdlCommandStmt(stmt::T_GRANT) {}
  obcall::ObDDLArg &get_ddl_arg() override
  {
    return get_stmt_type() == stmt::T_GRANT ? DdlCommandStmt::get_ddl_arg() : revoke_;
  }
private:
  obcall::ObDDLArg revoke_;
};
} // namespace oceanbase::sql
