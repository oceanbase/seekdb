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

#include <algorithm>

#include "sql/resolver/dcl/access_control_resolver.h"
#include "sql/resolver/dcl/access_control_common.h"
#include "sql/resolver/dcl/ob_create_user_stmt.h"
#include "sql/resolver/dcl/account_management_stmt.h"
#include "sql/resolver/dcl/account_lock_stmt.h"
#include "sql/resolver/dcl/ob_set_password_stmt.h"
#include "sql/engine/expr/ob_expr_validate_password_strength.h"
#include "sql/ob_sql_utils.h"

namespace oceanbase::sql
{
using namespace common;
using namespace share;
using namespace share::schema;
namespace command
{
namespace
{
rust::Vec<uint8_t> copy_account_bytes(const ObString &text)
{
  rust::Vec<uint8_t> bytes;
  bytes.reserve(text.length());
  for (const uint8_t byte : sql_bytes(text)) {
    bytes.push_back(byte);
  }
  return bytes;
}

CatalogAccountKind classify_catalog_account(uint64_t id)
{
  if (id == OB_INVALID_ID) {
    return CatalogAccountKind::Invalid;
  } else if (id == OB_SYS_USER_ID) {
    return CatalogAccountKind::System;
  } else if (is_inner_user_or_role(id)) {
    return CatalogAccountKind::Reserved;
  } else {
    return CatalogAccountKind::Ordinary;
  }
}
} // namespace

MutationAccountSnapshot read_mutation_accounts(const ObResolverParams &ctx,
    rust::Slice<const MutationAccountInput> accounts, AccountMutationMode mode) noexcept
{
  const uint64_t actor = ctx.session_info_->get_priv_user_id();
  MutationAccountSnapshot snapshot;
  snapshot.actor_is_system = actor == OB_SYS_USER_ID;
  snapshot.actor_is_valid = actor != OB_INVALID_ID;
  snapshot.inner_session = ctx.session_info_->is_inner();
  snapshot.accounts.reserve(accounts.size());
  for (size_t i = 0; i < accounts.size(); ++i) {
    const auto &input = accounts[i];
    MutationAccountRecord entry;
    entry.kind = CatalogAccountKind::Missing;
    ObString name = syntax_text(input.account.name);
    ObString host = syntax_text(input.account.host);
    int ret = OB_SUCCESS;
    if (input.account.current) {
      const ObUserInfo *current = nullptr;
      if (OB_FAIL(ctx.schema_checker_->get_user_info(actor, current))) {
      } else if (current == nullptr) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        name = current->get_user_name_str();
        host = current->get_host_name_str();
      }
    } else if (input.string_form && mode != AccountMutationMode::Rename) {
      ObString text;
      if (OB_FAIL(ob_write_string(*ctx.allocator_, name, text))) {
      } else if (OB_FAIL(ObSQLUtils::convert_sql_text_to_schema_for_storing(
          *ctx.allocator_, ctx.session_info_->get_dtc_params(), text))) {
      } else {
        name = text;
      }
    }
    entry.identity_code = ret;
    if (OB_SUCC(ret)) {
      entry.name = copy_account_bytes(name);
      entry.host = copy_account_bytes(host);
      entry.reserved_restore_name = name.case_compare(OB_RESTORE_USER_NAME) == 0;
      if (mode == AccountMutationMode::Drop) {
        const ObUserInfo *user = nullptr;
        if (OB_FAIL(ctx.schema_checker_->get_user_info(name, host, user))) {
          if (ret == OB_USER_NOT_EXIST) {
            ret = OB_SUCCESS;
          }
        } else if (user == nullptr) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          entry.kind = classify_catalog_account(user->get_user_id());
        }
      } else if (mode == AccountMutationMode::Rename && i % 2 == 0 && !name.empty() && snapshot.actor_is_valid) {
        uint64_t id = OB_INVALID_ID;
        if (OB_FAIL(ctx.schema_checker_->get_user_id(name, host, id))) {
          if (ret == OB_USER_NOT_EXIST) {
            ret = OB_SUCCESS;
          }
        } else {
          entry.kind = classify_catalog_account(id);
        }
      }
      entry.catalog_code = ret;
    }
    snapshot.accounts.push_back(std::move(entry));
  }
  return snapshot;
}

