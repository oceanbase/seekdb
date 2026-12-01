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

#define USING_LOG_PREFIX SQL_EXE

#include "rust/config.h"
#include "lib/stat/ob_diagnostic_info_guard.h"
#include "ob_cmd_executor.h"
#include "query/ddl/ob_ddl_execution_guard.h"
#include "share/ob_version_parser.h"
#include "sql/resolver/ddl/ob_alter_table_stmt.h"
#include "sql/resolver/ddl/ob_create_table_stmt.h"
#include "sql/resolver/ddl/table_mutation_command.h"
#include "sql/resolver/ddl/ob_use_database_stmt.h"
#include "sql/resolver/ddl/outline_command.h"
#include "sql/resolver/ddl/ob_create_routine_stmt.h"
#include "sql/resolver/ddl/routine_mutation_command.h"
#include "sql/resolver/ddl/ob_create_package_stmt.h"
#include "sql/resolver/ddl/ob_trigger_stmt.h"
#include "sql/resolver/ddl/table_copy_command.h"
#include "sql/resolver/ddl/database_command_stmt.h"
#include "sql/resolver/ddl/ob_lock_table_stmt.h"
#include "sql/resolver/dcl/ob_create_user_stmt.h"
#include "sql/resolver/dcl/account_management_stmt.h"
#include "sql/resolver/dcl/account_lock_stmt.h"
#include "sql/resolver/dcl/role_membership_stmt.h"
#include "sql/resolver/dcl/ob_set_password_stmt.h"
#include "sql/resolver/dcl/access_privilege_stmt.h"
#include "sql/resolver/dcl/ob_alter_user_role_stmt.h"
#include "sql/resolver/tcl/ob_start_trans_stmt.h"
#include "sql/resolver/tcl/ob_end_trans_stmt.h"
#include "sql/resolver/tcl/ob_savepoint_stmt.h"
#include "sql/resolver/cmd/ob_kill_stmt.h"
#include "sql/resolver/cmd/ob_empty_query_stmt.h"
#include "sql/resolver/cmd/ob_call_procedure_stmt.h"
#include "sql/resolver/cmd/ob_anonymous_block_stmt.h"
#include "sql/resolver/prepare/ob_prepare_stmt.h"
#include "sql/resolver/prepare/ob_execute_stmt.h"
#include "sql/resolver/prepare/ob_deallocate_stmt.h"
#include "sql/engine/ob_exec_context.h"
#include "sql/engine/cmd/ob_empty_query_executor.h"
#include "sql/engine/cmd/ob_dcl_executor.h"
#include "sql/engine/cmd/ob_tcl_executor.h"
#include "sql/engine/cmd/ob_set_names_executor.h"
#include "sql/engine/cmd/ob_alter_system_executor.h"
#include "sql/engine/cmd/ob_database_executor.h"
#include "sql/engine/cmd/ob_table_executor.h"
#include "sql/engine/cmd/ob_index_executor.h"
#include "sql/engine/cmd/ob_kill_executor.h"
#include "sql/engine/cmd/ob_user_cmd_executor.h"
#include "sql/engine/cmd/ob_outline_executor.h"
#include "sql/engine/cmd/ob_routine_executor.h"
#include "sql/engine/cmd/ob_package_executor.h"
#include "sql/engine/cmd/ob_trigger_executor.h"
#include "sql/resolver/ddl/analyze_table.h"
#include "sql/engine/cmd/ob_analyze_executor.h"
#include "sql/engine/cmd/ob_load_data_executor.h"
#include "sql/engine/cmd/ob_get_diagnostics_executor.h"
#include "sql/engine/cmd/ob_lock_table_executor.h"
#include "sql/engine/prepare/ob_prepare_executor.h"
#include "sql/engine/prepare/ob_execute_executor.h"
#include "sql/engine/prepare/ob_deallocate_executor.h"
#include "share/ob_structured_event_logger.h"
#include "sql/resolver/cmd/table_comparison_command.h"

namespace oceanbase
{
using namespace common;
namespace sql
{

// Do not inline the executor call to make sure ObCmdExecutor::execute() stack usage under 8K.
#define DEFINE_EXECUTE_CMD(Statement, Executor) \
        [&]() __attribute__((noinline)) { \
        Statement &stmt = *(static_cast<Statement*>(&cmd)); \
        Executor executor; \
        sql_text = (stmt.get_query_ctx() == NULL) ? "" : stmt.get_query_ctx()->get_sql_stmt();         \
        ret = executor.execute(ctx, stmt); \
        }()

namespace command
{
struct DispatchAdapter
{
  ObExecContext &execution;
  ObICmd &command;
  ObString &sql_text;

