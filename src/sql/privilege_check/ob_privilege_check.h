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

#ifndef OCEANBASE_SQL_PRIVILEGE_CHECK_OB_PRIVILEGE_CHECK_
#define OCEANBASE_SQL_PRIVILEGE_CHECK_OB_PRIVILEGE_CHECK_

#include <cstdint>
#include "share/schema/ob_schema_struct.h"
#include "share/statement/ob_stmt_type.h"
namespace oceanbase {
namespace sql {
struct ObSqlCtx;
struct ObDmlTableInfo;
class ObDMLStmt;
class ObSQLSessionInfo;
class ObStmt;
class ObSelectStmt;

typedef int (*ObGetStmtNeedPrivsFunc) (const share::schema::ObSessionPrivInfo &session_priv,
                                       const ObStmt *basic_stmt,
                                       common::ObIArray<share::schema::ObNeedPriv> &need_privs);

class ObPrivilegeCheck {
public:
  ///Check privilege
  ///@param ctx[in] sql ctx
  ///@param basic_stmt[in] stmt
  ///@param stmt_need_priv[out] execute a query needed priv.This should be added to physical plan.
  static int check_privilege(const ObSqlCtx &ctx,
                             const ObStmt *basic_stmt,
                             share::schema::ObStmtNeedPrivs &stmt_need_priv);
  ///Check privilege
  ///@param ctx[in] sql ctx
  ///@param stmt_need_priv[in] privs needed in executing a query
  static int check_privilege(const ObSqlCtx &ctx,
                             const share::schema::ObStmtNeedPrivs &stmt_need_priv);
  static int check_privilege(const ObSqlCtx &ctx,
                             const share::schema::ObCachedStmtNeedPrivs &stmt_need_priv);

  static int check_privilege_new(const ObSqlCtx &ctx,
                                 const ObStmt *basic_stmt,
                                 share::schema::ObStmtNeedPrivs &stmt_need_privs);

  static int can_do_grant_on_db_table(const share::schema::ObSessionPrivInfo &session_priv,
                                      const ObPrivSet priv_set,
                                      const common::ObString &db_name,
                                      const common::ObString &table_name);

  static int can_do_drop_operation_on_db(const share::schema::ObSessionPrivInfo &session_priv,
                                         const common::ObString &db_name);
  static bool is_mysql_org_table(const common::ObString &db_name, const common::ObString &table_name);
	// check if password is expired according to the flag in session info
  static int check_password_expired(const ObSqlCtx &ctx, const stmt::StmtType stmt_type);
	// check if password is expired and set the flag in session info
  static int check_password_expired_on_connection(const uint64_t user_id,
                                                  share::schema::ObSchemaGetterGuard &schema_guard,
                                                  sql::ObSQLSessionInfo &session);
  ///Get all privilege info needed by a stmt, including sub-queries.
  ///called by generate_physical_plan
  ///@param session_priv[in]      session privileges
  ///@param basic_stmt[in]        the stmt
  ///@param stmt_need_priv[out]   priv info needed by stmt
  static int get_stmt_need_privs(const share::schema::ObSessionPrivInfo &session_priv,
                                 const ObStmt *basic_stmt,
                                 common::ObIArray<share::schema::ObNeedPriv> &stmt_need_priv);
  static int get_cte_definition_need_privs(const ObSQLSessionInfo &session_info,
                                           const ObDMLStmt &stmt,
                                           common::ObIArray<ObSelectStmt *> &visited_ctes,
                                           common::ObIArray<share::schema::ObNeedPriv> &need_privs);
  // Public invoker-rights maintenance packages must authorize their effective
  // caller rather than an internal SQL connection used for the operation.
  static int check_maintenance_priv(const ObSqlCtx &ctx,
                                    const common::ObString &database_name,
                                    const common::ObString &table_name,
                                    const ObPrivSet required_privs);
  static int check_read_only(const ObSqlCtx &ctx,
                             const stmt::StmtType stmt_type,
                             const bool has_global_variable,
                             const share::schema::ObStmtNeedPrivs &stmt_need_privs);
  static int check_read_only(const ObSqlCtx &ctx,
                             const stmt::StmtType stmt_type,
                             const bool has_global_variable,
                             const share::schema::ObCachedStmtNeedPrivs &stmt_need_privs);
private:
  static int append_cte_stmts(const ObDMLStmt &stmt,
                              bool include_unreferenced_ctes,
                              common::ObIArray<ObSelectStmt *> &visited_ctes,
                              common::ObIArray<ObSelectStmt *> &child_stmts);
  static int get_stmt_need_privs(const share::schema::ObSessionPrivInfo &session_priv,
                                 const ObStmt *basic_stmt,
                                 bool include_unreferenced_ctes,
                                 common::ObIArray<share::schema::ObNeedPriv> &need_privs,
                                 common::ObIArray<ObSelectStmt *> &visited_ctes);

   ///Extract priv info needed by a single stmt, may be sub-query.
   ///called by recursive_stmt_need_priv
   ///@param ctx[in]               sql ctx
   ///@param basic_stmt[in]        the stmt
   ///@param stmt_need_priv[out]   priv info needed by stmt
  static int one_level_stmt_need_priv(const share::schema::ObSessionPrivInfo &session_priv,
                                      const ObStmt *basic_stmt,
                                      common::ObIArray<share::schema::ObNeedPriv> &stmt_need_priv);

  static const ObGetStmtNeedPrivsFunc priv_check_funcs_[];

  static int check_password_life_time_mysql(const uint64_t user_id,
                                            share::schema::ObSchemaGetterGuard &schema_guard,
                                            sql::ObSQLSessionInfo &session);
  enum ObPasswordLifeTime { FOREVER = 0, LIMIT};
  static bool check_password_expired_time(int64_t password_last_changed_ts,
                                          int64_t password_life_time);

};

}
}

#endif // OCEANBASE_SQL_PRIVILEGE_CHECK_OB_PRIVILEGE_CHECK