AccountCatalogSnapshot read_account_catalog(const ObResolverParams &ctx,
    rust::Slice<const AccountLookup> accounts) noexcept
{
  const uint64_t actor = ctx.session_info_->get_priv_user_id();
  AccountCatalogSnapshot snapshot;
  snapshot.actor_is_system = actor == OB_SYS_USER_ID;
  snapshot.entries.reserve(accounts.size());
  for (const auto &account : accounts) {
    int ret = OB_SUCCESS;
    uint64_t user_id = OB_INVALID_ID;
    AccountCatalogEntry entry;
    ObString name = syntax_text(account.name);
    ObString host = syntax_text(account.host);
    if (account.current) {
      const ObUserInfo *current = nullptr;
      if (OB_FAIL(ctx.schema_checker_->get_user_info(actor, current))) {
      } else if (OB_ISNULL(current)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        name = current->get_user_name_str();
        host = current->get_host_name_str();
        for (auto byte : sql_bytes(name)) {
          entry.current_name.push_back(byte);
        }
        for (auto byte : sql_bytes(host)) {
          entry.current_host.push_back(byte);
        }
      }
    }
    if (OB_FAIL(ret)) {
    } else if (name.empty()) {
      // The Rust binder reports the empty identifier with its host.
    } else if (actor == OB_INVALID_ID) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ctx.schema_checker_->get_user_id(name, host, user_id))) {
      if (ret == OB_USER_NOT_EXIST) {
        ret = OB_SUCCESS;
      }
    } else if (user_id == OB_INVALID_ID) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      entry.system = user_id == OB_SYS_USER_ID;
    }
    entry.service_code = ret;
    snapshot.entries.push_back(std::move(entry));
  }
  return snapshot;
}
UserIdentityFact resolve_login_account(ObResolverParams &ctx, const peg::Node &account) noexcept
{
  UserIdentityFact fact{};
  ObString name;
  ObString host;
  fact.code = access_control::resolve_role_account(account, ctx, name, host);
  if (fact.code == OB_SUCCESS) {
    for (uint8_t byte : sql_bytes(name)) {
      fact.name.push_back(byte);
    }
    for (uint8_t byte : sql_bytes(host)) {
      fact.host.push_back(byte);
    }
  }
  return fact;
}

int32_t check_account_password(ObResolverParams &ctx, rust::Slice<const uint8_t> text) noexcept
{
  ObString password = syntax_text(text);
  return access_control::check_password_strength(password, ctx);
}

} // namespace command

namespace access_control
{
int copy_text(rust::Slice<const uint8_t> text, ObResolverParams &params, ObString &copy)
{
  int ret = OB_SUCCESS;
  if (text.empty()) {
    copy = ObString::make_string("");
  } else {
    ret = ob_write_string(*params.allocator_,
                          syntax_text(text), copy);
  }
  return ret;
}

int resolve_account(const peg::Node &spec, ObResolverParams &params, AccountNameMode mode,
                    ObString &name, ObString &host)
{
  int ret = OB_SUCCESS;
  const bool current = peg::account_kind(spec) == peg::AccountKind::Current;
  if (current) {
    const ObUserInfo *user = nullptr;
    if (OB_FAIL(params.schema_checker_->get_user_info(params.session_info_->get_priv_user_id(), user))) {
    } else if (OB_ISNULL(user)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      OZ (ob_write_string(*params.allocator_, user->get_user_name_str(), name));
      OZ (ob_write_string(*params.allocator_, user->get_host_name_str(), host));
    }
  } else {
    OZ (copy_text(peg::account_name(spec), params, name));
    if (OB_SUCC(ret)) {
      if (peg::account_has_host(spec)) {
        OZ (copy_text(peg::account_host(spec), params, host));
      } else {
        host = ObString::make_string(OB_DEFAULT_HOST_NAME);
      }
    }
  }
  if (OB_SUCC(ret) && !current && mode == AccountNameMode::Schema
      && peg::account_name_form(spec) != peg::AccountNameForm::Identifier) {
    OZ (ObSQLUtils::convert_sql_text_to_schema_for_storing(
        *params.allocator_, params.session_info_->get_dtc_params(), name));
  }
  return ret;
}

int check_plugin(const peg::Node &spec, ObResolverParams &params, bool case_sensitive)
{
  int ret = OB_SUCCESS;
  if (peg::account_has_plugin(spec)) {
    const auto text = peg::account_plugin(spec);
    const ObString plugin(syntax_text(text));
    ObString default_plugin;
    if (OB_FAIL(params.session_info_->get_sys_variable(
            SYS_VAR_DEFAULT_AUTHENTICATION_PLUGIN, default_plugin))) {
    } else if ((case_sensitive ? plugin.compare(default_plugin)
                               : plugin.case_compare(default_plugin)) != 0) {
      ret = OB_ERR_PLUGIN_IS_NOT_LOADED;
      LOG_USER_ERROR(OB_ERR_PLUGIN_IS_NOT_LOADED, plugin.length(), plugin.ptr());
    }
  }
  return ret;
}

int resolve_role_account(const peg::Node &spec, ObResolverParams &params,
                         ObString &name, ObString &host)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(resolve_account(spec, params, AccountNameMode::Schema, name, host))) {
  } else if (!params.session_info_->is_inner() && name.case_compare(OB_RESTORE_USER_NAME) == 0) {
    ret = OB_ERR_NO_PRIVILEGE;
    LOG_WARN("restore user is reserved", K(ret));
  } else {
    OZ (check_plugin(spec, params, false));
  }
  return ret;
}