  template <typename Statement, typename Executor>
  __attribute__((noinline)) int execute(bool record = true)
  {
    auto &statement = static_cast<Statement &>(command);
    if (record && statement.get_query_ctx() != nullptr) {
      sql_text = statement.get_query_ctx()->get_sql_stmt();
    }
    Executor executor;
    return executor.execute(execution, statement);
  }
};

#define DEFINE_COMMAND_DISPATCH(Name, Statement, Executor) \
  int32_t dispatch_##Name(DispatchAdapter &ctx) noexcept \
  { \
    return ctx.execute<Statement, Executor>(); \
  }

DEFINE_COMMAND_DISPATCH(create_table_or_view, ObCreateTableStmt, ObCreateTableExecutor)
DEFINE_COMMAND_DISPATCH(alter_table, ObAlterTableStmt, ObAlterTableExecutor)
DEFINE_COMMAND_DISPATCH(table_mutation, TableMutationStmt, TableMutationExecutor)
DEFINE_COMMAND_DISPATCH(create_index, ObCreateIndexStmt, ObCreateIndexExecutor)
DEFINE_COMMAND_DISPATCH(table_copy, TableCopyStmt, TableCopyExecutor)
DEFINE_COMMAND_DISPATCH(table_merge, TableMergeStmt, TableMergeExecutor)
DEFINE_COMMAND_DISPATCH(database, DatabaseCommandStmt, DatabaseCommandExecutor)
DEFINE_COMMAND_DISPATCH(create_user, UserCreationStmt, UserCreationExecutor)
DEFINE_COMMAND_DISPATCH(role_activation, RoleActivationStmt, RoleActivationExecutor)
DEFINE_COMMAND_DISPATCH(account_management, AccountManagementStmt, AccountManagementExecutor)
DEFINE_COMMAND_DISPATCH(password_change, PasswordChangeStmt, PasswordChangeExecutor)
DEFINE_COMMAND_DISPATCH(account_lock, AccountLockStmt, AccountLockExecutor)
DEFINE_COMMAND_DISPATCH(role_membership, RoleMembershipStmt, RoleMembershipExecutor)
DEFINE_COMMAND_DISPATCH(privilege_change, PrivilegeChangeStmt, PrivilegeChangeExecutor)
DEFINE_COMMAND_DISPATCH(management, RustManagementStmt, RustManagementExecutor)
DEFINE_COMMAND_DISPATCH(session_kill, ObKillStmt, ObKillExecutor)
DEFINE_COMMAND_DISPATCH(table_lock, ObLockTableStmt, ObLockTableExecutor)
DEFINE_COMMAND_DISPATCH(outline, OutlineCommandStmt, OutlineCommandExecutor)
DEFINE_COMMAND_DISPATCH(create_routine, ObCreateRoutineStmt, ObCreateRoutineExecutor)
DEFINE_COMMAND_DISPATCH(routine_mutation, RoutineMutationStmt, RoutineMutationExecutor)
DEFINE_COMMAND_DISPATCH(package, PackageCommandStmt, PackageCommandExecutor)
DEFINE_COMMAND_DISPATCH(trigger, TriggerMutationStmt, TriggerMutationExecutor)
DEFINE_COMMAND_DISPATCH(analyze, AnalyzeTableStmt, AnalyzeTableExecutor)

#undef DEFINE_COMMAND_DISPATCH

int32_t dispatch_global_variables(DispatchAdapter &ctx) noexcept
{
  return ctx.execute<ObVariableSetStmt, ObVariableSetExecutor>(false);
}

} // namespace command

int ObCmdExecutor::execute(ObExecContext &ctx, ObICmd &cmd)
{
  int ret = OB_SUCCESS;
  ObString sql_text;
  ObSQLSessionInfo *my_session = ctx.get_my_session();
  bool is_ddl_or_dcl_stmt = false;
  int64_t ori_query_timeout;
  int64_t ori_trx_timeout;
  if (ObStmt::is_ddl_stmt(static_cast<stmt::StmtType>(cmd.get_cmd_type()), true)
      || ObStmt::is_dcl_stmt(static_cast<stmt::StmtType>(cmd.get_cmd_type()))) {
    if (OB_ISNULL(my_session)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (stmt::T_VARIABLE_SET == static_cast<stmt::StmtType>(cmd.get_cmd_type())
        && !static_cast<ObVariableSetStmt*>(&cmd)->has_global_variable()) {
      // Only set global variable is DDL operation, session level variable change is not DDL
      // do nothing
    } else {
      my_session->get_query_timeout(ori_query_timeout);
      my_session->get_tx_timeout(ori_trx_timeout);
      ObObj val;
      val.set_int(config::_ob_ddl_timeout());
      is_ddl_or_dcl_stmt = true;
      if (OB_FAIL(my_session->update_sys_variable(
                         share::SYS_VAR_OB_QUERY_TIMEOUT, val))) {
      } else if (OB_FAIL(my_session->update_sys_variable(
                         share::SYS_VAR_OB_TRX_TIMEOUT, val))) {
      } else {
        ctx.get_physical_plan_ctx()->set_timeout_timestamp(
            my_session->get_query_start_time() + config::_ob_ddl_timeout());
        THIS_WORKER.set_timeout_ts(
            my_session->get_query_start_time() + config::_ob_ddl_timeout());
      }
      if (OB_SUCC(ret)) {
        // DDL release the specific version of schema_mgr held before sending rpc to RS
        // Avoid the DDL in the queue always occupying slots causing the DDL being processed by RS to have no new slots available and resulting in a deadlock issue
        if (stmt::T_CREATE_OUTLINE == static_cast<stmt::StmtType>(cmd.get_cmd_type())
            || stmt::T_ALTER_OUTLINE == static_cast<stmt::StmtType>(cmd.get_cmd_type())
          // create outline and alter outline will continue to use schema guard to generate logical plan at execute
          // Outline commands release the guard after the logical plan is generated.
            || (stmt::T_CREATE_TABLE == static_cast<stmt::StmtType>(cmd.get_cmd_type()))
          // CREATE TABLE AS SELECT retains its bound source schema until the insert SQL is assembled.
        ) {
        } else if (OB_FAIL(ctx.get_sql_ctx()->schema_guard_->reset())){
        }
      }
    }
  }
  
  if (OB_FAIL(ret)) {
  } else if (OB_ISNULL(my_session)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
  }
  query::ObDdlExecutionGuard ddl_guard(
      ctx.get_ddl_execution_limiter());
  if (OB_SUCC(ret)) {
    if (true && config::_enable_ddl_worker_isolation()
        && ObStmt::is_ddl_stmt(static_cast<stmt::StmtType>(cmd.get_cmd_type()), true)) {
      if (OB_FAIL(ddl_guard.try_acquire(config::cpu_quota_concurrency()))) {
      }
    }
  }

  if (OB_SUCC(ret)) {
    if (const auto route = cmd.dispatch_route(); route != command::DispatchRoute::None) {
      command::DispatchAdapter adapter{ctx, cmd, sql_text};
      ret = command::dispatch_command(route, adapter);
    } else {
      switch (cmd.get_cmd_type()) {
        case stmt::T_START_TRANS: {
          DEFINE_EXECUTE_CMD(ObStartTransStmt, ObStartTransExecutor);
          sql_text = ObString::make_empty_string();  // do not record
          break;
        }
        case stmt::T_END_TRANS: {
          DEFINE_EXECUTE_CMD(ObEndTransStmt, ObEndTransExecutor);
          sql_text = ObString::make_empty_string();  // do not record
          break;
        }
        case stmt::T_CREATE_SAVEPOINT: {
          DEFINE_EXECUTE_CMD(ObCreateSavePointStmt, ObCreateSavePointExecutor);
          sql_text = ObString::make_empty_string();  // do not record
          break;
        }
        case stmt::T_ROLLBACK_SAVEPOINT: {
          DEFINE_EXECUTE_CMD(ObRollbackSavePointStmt, ObRollbackSavePointExecutor);
          sql_text = ObString::make_empty_string();  // do not record
          break;
        }
        case stmt::T_RELEASE_SAVEPOINT: {
          DEFINE_EXECUTE_CMD(ObReleaseSavePointStmt, ObReleaseSavePointExecutor);
          sql_text = ObString::make_empty_string();  // do not record
          break;
        }
        case stmt::T_VARIABLE_SET: {
          DEFINE_EXECUTE_CMD(ObVariableSetStmt, ObVariableSetExecutor);
          sql_text = ObString::make_empty_string();  // do not record
          break;
        }
        case stmt::T_DIAGNOSTICS: {
          DEFINE_EXECUTE_CMD(ObGetDiagnosticsStmt, ObGetDiagnosticsExecutor);
          sql_text = ObString::make_empty_string();  // do not record
          break;
        }
        case stmt::T_USE_DATABASE: {
          DEFINE_EXECUTE_CMD(ObUseDatabaseStmt, ObUseDatabaseExecutor);
          sql_text = ObString::make_empty_string();  // do not record
          break;
        }

        case stmt::T_PREPARE: {
          DEFINE_EXECUTE_CMD(ObPrepareStmt, ObPrepareExecutor);
          break;
        }
        case stmt::T_EXECUTE: {
          // only call procedure run this logic, text ps mode execute call procedure,
          // if procedure has out param, it should return result to argument
          ObExecuteStmt &stmt = *(static_cast<ObExecuteStmt*>(&cmd));
          if (stmt::T_CALL_PROCEDURE != stmt.get_prepare_type()) {
            ret = OB_ERR_UNEXPECTED;
          } else {
            DEFINE_EXECUTE_CMD(ObExecuteStmt, ObExecuteExecutor);
          }
          break;
        }
        case stmt::T_DEALLOCATE: {
          DEFINE_EXECUTE_CMD(ObDeallocateStmt, ObDeallocateExecutor);
          break;
        }
        case stmt::T_SET_NAMES: {
          DEFINE_EXECUTE_CMD(ObSetNamesStmt, ObSetNamesExecutor);
          sql_text = ObString::make_empty_string();  // do not record
          break;
        }
        case stmt::T_LOAD_DATA: {
          DEFINE_EXECUTE_CMD(ObLoadDataStmt, ObLoadDataExecutor);
          break;
        }
        case stmt::T_EMPTY_QUERY: {
          DEFINE_EXECUTE_CMD(ObEmptyQueryStmt, ObEmptyQueryExecutor);
          break;
        }
        case stmt::T_CALL_PROCEDURE: {
          DEFINE_EXECUTE_CMD(ObCallProcedureStmt, ObCallProcedureExecutor);
          sql_text = ObString::make_empty_string();  // do not record
          break;
        }
        case stmt::T_ANONYMOUS_BLOCK: {
          DEFINE_EXECUTE_CMD(ObAnonymousBlockStmt, ObAnonymousBlockExecutor);
          sql_text = ObString::make_empty_string();  // do not record
          break;
        }
        default: {
          ret = OB_ERR_UNEXPECTED;
          LOG_WARN("unknow cmd type", "cmd_type", cmd.get_cmd_type(), "T_MAX", T_MAX);
          break;
        }
      }
    }
  }
  if (!sql_text.empty()) {
    SERVER_EVENT_ADD("sql", "execute_cmd",
                     "cmd_type", cmd.get_cmd_type(),
                     "sql_text", ObHexEscapeSqlStr(ctx.get_sql_ctx()->is_sensitive_ ?
                                                   ObString(OB_MASKED_STR) : sql_text),
                     "return_code", ret);
  }

  if (is_ddl_or_dcl_stmt) {
    // ddl/dcl execution process modified the session's query_timeout and trx_timeout, need to restore after execution
    int tmp_ret = ret;
    ObObj ori_query_timeout_obj;
    ObObj ori_trx_timeout_obj;
    ori_query_timeout_obj.set_int(ori_query_timeout);
    ori_trx_timeout_obj.set_int(ori_trx_timeout);
    if (OB_ISNULL(my_session)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_ISNULL(ctx.get_sql_exec_ctx().schema_service_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(my_session->update_sys_variable(
                       share::SYS_VAR_OB_QUERY_TIMEOUT,
                       ori_query_timeout_obj))) {
    } else if (OB_FAIL(my_session->update_sys_variable(
                       share::SYS_VAR_OB_TRX_TIMEOUT,
                       ori_trx_timeout_obj))) {
    } else if (OB_FAIL(ctx.get_sql_exec_ctx().schema_service_->get_runtime_schema_guard(
                       *(ctx.get_sql_ctx()->schema_guard_)))) {
    }
    if (OB_FAIL(tmp_ret)) {
      // overwrite ret
      ret = tmp_ret;
    }
  }

  return ret;
}

#undef DEFINE_EXECUTE_CMD

}/* ns sql*/
}/* ns oceanbase */
