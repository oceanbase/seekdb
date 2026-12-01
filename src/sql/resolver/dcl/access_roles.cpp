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
#include "sql/resolver/dcl/ob_alter_user_role_stmt.h"
#include "sql/resolver/dcl/role_membership_stmt.h"
#include "sql/engine/ob_exec_context.h"
#include "sql/syntax.h"

namespace oceanbase::sql::access_control
{
using namespace common;
using namespace share::schema;
namespace
{
int role_sql_context(ObResolverParams &params, ObSqlCtx *&context)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(params.session_info_->get_cur_exec_ctx())
      || OB_ISNULL(context = params.session_info_->get_cur_exec_ctx()->get_sql_ctx())) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int resolve_role_membership(const peg::Node &node, ObResolverParams &params, ObStmt *&stmt)
{
  int ret = OB_SUCCESS;
  RoleMembershipStmt *changed = nullptr;
  if (OB_FAIL(create_resolved_statement(params, changed))) {
  } else {
    changed->set_stmt_type(node.kind() == peg::NodeKind::GrantRole ? stmt::T_GRANT_ROLE : stmt::T_REVOKE_ROLE);
    auto request = command::bind_role_membership(node, params);
    const auto status = request->role_membership_status();
    using Status = command::RoleMembershipStatus;
    switch (status) {
      case Status::Bound:
        break;
      case Status::CatalogError:
        ret = request->role_membership_code();
        break;
      case Status::UnknownAccount:
      case Status::WarnUnknown:
      case Status::Circular: {
        const auto detail = request->role_membership_diagnostic();
        const auto name = syntax_text(rust::Slice<const uint8_t>(detail.name.data(), detail.name.size()));
        const auto host = syntax_text(rust::Slice<const uint8_t>(detail.host.data(), detail.host.size()));
        if (status == Status::Circular) {
          const auto member = syntax_text(rust::Slice<const uint8_t>(detail.member_name.data(), detail.member_name.size()));
          const auto member_host = syntax_text(rust::Slice<const uint8_t>(detail.member_host.data(), detail.member_host.size()));
          ret = OB_ERR_CIRCULAR_ROLE_GRANT_DETECTED;
          LOG_USER_ERROR(OB_ERR_CIRCULAR_ROLE_GRANT_DETECTED, name.length(), name.ptr(), host.length(), host.ptr(),
              member.length(), member.ptr(), member_host.length(), member_host.ptr());
        } else {
          const bool warning = status == Status::WarnUnknown;
          ret = warning ? OB_SUCCESS : OB_ERR_UNKNOWN_AUTHID;
          LOG_USER(warning ? USER_WARN : USER_ERROR, OB_ERR_UNKNOWN_AUTHID,
              name.length(), name.ptr(), host.length(), host.ptr());
        }
        break;
      }
      case Status::EmptyRoles:
        ret = OB_INVALID_ARGUMENT;
        break;
      case Status::RoleListFull:
        ret = OB_HASH_FULL;
        break;
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
    if (OB_SUCC(ret)) {
      changed->set_request(std::move(request));
      stmt = changed;
    }
  }
  return ret;
}

int resolve_role_activation(const peg::Node &node, ObResolverParams &params, ObStmt *&stmt)
{
  int ret = OB_SUCCESS;
  RoleActivationStmt *changed = nullptr;
  if (OB_FAIL(create_resolved_statement(params, changed))) {
  } else {
    auto request = command::bind_role_activation(node, params);
    using Status = command::RoleActivationStatus;
    const auto detail = request->role_activation_diagnostic();
    const ObString name = syntax_text(rust::Slice<const uint8_t>(detail.name.data(), detail.name.size()));
    const ObString host = syntax_text(rust::Slice<const uint8_t>(detail.host.data(), detail.host.size()));
    switch (request->role_activation_status()) {
      case Status::Bound:
        changed->set_request(std::move(request));
        stmt = changed;
        break;
      case Status::CatalogError:
        ret = request->role_activation_code();
        break;
      case Status::UnknownAccount:
        ret = OB_ERR_UNKNOWN_AUTHID;
        LOG_USER_ERROR(OB_ERR_UNKNOWN_AUTHID, name.length(), name.ptr(), host.length(), host.ptr());
        break;
      case Status::MissingMember:
        ret = OB_USER_NOT_EXIST;
        LOG_USER_ERROR(OB_USER_NOT_EXIST, name.length(), name.ptr());
        break;
      case Status::MissingRole:
        ret = OB_ROLE_NOT_EXIST;
        LOG_USER_ERROR(OB_ROLE_NOT_EXIST, name.length(), name.ptr());
        break;
      case Status::MissingSessionRole:
        ret = OB_ERR_ROLE_NOT_GRANTED_OR_DOES_NOT_EXIST;
        LOG_USER_ERROR(OB_ERR_ROLE_NOT_GRANTED_OR_DOES_NOT_EXIST, name.length(), name.ptr());
        break;
      case Status::RoleNotGranted: {
        const ObString member = syntax_text(rust::Slice<const uint8_t>(detail.member_name.data(), detail.member_name.size()));
        const ObString member_host = syntax_text(rust::Slice<const uint8_t>(detail.member_host.data(), detail.member_host.size()));
        ret = OB_ERR_ROLE_NOT_GRANTED_TO;
        LOG_USER_ERROR(OB_ERR_ROLE_NOT_GRANTED_TO, name.length(), name.ptr(), host.length(), host.ptr(),
            member.length(), member.ptr(), member_host.length(), member_host.ptr());
        break;
      }
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
  }
  return ret;
}
}

int resolve_roles(const peg::Node &node, ObResolverParams &params, ObStmt *&stmt)
{
  int ret = OB_SUCCESS;
  switch (node.kind()) {
    case peg::NodeKind::GrantRole:
    case peg::NodeKind::RevokeRole:
      ret = resolve_role_membership(node, params, stmt);
      break;
    case peg::NodeKind::SetRole:
    case peg::NodeKind::SetDefaultRole:
    case peg::NodeKind::AlterUserDefaultRole:
      ret = resolve_role_activation(node, params, stmt);
      break;
    default: ret = OB_INVALID_ARGUMENT;
  }
  return ret;
}
}

namespace oceanbase::sql::command
{
using namespace common;
using namespace share::schema;

static RoleCatalogEntry role_entry(int code, const ObUserInfo *user,
    const ObString &name, const ObString &host, bool include_roles)
{
  RoleCatalogEntry entry{};
  if (code == OB_USER_NOT_EXIST) {
    entry.state = RoleCatalogState::Missing;
  } else if (code != OB_SUCCESS) {
    entry.code = code;
  } else if (user == nullptr) {
    entry.state = RoleCatalogState::Empty;
  } else {
    entry.state = RoleCatalogState::Found;
    entry.id = user->get_user_id();
    if (include_roles) {
      for (int64_t i = 0; i < user->get_role_id_array().count(); ++i) {
        entry.granted.push_back(user->get_role_id_array().at(i));
      }
    }
  }
  if (entry.code == OB_SUCCESS) {
    for (const auto byte : sql_bytes(name)) {
      entry.name.push_back(byte);
    }
    for (const auto byte : sql_bytes(host)) {
      entry.host.push_back(byte);
    }
  }
  return entry;
}

uint64_t role_activation_actor(const ObResolverParams &ctx) noexcept
{
  return ctx.session_info_->get_priv_user_id();
}

RoleCatalogEntry read_role_session_member(const ObResolverParams &ctx) noexcept
{
  const ObUserInfo *user = nullptr;
  const int code = ctx.schema_checker_->get_user_info(role_activation_actor(ctx), user);
  return role_entry(code, user, ctx.session_info_->get_user_name(), ctx.session_info_->get_host_name(), true);
}

RoleCatalogEntry lookup_default_role_member(ObResolverParams &ctx, const peg::Node &spec,
    bool alter_user) noexcept
{
  int ret = OB_SUCCESS;
  ObString name;
  ObString host;
  const ObUserInfo *user = nullptr;
  if (alter_user) {
    OZ(access_control::resolve_account(spec, ctx, access_control::AccountNameMode::Verbatim, name, host));
  } else {
    OZ(access_control::resolve_dropped_account(spec, ctx, false, name, host));
  }
  if (OB_SUCC(ret)) {
    ret = ctx.schema_checker_->get_user_info(name, host, user);
    if (OB_SUCC(ret) && user != nullptr) {
      name = user->get_user_name_str();
      host = user->get_host_name_str();
    }
  }
  if (!alter_user && user == nullptr) {
    ret = OB_USER_NOT_EXIST;
  }
  return role_entry(ret, user, name, host, true);
}

RoleCatalogEntry lookup_activation_role(ObResolverParams &ctx, const peg::Node &spec) noexcept
{
  int ret = OB_SUCCESS;
  ObString name;
  ObString host;
  const ObUserInfo *role = nullptr;
  if (OB_FAIL(access_control::resolve_role_account(spec, ctx, name, host))) {
    RoleCatalogEntry failure{};
    failure.code = ret;
    return failure;
  }
  ret = ctx.schema_checker_->get_user_info(name, host, role);
  return role_entry(ret, role, name, host, false);
}

int32_t check_default_role_authorization(ObResolverParams &ctx, bool external) noexcept
{
  int ret = OB_SUCCESS;
  ObSqlCtx *sql = nullptr;
  OZ(access_control::role_sql_context(ctx, sql));
  if (external) {
    OZ(ctx.schema_checker_->check_set_default_role_priv(*sql));
  }
  return ret;
}

RoleCatalogEntry resolve_membership_member(ObResolverParams &ctx, const peg::Node &spec) noexcept
{
  int ret = OB_SUCCESS;
  ObString name;
  ObString host;
  OZ(access_control::resolve_account(spec, ctx, access_control::AccountNameMode::Verbatim, name, host));
  OZ(access_control::check_plugin(spec, ctx, true));
  auto entry = role_entry(OB_SUCCESS, nullptr, name, host, false);
  entry.code = ret;
  return entry;
}

MembershipMemberFact lookup_membership_member(ObResolverParams &ctx, AccountLookup name, bool revoke) noexcept
{
  const ObString user_name = syntax_text(name.name);
  const ObString host_name = syntax_text(name.host);
  MembershipMemberFact result{};
  const ObUserInfo *user = nullptr;
  if (!revoke) {
    ctx.schema_checker_->get_user_info(user_name, host_name, user);
    if (user != nullptr) {
      result.id = user->get_user_id();
      result.found = true;
    }
  } else {
    int ret = ctx.schema_checker_->get_user_id(user_name, host_name, result.id);
    if (ret != OB_USER_NOT_EXIST) {
      OZ(access_control::check_reserved_account(ctx, result.id));
      OZ(ctx.schema_checker_->get_user_info(result.id, user));
      if (OB_SUCC(ret) && user == nullptr) {
        ret = OB_ERR_UNEXPECTED;
      }
      result.code = ret;
      result.found = OB_SUCC(ret);
    }
  }
  return result;
}

RoleCatalogEntry lookup_membership_role(ObResolverParams &ctx, const peg::Node &spec) noexcept
{
  int ret = OB_SUCCESS;
  ObString name;
  ObString host;
  const ObUserInfo *role = nullptr;
  OZ(access_control::resolve_role_account(spec, ctx, name, host));
  OZ(ctx.schema_checker_->get_user_info(name, host, role));
  return role_entry(role == nullptr ? OB_USER_NOT_EXIST : ret, role, name, host, false);
}

size_t revoke_role_limit() noexcept
{
  return MAX_ENABLED_ROLES;
}

int32_t require_membership_context(ObResolverParams &ctx) noexcept
{
  ObSqlCtx *sql = nullptr;
  return access_control::role_sql_context(ctx, sql);
}

int32_t authorize_role_membership(ObResolverParams &ctx, rust::Slice<const uint64_t> roles) noexcept
{
  int ret = OB_SUCCESS;
  ObSqlCtx *sql = nullptr;
  ObSEArray<uint64_t, 4> ids;
  OZ(access_control::role_sql_context(ctx, sql));
  for (const auto role : roles) {
    if (OB_FAIL(ret) || OB_FAIL(ids.push_back(role))) {
      break;
    }
  }
  OZ(ctx.schema_checker_->check_mysql_grant_role_priv(*sql, ids));
  return ret;
}
}
