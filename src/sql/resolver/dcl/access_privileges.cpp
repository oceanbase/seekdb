/*
 * Copyright (c) 2026 OceanBase.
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

#define USING_LOG_PREFIX SQL_RESV

#include "sql/resolver/dcl/access_control_common.h"
#include "sql/resolver/dcl/access_privilege_stmt.h"
#include "sql/ob_sql_utils.h"
#include "sql/syntax.h"
#include "share/schema/ob_table_schema.h"

namespace oceanbase::sql::access_control
{
using namespace common;
using namespace share::schema;
namespace
{
int normalize_target(ObResolverParams &params, ObString &database, ObString &object)
{
  int ret = OB_SUCCESS;
  ObNameCaseMode mode = OB_NAME_CASE_INVALID;
  ObCollationType collation = CS_TYPE_INVALID;
  if (OB_FAIL(params.session_info_->get_name_case_mode(mode))) {
  } else if (OB_FAIL(params.session_info_->get_collation_connection(collation))) {
  } else {
    const bool preserve_case = mode != OB_LOWERCASE_AND_INSENSITIVE;
    if (!database.empty()) {
      OZ (ObSQLUtils::check_and_convert_db_name(collation, preserve_case, database));
    }
    if (!object.empty()) {
      OZ (ObSQLUtils::check_and_convert_table_name(collation, preserve_case, object));
    }
    if (OB_SUCC(ret) && !database.empty()) {
      OZ (ObSQLUtils::cvt_db_name_to_org(*params.schema_checker_->get_schema_guard(),
                                       params.session_info_, database, params.allocator_));
    }
  }
  return ret;
}

int check_revoke_all_privilege(ObResolverParams &params)
{
  int ret = OB_SUCCESS;
  ObSessionPrivInfo session_priv;
  ObArenaAllocator allocator;
  ObStmtNeedPrivs needed(allocator);
  ObNeedPriv privilege("mysql", "", OB_PRIV_DB_LEVEL, OB_PRIV_UPDATE, false);
  OZ (needed.need_privs_.init(1));
  OZ (needed.need_privs_.push_back(privilege));
  params.session_info_->get_session_priv_info(session_priv);
  const auto &roles = params.session_info_->get_enable_role_array();
  if (OB_SUCC(ret) && OB_FAIL(params.schema_checker_->check_priv(session_priv, roles, needed))) {
    needed.need_privs_.at(0) = ObNeedPriv("", "", OB_PRIV_USER_LEVEL, OB_PRIV_CREATE_USER, false);
    ret = params.schema_checker_->check_priv(session_priv, roles, needed);
  }
  return ret;
}
} // namespace

int resolve_privileges(const peg::Node &node, ObResolverParams &params, ObStmt *&stmt)
{
  int ret = OB_SUCCESS;
  PrivilegeChangeStmt *changed = nullptr;
  if (OB_FAIL(create_resolved_statement(params, changed))) {
  } else {
    auto request = command::bind_privilege_change(node, params, OB_MAX_USER_NAME_LENGTH);
    using Status = command::PrivilegeBindStatus;
    const auto status = request->privilege_bind_status();
    switch (status) {
      case Status::Grant:
      case Status::Revoke:
        break;
      case Status::CatalogError:
        ret = request->privilege_bind_code();
        break;
      case Status::QualifiedWildcard:
        ret = OB_ERR_PARSE_SQL;
        break;
      case Status::InvalidPrivilege:
        ret = OB_ERR_PARSER_SYNTAX;
        break;
      case Status::DbScope:
        ret = OB_ERR_PRIV_USAGE;
        break;
      case Status::ObjectScope:
        ret = OB_ILLEGAL_GRANT_FOR_TABLE;
        break;
      case Status::InvalidHash:
        ret = OB_ERR_PASSWORD_FORMAT;
        LOG_WARN("invalid password hash format", K(ret));
        break;
      case Status::RevokeRootGlobally:
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "Revoke privilege from root at global level");
        break;
      case Status::MissingTable:
      case Status::LongName:
      case Status::EmptyName:
      case Status::UnknownRevokeMember:
      case Status::RevokeWarning: {
        const auto detail = request->privilege_error_detail();
        const auto first = syntax_text(rust::Slice<const uint8_t>(detail.database.data(), detail.database.size()));
        const auto name = syntax_text(rust::Slice<const uint8_t>(detail.name.data(), detail.name.size()));
        if (status == Status::MissingTable) {
          ObCStringHelper helper;
          ret = OB_TABLE_NOT_EXIST;
          LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(first), helper.convert(name));
        } else if (status == Status::LongName) {
          ret = OB_WRONG_USER_NAME_LENGTH;
          LOG_USER_ERROR(OB_WRONG_USER_NAME_LENGTH, name.length(), name.ptr());
        } else if (status == Status::EmptyName) {
          ret = OB_CANNOT_USER;
          LOG_USER_ERROR(OB_CANNOT_USER, 5, "GRANT", name.length(), name.ptr());
        } else {
          const bool warning = status == Status::RevokeWarning;
          ret = warning ? OB_SUCCESS : OB_USER_NOT_EXIST;
          LOG_USER(warning ? USER_WARN : USER_ERROR, OB_ERR_UNKNOWN_AUTHID,
              name.length(), name.ptr(), first.length(), first.ptr());
        }
        break;
      }
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
    if (OB_SUCC(ret)) {
      changed->set_stmt_type(status == Status::Grant ? stmt::T_GRANT : stmt::T_REVOKE);
      changed->set_request(std::move(request));
      stmt = changed;
    }
  }
  return ret;
}
} // namespace oceanbase::sql::access_control

namespace oceanbase::sql::command
{
using namespace common;
using namespace share::schema;

static AccessNameFact privilege_names(int code, const ObString &database, const ObString &name)
{
  AccessNameFact result{};
  result.code = code;
  if (code == OB_SUCCESS) {
    for (const auto byte : sql_bytes(database)) {
      result.database.push_back(byte);
    }
    for (const auto byte : sql_bytes(name)) {
      result.name.push_back(byte);
    }
  }
  return result;
}

AccessCatalogOptions access_catalog_options(const ObResolverParams &ctx) noexcept
{
  AccessCatalogOptions result{};
  for (const auto byte : sql_bytes(ctx.session_info_->get_user_name())) {
    result.name.push_back(byte);
  }
  result.may_create_implicitly = !is_no_auto_create_user(ctx.session_info_->get_sql_mode());
  result.allow_missing_table = ctx.is_restore_ || ctx.is_ddl_from_primary_;
  return result;
}

AccessNameFact select_privilege_names(ObResolverParams &ctx, AccessScope scope, bool explicit_db,
    rust::Slice<const uint8_t> database_arg, rust::Slice<const uint8_t> object_arg) noexcept
{
  int ret = OB_SUCCESS;
  ObString database;
  ObString object;
  auto *guard = ctx.schema_checker_->get_schema_guard();
  if (OB_ISNULL(guard)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (scope != AccessScope::Global) {
    if (explicit_db) {
      OZ(access_control::copy_text(database_arg, ctx, database));
      OZ(ObSQLUtils::cvt_db_name_to_org(*guard, ctx.session_info_, database, ctx.allocator_));
    } else if (ctx.session_info_->get_database_name().empty()) {
      ret = OB_ERR_NO_DB_SELECTED;
    } else {
      OZ(ob_write_string(*ctx.allocator_, ctx.session_info_->get_database_name(), database));
    }
    if (scope == AccessScope::Table || scope == AccessScope::Routine) {
      OZ(access_control::copy_text(object_arg, ctx, object));
      if (OB_SUCC(ret) && object.empty()) {
        ret = OB_WRONG_TABLE_NAME;
        LOG_USER_ERROR(OB_WRONG_TABLE_NAME, object.length(), object.ptr());
      }
    }
    if (OB_SUCC(ret) && database.empty()) {
      ret = OB_WRONG_DB_NAME;
      LOG_USER_ERROR(OB_WRONG_DB_NAME, database.length(), database.ptr());
    }
  }
  return privilege_names(ret, database, object);
}

AccessNameFact normalize_privilege_names(ObResolverParams &ctx, rust::Slice<const uint8_t> database_arg,
    rust::Slice<const uint8_t> object_arg) noexcept
{
  int ret = OB_SUCCESS;
  ObString database;
  ObString object;
  OZ(access_control::copy_text(database_arg, ctx, database));
  OZ(access_control::copy_text(object_arg, ctx, object));
  OZ(access_control::normalize_target(ctx, database, object));
  return privilege_names(ret, database, object);
}

AccessObjectFact lookup_privilege_object(ObResolverParams &ctx, peg::PrivilegeObject kind,
    rust::Slice<const uint8_t> database_arg, rust::Slice<const uint8_t> object_arg, bool granting) noexcept
{
  int ret = OB_SUCCESS;
  AccessObjectFact result{};
  result.kind = AccessObject::Invalid;
  result.id = OB_INVALID_ID;
  const ObString database = syntax_text(database_arg);
  const ObString object = syntax_text(object_arg);
  if (kind == peg::PrivilegeObject::Table) {
    const ObTableSchema *table = nullptr;
    if (OB_FAIL(ctx.schema_checker_->get_table_schema(database, object, false, table))) {
      if (ret == OB_TABLE_NOT_EXIST && !granting) {
        ret = OB_SUCCESS;
      }
    } else if (table != nullptr) {
      result.kind = table->is_index_table() ? AccessObject::Index : AccessObject::Table;
      result.id = table->get_table_id();
    }
  } else if (kind == peg::PrivilegeObject::Procedure || kind == peg::PrivilegeObject::Function) {
    result.kind = kind == peg::PrivilegeObject::Procedure ? AccessObject::Procedure : AccessObject::Function;
    uint64_t id = 0;
    bool procedure = false;
    if (OB_FAIL(ctx.schema_checker_->get_routine_id(database, object, id, procedure))) {
      if (ret == OB_ERR_SP_DOES_NOT_EXIST && !granting) {
        ret = OB_SUCCESS;
      }
    } else {
      result.kind = procedure ? AccessObject::Procedure : AccessObject::Function;
      result.id = id;
    }
  } else if (database.empty() || object.empty()) {
    result.kind = AccessObject::Wildcard;
  }
  result.code = ret;
  return result;
}

int32_t check_privilege_table(ObResolverParams &ctx, rust::Slice<const uint8_t> database,
    rust::Slice<const uint8_t> name, bool &exists) noexcept
{
  return ctx.schema_checker_->check_table_exists(syntax_text(database), syntax_text(name), false, false, exists);
}

AccessMemberFact lookup_revocable_member(ObResolverParams &ctx, AccountLookup account) noexcept
{
  AccessMemberFact result{};
  result.code = ctx.schema_checker_->get_user_id(syntax_text(account.name), syntax_text(account.host), result.id);
  result.found = result.code == OB_SUCCESS;
  result.root = result.found && is_root_user(result.id);
  if (result.code == OB_USER_NOT_EXIST) {
    result.code = OB_SUCCESS;
  }
  return result;
}

int32_t check_revocable_member(ObResolverParams &ctx, uint64_t id) noexcept
{
  return access_control::check_reserved_account(ctx, id);
}

int32_t check_revoke_all_authorization(ObResolverParams &ctx) noexcept
{
  return access_control::check_revoke_all_privilege(ctx);
}
} // namespace oceanbase::sql::command