int check_reserved_account(ObResolverParams &params, uint64_t user_id)
{
  int ret = OB_SUCCESS;
  const uint64_t session_user_id = params.session_info_->get_priv_user_id();
  if (user_id == OB_INVALID_ID || session_user_id == OB_INVALID_ID) {
    ret = OB_ERR_UNEXPECTED;
  } else if (user_id == OB_SYS_USER_ID && session_user_id != OB_SYS_USER_ID) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "modify on reserved user");
  }
  return ret;
}

int check_reserved_account(ObResolverParams &params, const ObString &name, const ObString &host)
{
  int ret = OB_SUCCESS;
  uint64_t user_id = OB_INVALID_ID;
  if (name.empty() || params.session_info_->get_priv_user_id() == OB_INVALID_ID) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(params.schema_checker_->get_user_id(name, host, user_id))) {
    if (ret == OB_USER_NOT_EXIST) {
      ret = OB_SUCCESS;
    }
  } else {
    OZ (check_reserved_account(params, user_id));
  }
  return ret;
}

int resolve_dropped_account(const peg::Node &spec, ObResolverParams &params, bool protect_root,
                            ObString &name, ObString &host)
{
  int ret = OB_SUCCESS;
  const ObUserInfo *user = nullptr;
  if (OB_FAIL(resolve_account(spec, params, AccountNameMode::Schema, name, host))) {
  } else if (OB_FAIL(params.schema_checker_->get_user_info(name, host, user))) {
    if (ret == OB_USER_NOT_EXIST) {
      ret = OB_SUCCESS;
    }
  } else if (OB_ISNULL(user)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (is_inner_user_or_role(user->get_user_id())) {
    ret = OB_ERR_NO_PRIVILEGE;
  } else if (protect_root) {
    OZ (check_reserved_account(params, user->get_user_id()));
  }
  return ret;
}

int check_password_strength(ObString &password, ObResolverParams &params)
{
  int ret = OB_SUCCESS;
  int64_t policy = 0;
  int64_t check_user_name = 0;
  const size_t char_len = password.empty() ? 0 : ObCharset::strlen_char(ObCharset::get_system_collation(),
                                                password.ptr(), password.length());
  bool passed = true;
  if (OB_FAIL(params.session_info_->get_sys_variable(SYS_VAR_VALIDATE_PASSWORD_POLICY, policy))) {
  } else if (OB_FAIL(params.session_info_->get_sys_variable(
          SYS_VAR_VALIDATE_PASSWORD_CHECK_USER_NAME, check_user_name))) {
  } else if (!check_user_name
             && ObCharset::case_insensitive_equal(password, params.session_info_->get_user_name())) {
    ret = OB_ERR_NOT_VALID_PASSWORD;
  } else if (OB_FAIL(ObExprValidatePasswordStrength::validate_password_low(
          password, char_len, *params.session_info_, passed))) {
  } else if (passed && policy == 1) {
    OZ (ObExprValidatePasswordStrength::validate_password_medium(
        password, char_len, *params.session_info_, passed));
  } else if (passed && policy != 0) {
    ret = OB_ERR_UNEXPECTED;
  }
  if (OB_SUCC(ret) && !passed) {
    ret = OB_ERR_NOT_VALID_PASSWORD;
  }
  return ret;
}

bool valid_encoded_password(const ObString &password)
{
  bool valid = password.length() == 41 && password[0] == '*';
  for (int32_t i = 1; valid && i < password.length(); ++i) {
    valid = std::isxdigit(static_cast<unsigned char>(password[i]));
  }
  return valid;
}

namespace
{
int resolve_account_limit(rust::Slice<const peg::Node> values, const char *name, uint32_t &limit)
{
  int ret = OB_SUCCESS;
  limit = 0;
  if (!values.empty()) {
    if (values[0].kind() != peg::NodeKind::Int && values[0].kind() != peg::NodeKind::Uint) {
      ret = OB_INVALID_ARGUMENT;
      _LOG_USER_MSG(USER_ERROR, OB_INVALID_ARGUMENT, "%s must be a nonnegative integer", name);
    } else {
      limit = std::min<uint64_t>(peg::integer_literal_value(values[0]), UINT32_MAX);
    }
  }
  return ret;
}

template <typename Statement>
int resolve_tls(const peg::TlsRequirement &requirement, Statement &statement)
{
  int ret = OB_SUCCESS;
  ObSSLType type = ObSSLType::SSL_TYPE_NOT_SPECIFIED;
  switch (requirement.mode) {
    case peg::TlsMode::Absent: break;
    case peg::TlsMode::None: type = ObSSLType::SSL_TYPE_NONE; break;
    case peg::TlsMode::Ssl: type = ObSSLType::SSL_TYPE_ANY; break;
    case peg::TlsMode::X509: type = ObSSLType::SSL_TYPE_X509; break;
    case peg::TlsMode::Specified: type = ObSSLType::SSL_TYPE_SPECIFIED; break;
  }
  ObString values[3];
  bool seen[3] = {};
  for (const auto &option : requirement.options) {
    if (OB_FAIL(ret)) break;
    ObSSLSpecifiedType field = ObSSLSpecifiedType::SSL_SPEC_TYPE_CIPHER;
    switch (option.field) {
      case peg::TlsField::Cipher: field = ObSSLSpecifiedType::SSL_SPEC_TYPE_CIPHER; break;
      case peg::TlsField::Issuer: field = ObSSLSpecifiedType::SSL_SPEC_TYPE_ISSUER; break;
      case peg::TlsField::Subject: field = ObSSLSpecifiedType::SSL_SPEC_TYPE_SUBJECT; break;
    }
    const int index = static_cast<int>(field);
    if (seen[index]) {
      ret = OB_ERR_DUP_ARGUMENT;
      LOG_USER_ERROR(OB_ERR_DUP_ARGUMENT, get_ssl_spec_type_str(field));
    } else {
      seen[index] = true;
      values[index] = syntax_text(option.value);
    }
  }
  OZ (statement.add_ssl_info(get_ssl_type_string(type), values[0], values[1], values[2]));
  return ret;
}

int resolve_create_user(const peg::Node &node, ObResolverParams &params, ObStmt *&stmt)
{
  int ret = OB_SUCCESS;
  UserCreationStmt *created = nullptr;
  if (OB_FAIL(create_resolved_statement(params, created))) {
  } else {
    auto binding = command::bind_create_user(node, params, OB_MAX_USER_NAME_LENGTH);
    using Status = command::UserCreationStatus;
    const auto status = binding->user_creation_status();
    switch (status) {
      case Status::Bound:
        created->set_request(std::move(binding));
        stmt = created;
        break;
      case Status::WrongStatement:
        ret = OB_ERR_UNEXPECTED;
        break;
      case Status::CatalogError:
        ret = binding->user_creation_code();
        break;
      case Status::InvalidHourlyLimit:
      case Status::InvalidUserLimit:
        ret = OB_INVALID_ARGUMENT;
        _LOG_USER_MSG(USER_ERROR, OB_INVALID_ARGUMENT, "%s must be a nonnegative integer",
            status == Status::InvalidHourlyLimit ? "MAX_CONNECTIONS_PER_HOUR" : "MAX_USER_CONNECTIONS");
        break;
      case Status::EmptyName: {
        const ObString host = syntax_text(binding->user_creation_detail());
        ret = OB_CANNOT_USER;
        LOG_USER_ERROR(OB_CANNOT_USER, 11, "CREATE USER", host.length(), host.ptr());
        break;
      }
      case Status::InvalidHash:
        ret = OB_ERR_PASSWORD_FORMAT;
        LOG_WARN("invalid password format", K(ret));
        break;
      case Status::LongName: {
        const ObString name = syntax_text(binding->user_creation_detail());
        ret = OB_WRONG_USER_NAME_LENGTH;
        LOG_USER_ERROR(OB_WRONG_USER_NAME_LENGTH, name.length(), name.ptr());
        break;
      }
      case Status::DuplicateCipher:
      case Status::DuplicateIssuer:
      case Status::DuplicateSubject: {
        auto field = ObSSLSpecifiedType::SSL_SPEC_TYPE_CIPHER;
        if (status == Status::DuplicateIssuer) {
          field = ObSSLSpecifiedType::SSL_SPEC_TYPE_ISSUER;
        } else if (status == Status::DuplicateSubject) {
          field = ObSSLSpecifiedType::SSL_SPEC_TYPE_SUBJECT;
        }
        ret = OB_ERR_DUP_ARGUMENT;
        LOG_USER_ERROR(OB_ERR_DUP_ARGUMENT, get_ssl_spec_type_str(field));
        break;
      }
    }
  }
  return ret;
}

int resolve_account_mutation(const peg::Node &node, ObResolverParams &params, ObStmt *&stmt)
{
  int ret = OB_SUCCESS;
  stmt::StmtType type = stmt::T_NONE;
  AccountManagementStmt *changed = nullptr;
  OZ(statement_type(node, type));
  OZ(create_resolved_statement(params, changed));
  if (OB_SUCC(ret)) {
    auto request = command::bind_account_mutation(node, params, OB_MAX_USER_NAME_LENGTH);
    switch (request->status()) {
      case command::AccountMutationStatus::Done:
        changed->set_stmt_type(type);
        changed->set_request(std::move(request));
        stmt = changed;
        break;
      case command::AccountMutationStatus::CatalogError:
        ret = request->catalog_error();
        break;
      case command::AccountMutationStatus::InvalidArgument:
        ret = OB_INVALID_ARGUMENT;
        break;
      case command::AccountMutationStatus::ReservedAccount:
        ret = OB_ERR_NO_PRIVILEGE;
        break;
      case command::AccountMutationStatus::SystemAccount:
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "modify on reserved user");
        break;
      case command::AccountMutationStatus::EmptyRole:
        ret = OB_CANNOT_USER;
        LOG_USER_ERROR(OB_CANNOT_USER, 11, "CREATE ROLE", 14, "anonymous user");
        break;
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
  }
  return ret;
}

int resolve_account_lock(const peg::Node &node, ObResolverParams &params, ObStmt *&stmt)
{
  int ret = OB_SUCCESS;
  AccountLockStmt *changed = nullptr;
  OZ (create_resolved_statement(params, changed));
  if (OB_SUCC(ret)) {
    auto request = command::bind_account_lock(node, params);
    const auto diagnostic = request->diagnostic();
    switch (diagnostic.status) {
      case command::AccountLockStatus::Done:
        changed->set_request(std::move(request));
        stmt = changed;
        break;
      case command::AccountLockStatus::EmptyName: {
        const auto host = syntax_text(diagnostic.detail);
        ret = OB_CANNOT_USER;
        LOG_USER_ERROR(OB_CANNOT_USER, 10, "ALTER USER", host.length(), host.ptr());
        break;
      }
      case command::AccountLockStatus::SystemAccount:
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "modify on reserved user");
        break;
      case command::AccountLockStatus::ServiceError:
        ret = diagnostic.service_code;
        break;
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
  }
  return ret;
}

int resolve_password(const peg::Node &node, ObResolverParams &params, ObStmt *&stmt)
{
  int ret = OB_SUCCESS;
  ObSetPasswordStmt *changed = nullptr;
  OZ (create_resolved_statement(params, changed));
  if (OB_SUCC(ret)) {
    const auto &account = peg::access_accounts(node)[0];
    const auto limits = peg::account_limits(node);
    const bool modifying_limits = !limits.connections_per_hour.empty() || !limits.user_connections.empty();
    uint32_t connections_per_hour = 0, user_connections = 0;
    OZ (resolve_account_limit(limits.connections_per_hour, "MAX_CONNECTIONS_PER_HOUR", connections_per_hour));
    OZ (resolve_account_limit(limits.user_connections, "MAX_USER_CONNECTIONS", user_connections));
    const auto tls = peg::account_tls(node);
    const bool modifying_tls = tls.mode != peg::TlsMode::Absent;
    ObString name;
    ObString host;
    ObString password;
    OZ (check_plugin(account, params, false));
    OZ (resolve_account(account, params, AccountNameMode::Verbatim, name, host));
    if (OB_SUCC(ret) && name.empty() && peg::account_kind(account) == peg::AccountKind::Named) {
      ret = OB_USER_NOT_EXIST;
      LOG_WARN("empty user cannot be used by SET PASSWORD", K(ret));
    }
    const ObUserInfo *current_user = nullptr;
    OZ (params.schema_checker_->get_user_info(params.session_info_->get_priv_user_id(), current_user));
    if (OB_SUCC(ret)) {
      if (OB_ISNULL(current_user)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        changed->set_for_current_user(!modifying_limits && !modifying_tls && name == current_user->get_user_name_str()
                                      && host == current_user->get_host_name_str());
      }
    }
    OZ (check_reserved_account(params, name, host));
    if (OB_SUCC(ret) && modifying_limits) {
      changed->set_modify_max_connections(true);
      if (!limits.connections_per_hour.empty()) {
        changed->set_max_connections_per_hour(connections_per_hour);
      }
      if (!limits.user_connections.empty()) {
        changed->set_max_user_connections(user_connections);
      }
    } else if (!modifying_tls) {
      OZ (copy_text(peg::account_password(account), params, password));
      OZ (check_password_strength(password, params));
    }
    if (OB_SUCC(ret)) {
      changed->set_need_enc(!password.empty());
      OZ (changed->set_user_password(name, host, password));
      OZ (resolve_tls(tls, *changed));
    }
  }
  if (OB_SUCC(ret)) { stmt = changed; }
  return ret;
}
}
}

