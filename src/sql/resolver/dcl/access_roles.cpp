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
#include "sql/resolver/dcl/ob_grant_stmt.h"
#include "sql/resolver/dcl/ob_revoke_stmt.h"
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

int resolve_grant_roles(const peg::Node &node, ObResolverParams &params, ObStmt *&stmt)
{
  int ret = OB_SUCCESS;
  ObGrantStmt *granted = nullptr;
  OZ (create_resolved_statement(params, granted));
  if (OB_SUCC(ret)) {
    granted->set_stmt_type(stmt::T_GRANT_ROLE);
    auto &args = static_cast<obcall::ObGrantArg &>(granted->get_ddl_arg());
    ObSArray<ObString> names;
    ObSArray<ObString> hosts;
    ObArray<uint64_t> grantees;
    ObSEArray<uint64_t, 4> roles;
    for (const auto &account : peg::access_accounts(node)) {
      if (OB_FAIL(ret)) { break; }
      ObString name;
      ObString host;
      OZ (resolve_account(account, params, AccountNameMode::Verbatim, name, host));
      OZ (check_plugin(account, params, true));
      OZ (names.push_back(name));
      OZ (hosts.push_back(host));
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < names.count(); ++i) {
      const ObUserInfo *user = nullptr;
      const ObString &name = names.at(i);
      const ObString &host = hosts.at(i);
      OZ (params.schema_checker_->get_user_info(name, host, user));
      if (ret == OB_USER_NOT_EXIST || user == nullptr) {
        ret = OB_ERR_UNKNOWN_AUTHID;
        LOG_USER_ERROR(OB_ERR_UNKNOWN_AUTHID, name.length(), name.ptr(), host.length(), host.ptr());
      }
      if (OB_SUCC(ret) && !has_exist_in_array(grantees, user->get_user_id())) {
        if (args.roles_.empty()) {
          OZ (args.roles_.push_back(name));
          OZ (args.roles_.push_back(host));
        } else {
          OZ (args.remain_roles_.push_back(name));
          OZ (args.remain_roles_.push_back(host));
        }
        OZ (grantees.push_back(user->get_user_id()));
        OZ (granted->add_grantee(name));
      }
    }
    ObSqlCtx *context = nullptr;
    OZ (role_sql_context(params, context));
    for (const auto &account : peg::access_roles(node)) {
      if (OB_FAIL(ret)) { break; }
      ObString name;
      ObString host;
      const ObUserInfo *role = nullptr;
      OZ (resolve_role_account(account, params, name, host));
      OZ (params.schema_checker_->get_user_info(name, host, role));
      if (ret == OB_USER_NOT_EXIST || role == nullptr) {
        ret = OB_ERR_UNKNOWN_AUTHID;
        LOG_USER_ERROR(OB_ERR_UNKNOWN_AUTHID, name.length(), name.ptr(), host.length(), host.ptr());
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < names.count(); ++i) {
        if (names.at(i) == name && hosts.at(i) == host) {
          ret = OB_ERR_CIRCULAR_ROLE_GRANT_DETECTED;
          LOG_USER_ERROR(OB_ERR_CIRCULAR_ROLE_GRANT_DETECTED,
                         name.length(), name.ptr(), host.length(), host.ptr(),
                         names.at(i).length(), names.at(i).ptr(), hosts.at(i).length(), hosts.at(i).ptr());
        }
      }
      if (OB_SUCC(ret) && !has_exist_in_array(roles, role->get_user_id())) {
        OZ (roles.push_back(role->get_user_id()));
        OZ (args.roles_.push_back(name));
        OZ (args.roles_.push_back(host));
      }
    }
    if (OB_SUCC(ret)) {
      granted->set_option(peg::access_options(node).admin_option ? ADMIN_OPTION : NO_OPTION);
      OZ (params.schema_checker_->check_mysql_grant_role_priv(*context, roles));
    }
  }
  if (OB_SUCC(ret)) { stmt = granted; }
  return ret;
}

