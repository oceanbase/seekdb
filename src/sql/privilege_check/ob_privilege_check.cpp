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

#define USING_LOG_PREFIX SQL_SESSION
#include "sql/privilege_check/ob_privilege_check.h"
#include "sql/ob_sql_context.h"
#include "sql/session/ob_sql_session_info.h"
#include "share/schema/ob_schema_getter_guard.h"

namespace oceanbase {
using namespace share;
using namespace share::schema;
using namespace common;
namespace sql {
int adjust_session_priv(ObSchemaGetterGuard &schema_guard,
                        ObSessionPrivInfo &session_priv) {
  int ret = OB_SUCCESS;
  const ObUserInfo *user_info = NULL;
  if (OB_ISNULL(user_info = schema_guard.get_user_info(session_priv.user_id_))) {
    ret = OB_USER_NOT_EXIST;
  } else {
    session_priv.user_name_ = user_info->get_user_name_str();
    session_priv.host_name_ = user_info->get_host_name_str();
  }
  return ret;
}

template <typename T>
static int check_stmt_privilege(const ObSqlCtx &ctx, const T &stmt_need_priv)
{
  int ret = OB_SUCCESS;
  if (ctx.disable_privilege_check_ == PRIV_CHECK_FLAG_DISABLE) {
    //do not check privilege
  } else {
    ObSessionPrivInfo session_priv;
    if (OB_ISNULL(ctx.session_info_) || OB_ISNULL(ctx.schema_guard_)) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      if (OB_FAIL(ctx.session_info_->get_session_priv_info(session_priv))) {
      } else if (ctx.session_info_->get_user_id() != ctx.session_info_->get_priv_user_id()
          && OB_FAIL(adjust_session_priv(*ctx.schema_guard_, session_priv))) {
      } else if (OB_UNLIKELY(!session_priv.is_valid())) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(const_cast<ObSchemaGetterGuard *>(ctx.schema_guard_)->check_priv(
               session_priv, ctx.session_info_->get_enable_role_array(), stmt_need_priv))) {
      } else {
        //do nothing
      }
      LOG_DEBUG("check priv",
                K(session_priv),
                "enable_roles", ctx.session_info_->get_enable_role_array());
    }
  }
  return ret;
}

int ObPrivilegeCheck::check_privilege(
    const ObSqlCtx &ctx,
    const ObStmtNeedPrivs &stmt_need_priv)
{
  return check_stmt_privilege(ctx, stmt_need_priv);
}

int ObPrivilegeCheck::check_privilege(
    const ObSqlCtx &ctx,
    const ObCachedStmtNeedPrivs &stmt_need_priv)
{
  return check_stmt_privilege(ctx, stmt_need_priv);
}

int ObPrivilegeCheck::check_maintenance_priv(const ObSqlCtx &ctx,
                                            const ObString &database_name,
                                            const ObString &table_name,
                                            const ObPrivSet required_privs)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard *guard = const_cast<ObSchemaGetterGuard *>(ctx.schema_guard_);
  ObSQLSessionInfo *session = ctx.session_info_;
  if (OB_ISNULL(session) || OB_ISNULL(guard)
      || (database_name.empty() && !table_name.empty())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!session->is_real_inner_session()) {
    ObSessionPrivInfo session_priv;
    ObArenaAllocator allocator(ObModIds::OB_TEMP_VARIABLES);
    ObStmtNeedPrivs required(allocator);
    ObNeedPriv need_priv;
    need_priv.db_ = database_name;
    need_priv.table_ = table_name;
    need_priv.priv_set_ = required_privs;
    need_priv.priv_level_ = database_name.empty() ? OB_PRIV_USER_LEVEL
                          : table_name.empty() ? OB_PRIV_DB_LEVEL : OB_PRIV_TABLE_LEVEL;
    if (OB_FAIL(guard->get_session_priv_info(session->get_priv_user_id(), database_name, session_priv))) {
    } else if (OB_FAIL(required.need_privs_.init(1))) {
    } else if (OB_FAIL(required.need_privs_.push_back(need_priv))) {
    } else {
      ret = guard->check_priv(session_priv, session->get_enable_role_array(), required);
    }
  }
  return ret;
}