int resolve_access_control(const peg::Node &node, ObResolverParams &params, ObStmt *&stmt)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(params.session_info_) || OB_ISNULL(params.schema_checker_)
      || OB_ISNULL(params.allocator_) || OB_ISNULL(params.stmt_factory_)
      || OB_ISNULL(params.query_ctx_)) {
    ret = OB_NOT_INIT;
  } else {
    switch (node.kind()) {
      case peg::NodeKind::CreateUser:
        ret = access_control::resolve_create_user(node, params, stmt);
        break;
      case peg::NodeKind::DropUser:
      case peg::NodeKind::RenameUser:
      case peg::NodeKind::CreateRole:
      case peg::NodeKind::DropRole:
        ret = access_control::resolve_account_mutation(node, params, stmt);
        break;
      case peg::NodeKind::LockUser:
        ret = access_control::resolve_account_lock(node, params, stmt);
        break;
      case peg::NodeKind::SetPassword:
        ret = access_control::resolve_password(node, params, stmt);
        break;
      case peg::NodeKind::Grant:
      case peg::NodeKind::Revoke:
      case peg::NodeKind::RevokeAll:
        ret = access_control::resolve_privileges(node, params, stmt);
        break;
      case peg::NodeKind::GrantRole:
      case peg::NodeKind::RevokeRole:
      case peg::NodeKind::SetRole:
      case peg::NodeKind::SetDefaultRole:
      case peg::NodeKind::AlterUserDefaultRole:
        ret = access_control::resolve_roles(node, params, stmt);
        break;
      default:
        ret = OB_INVALID_ARGUMENT;
    }
  }
  return ret;
}
}