int resolve_revoke_roles(const peg::Node &node, ObResolverParams &params, ObStmt *&stmt)
{
  int ret = OB_SUCCESS;
  bool ignore_error = false;
  ObRevokeStmt *revoked = nullptr;
  const auto options = peg::access_options(node);
  OZ (create_resolved_statement(params, revoked));
  if (OB_SUCC(ret)) {
    revoked->set_stmt_type(stmt::T_REVOKE_ROLE);
    ObSEArray<uint64_t, 4> roles;
    for (const auto &account : peg::access_roles(node)) {
      if (OB_FAIL(ret)) { break; }
      ObString name;
      ObString host;
      const ObUserInfo *role = nullptr;
      OZ (resolve_role_account(account, params, name, host));
      OZ (params.schema_checker_->get_user_info(name, host, role));
      if (ret == OB_USER_NOT_EXIST || role == nullptr) {
        ret = OB_ERR_UNKNOWN_AUTHID;
        ignore_error = options.if_exists;
        LOG_USER(ignore_error ? USER_WARN : USER_ERROR, OB_ERR_UNKNOWN_AUTHID,
                 name.length(), name.ptr(), host.length(), host.ptr());
      } else if (OB_FAIL(revoked->add_role(role->get_user_id()))) {
        if (ret == OB_PRIV_DUP) { ret = OB_SUCCESS; }
      } else {
        OZ (roles.push_back(role->get_user_id()));
      }
    }
    ObSqlCtx *context = nullptr;
    OZ (role_sql_context(params, context));
    OZ (params.schema_checker_->check_mysql_grant_role_priv(*context, roles));
    // Resolve every grantee spelling before looking up any of their schema IDs.
    ObSArray<ObString> names;
    ObSArray<ObString> hosts;
    for (const auto &account : peg::access_accounts(node)) {
      if (OB_FAIL(ret)) { break; }
      ObString name;
      ObString host;
      OZ (resolve_account(account, params, AccountNameMode::Verbatim, name, host));
      OZ (check_plugin(account, params, true));
      OZ (names.push_back(name));
      OZ (hosts.push_back(host));
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < names.count(); ++i) {
      const ObString &name = names.at(i);
      const ObString &host = hosts.at(i);
      uint64_t user_id = OB_INVALID_ID;
      const ObUserInfo *user = nullptr;
      if (OB_FAIL(params.schema_checker_->get_user_id(name, host, user_id))) {
        if (ret == OB_USER_NOT_EXIST) {
          ret = OB_ERR_UNKNOWN_AUTHID;
          ignore_error = options.ignore_unknown_user;
          LOG_USER(ignore_error ? USER_WARN : USER_ERROR, OB_ERR_UNKNOWN_AUTHID,
                   name.length(), name.ptr(), host.length(), host.ptr());
        }
      } else {
        OZ (check_reserved_account(params, user_id));
      }
      OZ (revoked->add_grantee(name));
      OZ (params.schema_checker_->get_user_info(user_id, user));
      OZ (revoked->add_user(user_id));
      if (OB_SUCC(ret) && OB_ISNULL(user)) { ret = OB_ERR_UNEXPECTED; }
    }
    if (OB_SUCC(ret)) {
      if (revoked->get_roles().empty()) {
        ret = OB_INVALID_ARGUMENT;
      } else {
        revoked->set_grant_level(OB_PRIV_USER_LEVEL);
      }
    }
  }
  if (OB_FAIL(ret) && ignore_error) {
    revoked->set_has_warning();
    ret = OB_SUCCESS;
  }
  if (OB_SUCC(ret)) { stmt = revoked; }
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
    case peg::NodeKind::GrantRole: ret = resolve_grant_roles(node, params, stmt); break;
    case peg::NodeKind::RevokeRole: ret = resolve_revoke_roles(node, params, stmt); break;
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
}