int ObPrivilegeCheck::can_do_grant_on_db_table(
    const ObSessionPrivInfo &session_priv,
    const ObPrivSet priv_set,
    const ObString &db_name,
    const ObString &table_name)
{
  int ret = OB_SUCCESS;
  if (0 == db_name.case_compare(OB_INFORMATION_SCHEMA_NAME)) {
    ret = OB_ERR_NO_DB_PRIVILEGE;
    LOG_USER_ERROR(OB_ERR_NO_DB_PRIVILEGE, session_priv.user_name_.length(), session_priv.user_name_.ptr(),
                   session_priv.host_name_.length(),session_priv.host_name_.ptr(),
                   db_name.length(), db_name.ptr());
  }
  return ret;
}

int ObPrivilegeCheck::can_do_drop_operation_on_db(
    const ObSessionPrivInfo &session_priv,
    const ObString &db_name)
{
  int ret = OB_SUCCESS;
  if (0 == db_name.case_compare(OB_INFORMATION_SCHEMA_NAME)
      || 0 == db_name.case_compare(OB_SYS_DATABASE_NAME)
      || 0 == db_name.case_compare(OB_RECYCLEBIN_SCHEMA_NAME)
      || 0 == db_name.case_compare(OB_PUBLIC_SCHEMA_NAME)
      || 0 == db_name.case_compare(OB_MYSQL_SCHEMA_NAME)) {
      ret = OB_ERR_NO_DB_PRIVILEGE;
      LOG_USER_ERROR(OB_ERR_NO_DB_PRIVILEGE, session_priv.user_name_.length(), session_priv.user_name_.ptr(),
                     session_priv.host_name_.length(),session_priv.host_name_.ptr(),
                     db_name.length(), db_name.ptr());
  }
  return ret;
}

bool ObPrivilegeCheck::is_mysql_org_table(const ObString &db_name, const ObString &table_name)
{
  bool bret = false;
  if (0 == db_name.case_compare(OB_MYSQL_SCHEMA_NAME)) {
     if (0 == table_name.case_compare("user") || 0 == table_name.case_compare("db")){
       bret = true;
     }
  }
  return bret;
}

int ObPrivilegeCheck::check_password_expired(const ObSqlCtx &ctx, const stmt::StmtType stmt_type)
{
  int ret = OB_SUCCESS;
  if (stmt::T_SET_PASSWORD == stmt_type) {
    // do nothing
  } else if (OB_ISNULL(ctx.session_info_)) {
    ret = OB_NOT_INIT;
  } else if (ctx.session_info_->is_password_expired()) {
    ret = OB_ERR_MUST_CHANGE_PASSWORD;
    LOG_WARN("the password is out of date, please change the password", K(ret));
  }
  return ret;
}

int ObPrivilegeCheck::check_password_expired_on_connection(const uint64_t user_id,
    ObSchemaGetterGuard &schema_guard,
    ObSQLSessionInfo &session)
{
  int ret = OB_SUCCESS;
  if (is_root_user(user_id)) {
    //do nothing
  } else if (OB_FAIL(check_password_life_time_mysql(user_id, schema_guard, session))) {
  }
  return ret;
}

int ObPrivilegeCheck::check_password_life_time_mysql(const uint64_t user_id,
    ObSchemaGetterGuard &schema_guard,
    ObSQLSessionInfo &session)
{
  int ret = OB_SUCCESS;
  const share::schema::ObUserInfo *user_info = NULL;
  uint64_t password_life_time = 0;
  if (OB_FAIL(session.get_sys_variable(share::SYS_VAR_DEFAULT_PASSWORD_LIFETIME,
                                              password_life_time))) {
  } else if (password_life_time != ObPasswordLifeTime::FOREVER) {
    if (OB_FAIL(schema_guard.get_user_info(user_id, user_info))) {
    } else if (NULL == user_info) {
      ret = OB_USER_NOT_EXIST;
    } else if (check_password_expired_time(user_info->get_password_last_changed(),
                                                  password_life_time)) {
      session.set_password_expired(true);
      LOG_WARN("the password may have expired", K(ret));
    }
  }
  return ret;
}

bool ObPrivilegeCheck::check_password_expired_time(int64_t password_last_changed_ts,
                                                  int64_t password_life_time)
{
  bool is_expired = false;
  int64_t now = ObClockGenerator::getClock();
  int64_t timeline = now - password_life_time * 24 * 60 * 60 * 1000 * 1000UL;
  if (OB_UNLIKELY(timeline < 0)) {
    /*do nothing*/
  } else if ((uint64_t)(timeline) > (uint64_t)password_last_changed_ts) {
    is_expired = true;
    LOG_WARN_RET(OB_SUCCESS, "the password is out of date, please change the password");
  }
  return is_expired;
}



}
}
