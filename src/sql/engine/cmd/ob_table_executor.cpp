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

#define USING_LOG_PREFIX SQL_ENG
#include "rust/config.h"
#include <inttypes.h>
#include "common/ob_timeout_ctx.h"
#include "lib/stat/ob_diagnostic_info_guard.h"
#include "share/ob_server_struct.h"
#include "sql/engine/cmd/ob_table_executor.h"
#include "query/command/ob_root_command_service.h"
#include "share/ob_local_ddl_serial_call.h"
#include "query/runtime/ob_query_runtime_environment.h"
#include "query/session/ob_inner_sql_connection_access.h"
#include "sql/engine/expr/ob_expr_regexp_context.h"  // ObExprRegexpSessionVariables (unity regroup)
#include "sql/engine/cmd/ob_index_executor.h"
#include "sql/engine/cmd/ob_ddl_executor_util.h"
#include "sql/resolver/ddl/create_table_command.h"
#include "sql/resolver/ddl/ob_create_table_stmt.h"
#include "sql/resolver/ddl/ob_create_view_resolver.h"
#include "sql/resolver/ddl/alter_table_command.h"
#include "sql/resolver/ddl/ob_alter_table_stmt.h"
#include "sql/resolver/ddl/table_mutation_command.h"
#include "sql/resolver/ddl/table_copy_command.h"
#include "sql/resolver/dml/ob_delete_resolver.h"
#include "sql/engine/cmd/ob_partition_executor_utils.h"

#include "sql/printer/ob_select_stmt_printer.h"
#include "share/ob_structured_event_logger.h"
namespace oceanbase
{
using namespace common;
using namespace share;
using namespace share::schema;
using namespace observer;
namespace sql
{

ObCreateTableExecutor::ObCreateTableExecutor()
{
}

ObCreateTableExecutor::~ObCreateTableExecutor()
{
}

int ObCreateTableExecutor::ObInsSQLPrinter::inner_print(char *buf, int64_t buf_len, int64_t &res_len)
{
  int ret = OB_SUCCESS;
  const char sep_char = '`';
  const ObSelectStmt *select_stmt = NULL;
  int64_t pos1 = 0;

  if (OB_ISNULL(stmt_) || OB_ISNULL(select_stmt= stmt_->get_sub_select())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const char *insert_str = NULL;
    const int64_t parallel_str_max_len = 256;
    char parallel_str[parallel_str_max_len] = {0};
    int64_t parallel_str_pos = 0;
    const char *osg_str = NULL;
    const auto *request = static_cast<const CreateTableCommandStmt *>(stmt_)->creation_request();
    using InsertMode = command::CreationInsertMode;
    const auto mode = request == nullptr ? InsertMode::NotAQuery : request->creation_insert_mode();
    if (mode == InsertMode::NotAQuery) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      insert_str = mode == InsertMode::Insert ? "insert"
          : mode == InsertMode::IgnoreDuplicates ? "insert ignore" : "replace";
      osg_str = do_osg_ ? "GATHER_OPTIMIZER_STATISTICS" : "NO_GATHER_OPTIMIZER_STATISTICS";
      if (stmt_->get_has_parallel_hint() &&
          OB_FAIL(databuff_printf(parallel_str, parallel_str_max_len, parallel_str_pos,
                                  "PARALLEL(%" PRId64 ")", stmt_->get_parallelism()))) {
      }
    }
    if (OB_FAIL(ret)) {

    } else if (OB_FAIL(databuff_printf(buf, buf_len, pos1,
                                       "%s /*+ ENABLE_PARALLEL_DML %s %s */ into %c%.*s%c.%c%.*s%c",
                                       insert_str,
                                       parallel_str,
                                       osg_str,
                                       sep_char,
                                       stmt_->get_database_name().length(),
                                       stmt_->get_database_name().ptr(),
                                       sep_char,
                                       sep_char,
                                       stmt_->get_table_name().length(),
                                       stmt_->get_table_name().ptr(),
                                       sep_char
                                       ))) {
    }
  }
  if (OB_FAIL(ret)) {
    //do nothing
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < select_stmt->get_select_item_size(); ++i) {
      const SelectItem &select_item = select_stmt->get_select_item(i);
      if (OB_FAIL(databuff_printf(buf, buf_len, pos1, (0 == i)? "(": ", "))) {
      } else { /* do nothing */ }
      if (OB_SUCC(ret)) {
        if (!select_item.alias_name_.empty()) {
          if (OB_FAIL(databuff_printf(buf, buf_len, pos1, "%c%.*s%c", sep_char, LEN_AND_PTR(select_item.alias_name_), sep_char))) {
          } else { /* do nothing */ }
        } else {
          if (OB_FAIL(databuff_printf(buf, buf_len, pos1, "%c%.*s%c", sep_char, LEN_AND_PTR(select_item.expr_name_), sep_char))) {
          } else { /* do nothing */ }
        }
      } else { /* do nothing */ }
    }
  }

  if (OB_SUCC(ret)) {
    ObSelectStmtPrinter select_stmt_printer(buf, buf_len, &pos1, select_stmt,
                                            schema_guard_,
                                            print_params_,
                                            param_store_,
                                            true);
    select_stmt_printer.set_is_first_stmt_for_hint(true);  // need print global hint
    if (OB_FAIL(databuff_printf(buf, buf_len, pos1, ") "))) {
    } else if (OB_FAIL(select_stmt_printer.do_print())) {
    } else {
      res_len = pos1;
      LOG_INFO("[CTAS] successfully print sql", "sql", buf);
    }
  }
  return ret;
}
// Prepare query insertion script
int ObCreateTableExecutor::prepare_ins_arg(ObCreateTableStmt &stmt,
                                           const ObSQLSessionInfo *my_session,
                                           ObSchemaGetterGuard *schema_guard,
                                           const ParamStore *param_store,
                                           ObSqlString &ins_sql) // out, final query insert statement
{
  int ret = OB_SUCCESS;
  ObArenaAllocator allocator("CreateTableExec");
  char *buf = static_cast<char*>(allocator.alloc(OB_MAX_SQL_LENGTH));
  int64_t buf_len = OB_MAX_SQL_LENGTH;
  int64_t pos1 = 0;
  bool no_osg_hint = false;
  bool online_sys_var = false;
  ObSelectStmt *select_stmt = stmt.get_sub_select();
  ObObjPrintParams obj_print_params(select_stmt->get_query_ctx()->get_timezone_info());
  obj_print_params.print_origin_stmt_ = true;
  if (OB_ISNULL(buf)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    LOG_ERROR("allocate memory failed");
  } else if (OB_ISNULL(select_stmt) || OB_ISNULL(select_stmt->get_query_ctx()) || OB_ISNULL(my_session)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    //get hint
    no_osg_hint = select_stmt->get_query_ctx()->get_global_hint().has_no_gather_opt_stat_hint();

    //get system variable
    ObObj online_sys_var_obj;
    if (OB_FAIL(my_session->get_sys_variable(SYS_VAR__OPTIMIZER_GATHER_STATS_ON_LOAD, online_sys_var_obj))) {
    } else {
      online_sys_var = online_sys_var_obj.get_bool();
    }
  }

  if (OB_SUCC(ret)) {
    ObInsSQLPrinter sql_printer(&stmt, schema_guard, obj_print_params, param_store, !no_osg_hint && online_sys_var);
    ObString sql;
    if (OB_FAIL(sql_printer.do_print(allocator, sql))) {
    } else if (OB_FAIL(ins_sql.append(sql))){
    }
  }

  if (OB_SUCC(ret)) {
    ObString converted_sql = ins_sql.string();
    if (OB_FAIL(ObSQLUtils::convert_sql_text_from_schema_for_resolve(allocator,
                                                                     my_session->get_dtc_params(),
                                                                     converted_sql,
                                                                     ObCharset::COPY_STRING_ON_SAME_CHARSET))) {
    } else if (OB_FAIL(ins_sql.assign(converted_sql))) {
    }
  }
  return ret;
}
// Prepare alter table parameters
int ObCreateTableExecutor::prepare_alter_arg(ObCreateTableStmt &stmt,
                                             const ObSQLSessionInfo *my_session,
                                             const ObString &create_table_name,
                                             obcall::ObAlterTableArg &alter_table_arg) //out, final alter table arg, set session_id = 0;
{
  int ret = OB_SUCCESS;
  const obcall::ObCreateTableArg &create_table_arg = stmt.get_create_table_arg();
  ObTableSchema &table_schema = const_cast<obcall::ObCreateTableArg&>(create_table_arg).schema_;
  AlterTableSchema *alter_table_schema = &alter_table_arg.alter_table_schema_;
  table_schema.set_session_id(my_session->get_sessid_for_table());
  alter_table_arg.session_id_ = my_session->get_sessid_for_table();
  alter_table_schema->alter_type_ = OB_DDL_ALTER_TABLE;
  alter_table_arg.is_inner_ = my_session->is_inner();

  if (OB_FAIL(alter_table_arg.tz_info_wrap_.deep_copy(my_session->get_tz_info_wrap()))) {
  } else if (OB_FAIL(alter_table_schema->assign(table_schema))) {
  } else if (!table_schema.is_mysql_tmp_table()
             && FALSE_IT(alter_table_schema->set_session_id(0))) {
    //impossible
  } else if (OB_FAIL(alter_table_schema->set_origin_table_name(stmt.get_table_name()))) {
  } else if (OB_FAIL(alter_table_schema->set_origin_database_name(stmt.get_database_name()))) {
  } else if (OB_FAIL(alter_table_schema->set_table_name(create_table_name))) {
  } else if (OB_FAIL(alter_table_schema->set_database_name(stmt.get_database_name()))) {
  } else if (!table_schema.is_mysql_tmp_table()
             && OB_FAIL(alter_table_schema->alter_option_bitset_.add_member(obcall::ObAlterTableArg::SESSION_ID))) {
  } else if (OB_FAIL(alter_table_schema->alter_option_bitset_.add_member(obcall::ObAlterTableArg::TABLE_NAME))) {
  }
  return ret;
}
// Prepare drop table parameters
int ObCreateTableExecutor::prepare_drop_arg(const ObCreateTableStmt &stmt,
                                            const ObSQLSessionInfo *my_session,
                                            obcall::ObTableItem &table_item,
                                            obcall::ObDropTableArg &drop_table_arg) // out, drop table arguments
{
  int ret = OB_SUCCESS;
  const ObString &db_name = stmt.get_database_name();
  const ObString &tab_name = stmt.get_table_name();
  drop_table_arg.if_exist_ = true;

  drop_table_arg.to_recyclebin_ = false;
  drop_table_arg.table_type_ = USER_TABLE;
  drop_table_arg.session_id_ = my_session->get_sessid_for_table();

  int64_t foreign_key_checks = 0;
  my_session->get_foreign_key_checks(foreign_key_checks);
  drop_table_arg.foreign_key_checks_ = foreign_key_checks;
  table_item.database_name_ = db_name;
  table_item.table_name_ = tab_name;
  if (OB_FAIL(my_session->get_name_case_mode(table_item.mode_))) {
  } else if (OB_FAIL(drop_table_arg.tables_.push_back(table_item))) {
  }
  return ret;
}
namespace command
{
struct CreateTableStaging
{
  ObArenaAllocator allocator{"CreateTableExec"};
  ObString original_query;
  ObSqlString insert_sql{};
  obcall::ObAlterTableArg publish;
  obcall::ObDropTableArg discard;
  obcall::ObCreateTableRes result;
};

struct CreateTableExecutionAdapter
{
  ObExecContext &execution;
  ObCreateTableStmt &statement;
  ObCreateTableExecutor &executor;
  obcall::ObCreateTableRes &result;
  CreateTableStaging *staging = nullptr;

  int prepare()
  {
    int ret = OB_SUCCESS;
    if (OB_FAIL(ObPartitionExecutorUtils::calc_values_exprs(execution, statement))) {
    } else {
      ret = executor.set_index_arg_list(execution, statement);
    }
    return ret;
  }

  int prepare_staging(const ObString &name)
  {
    int ret = OB_SUCCESS;
    auto *session = execution.get_my_session();
    auto *plan = execution.get_physical_plan_ctx();
    ObString final_name;
    obcall::ObTableItem item;
    auto &schema = statement.get_create_table_arg().schema_;
    OZ(ob_write_string(staging->allocator, schema.get_table_name_str(), final_name));
    OZ(schema.set_table_name(name));
    OZ(executor.prepare_ins_arg(statement, session, execution.get_sql_ctx()->schema_guard_,
        &plan->get_param_store(), staging->insert_sql));
    OZ(executor.prepare_alter_arg(statement, session, final_name, staging->publish));
    OZ(executor.prepare_drop_arg(statement, session, item, staging->discard));
    return ret;
  }
};

int32_t prepare_table_write(CreateTableExecutionAdapter &ctx) noexcept
{
  return ctx.prepare();
}

int32_t release_table_definition_snapshot(CreateTableExecutionAdapter &ctx) noexcept
{
  return ctx.execution.get_sql_ctx()->schema_guard_->reset();
}

CreatedTableFact write_created_table(CreateTableExecutionAdapter &ctx) noexcept
{
  auto &result = ctx.staging == nullptr ? ctx.result : ctx.staging->result;
  const int ret = share::local_ddl_serial_call([&] {
    return ctx.execution.root_command_service().create_table(ctx.statement.get_create_table_arg(), result);
  });
  return {ret, result.table_id_, result.schema_version_, result.schema_version_ != OB_INVALID_VERSION,
      result.do_nothing_};
}

StagingSessionFact begin_create_staging(CreateTableExecutionAdapter &ctx) noexcept
{
  int ret = OB_SUCCESS;
  auto *session = ctx.execution.get_my_session();
  uint32_t session_id = 0;
  int64_t timestamp = 0;
  CK(OB_NOT_NULL(ctx.execution.get_sql_proxy()), OB_NOT_NULL(session), OB_NOT_NULL(GCTX.schema_service_),
      OB_NOT_NULL(ctx.execution.get_physical_plan_ctx()), OB_NOT_NULL(ctx.execution.get_sql_ctx()));
  OZ(ob_write_string(ctx.staging->allocator, session->get_current_query_string(), ctx.staging->original_query));
  if (OB_SUCC(ret)) {
    session_id = session->get_server_sid();
    timestamp = ObTimeUtility::current_time();
  }
  return {ret, session_id, timestamp};
}

int32_t prepare_create_staging(CreateTableExecutionAdapter &ctx, rust::Slice<const uint8_t> name) noexcept
{
  return ctx.prepare_staging(syntax_text(name));
}

int32_t refresh_created_table(CreateTableExecutionAdapter &, int64_t version) noexcept
{
  return GCTX.schema_service_->async_refresh_schema(version);
}

StagingPopulationFact populate_created_table(CreateTableExecutionAdapter &ctx) noexcept
{
  int ret = OB_SUCCESS;
  int64_t affected_rows = 0;
  auto *session = ctx.execution.get_my_session();
  const bool temporary = ctx.statement.get_create_table_arg().schema_.is_mysql_tmp_table();
  const bool set_autocommit = !temporary || !session->is_in_transaction();
  bool original_autocommit = false;
  ObBasicSessionInfo::UserScopeGuard user_scope_guard(session->get_sql_scope_flags());
  common::sqlclient::ObISQLConnection *connection = nullptr;
  common::sqlclient::ObISQLConnectionGuard guard;
  if (OB_FAIL(session->get_autocommit(original_autocommit))) {
  } else if (set_autocommit && !original_autocommit && OB_FAIL(session->set_autocommit(true))) {
    LOG_WARN("failed to set autocommit", K(ret));
  } else {
    if (OB_FAIL(query::ObInnerSQLConnectionAccess::create_connection_with_external_session(session, guard))) {
    } else if (OB_ISNULL(connection = guard.get_ptr())) {
      ret = OB_INNER_STAT_ERROR;
    } else if (OB_FAIL(connection->execute_write(ctx.staging->insert_sql.ptr(), affected_rows, true))) {
    }
    if (set_autocommit && !original_autocommit) {
      const int restore = session->set_autocommit(original_autocommit);
      if (restore != OB_SUCCESS) {
        LOG_WARN("failed to restore autocommit", K(restore), K(ret));
        if (OB_SUCC(ret)) {
          ret = restore;
        }
      }
    }
    guard.reset();
  }
  return {ret, affected_rows};
}

void before_created_table_publication(CreateTableExecutionAdapter &) noexcept
{
  DEBUG_SYNC(BEFORE_EXECUTE_CTAS_CLEAR_SESSION_ID);
}

StagingPublicationFact publish_created_table(CreateTableExecutionAdapter &ctx) noexcept
{
  obcall::ObAlterTableRes result;
  const int ret = share::local_ddl_serial_call([&] {
    return ctx.execution.root_command_service().alter_table(ctx.staging->publish, result);
  });
  return {ret, ret == OB_EAGAIN};
}

int32_t check_created_table_retry(CreateTableExecutionAdapter &) noexcept
{
  return THIS_WORKER.get_timeout_remain() <= 0 ? OB_TIMEOUT : THIS_WORKER.check_status();
}

void drop_create_staging(CreateTableExecutionAdapter &ctx) noexcept
{
  ctx.execution.get_my_session()->update_last_active_time();
  obcall::ObDDLRes result;
  const int ret = share::local_ddl_serial_call([&] {
    return ctx.execution.root_command_service().drop_table(ctx.staging->discard, result);
  });
  if (ret == OB_SUCCESS) {
    LOG_INFO("dropped staging table after failed CREATE TABLE AS SELECT");
  }
}

bool is_create_table_duplicate(int32_t code) noexcept
{
  return code == OB_ERR_TABLE_EXIST;
}

void set_created_table_rows(CreateTableExecutionAdapter &ctx, int64_t rows) noexcept
{
  ctx.execution.get_physical_plan_ctx()->set_affected_rows(rows);
}

void record_create_staging(CreateTableExecutionAdapter &ctx, int32_t code) noexcept
{
  char table_info[256];
  snprintf(table_info, sizeof(table_info), "table_id:%" PRId64 ", hidden_table_id:%" PRId64,
      ctx.staging->publish.table_id_, ctx.staging->publish.hidden_table_id_);
  SERVER_EVENT_ADD("ddl", "create table as select execute finish", "ret", code, "trace_id",
      *ObCurTraceId::get_trace_id(), "rpc_dst", GCTX.self_addr(), "table_info", table_info,
      "schema_version", ctx.staging->result.schema_version_);
  SQL_ENG_LOG(INFO, "finish create table execute.", K(code), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));
}

int32_t restore_create_query(CreateTableExecutionAdapter &ctx) noexcept
{
  return ctx.execution.get_my_session()->store_query_string(ctx.staging->original_query);
}
} // namespace command

namespace command
{
struct ViewSubmissionAdapter
{
  ObExecContext &execution;
  obcall::ObCreateTableArg &arg;
  obcall::ObCreateTableRes &result;
};

int32_t write_view_schema(ViewSubmissionAdapter &ctx, ViewOperation operation) noexcept
{
  int ret = OB_SUCCESS;
  ctx.arg.if_not_exist_ = operation != ViewOperation::Create;
  ctx.arg.is_alter_view_ = operation == ViewOperation::Alter;
  if (OB_FAIL(ctx.execution.get_sql_ctx()->schema_guard_->reset())) {
  } else {
    ret = share::local_ddl_serial_call([&] {
      return ctx.execution.root_command_service().create_table(ctx.arg, ctx.result);
    });
  }
  return ret;
}
} // namespace command

int CreateViewStmt::submit(ObExecContext &ctx, obcall::ObCreateTableRes &result)
{
  command::ViewSubmissionAdapter adapter{ctx, get_create_table_arg(), result};
  return binding_ ? (*binding_)->execute_view(adapter) : OB_ERR_UNEXPECTED;
}

int ObCreateTableExecutor::execute(ObExecContext &ctx, ObCreateTableStmt &stmt)
{
  int ret = OB_SUCCESS;
  ObSqlExecutorCtx *task_exec_ctx = NULL;
  obcall::ObCreateTableRes res;
  obcall::ObCreateTableArg &create_table_arg = stmt.get_create_table_arg();
  ObString first_stmt;
  const ObTableSchema &table_schema = create_table_arg.schema_;
  ObSQLSessionInfo *my_session = ctx.get_my_session();

  if (OB_ISNULL(my_session)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(stmt.get_first_stmt(first_stmt))) {
  }

  if (OB_FAIL(ret)) {
  } else {
    create_table_arg.is_inner_ = my_session->is_inner();
    const_cast<obcall::ObCreateTableArg&>(create_table_arg).ddl_stmt_str_ = first_stmt;
    if (OB_ISNULL(task_exec_ctx = GET_SQL_EXECUTOR_CTX(ctx))) {
      ret = OB_NOT_INIT;
    } else if (stmt.is_view_stmt()) {
      if (OB_FAIL(ObPartitionExecutorUtils::calc_values_exprs(ctx, stmt))) {
      } else if (OB_FAIL(set_index_arg_list(ctx, stmt))) {
      } else {
        ret = static_cast<CreateViewStmt &>(stmt).submit(ctx, res);
      }
    } else {
      auto &command_stmt = static_cast<CreateTableCommandStmt &>(stmt);
      const auto *request = command_stmt.creation_request();
      command::CreateTableExecutionAdapter adapter{ctx, stmt, *this, res};
      if (OB_ISNULL(request)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (request->creation_insert_mode() == command::CreationInsertMode::NotAQuery) {
        ret = request->execute_table_creation(adapter);
      } else {
        HEAP_VAR(command::CreateTableStaging, staging) {
          adapter.staging = &staging;
          ret = request->execute_table_creation(adapter);
        }
      }
    }
    SERVER_EVENT_ADD("ddl", "create table execute finish",
      "ret", ret,
      "trace_id", *ObCurTraceId::get_trace_id(),
      "rpc_dst", GCTX.self_addr(),
      "table_info", res.table_id_,
      "schema_version", res.schema_version_);
    SQL_ENG_LOG(INFO, "finish create table execute.", K(ret), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));

    // only CTAS or create temporary table will make session_id != 0. If such table detected, set
    // need ctas cleanup task anyway to do some cleanup jobs
    if (0 != table_schema.get_session_id()) {
      query::request_query_ctas_cleanup(
          ctx.get_query_runtime_environment());
    }
  }
  return ret;
}

int ObCreateTableExecutor::set_index_arg_list(ObExecContext &ctx, ObCreateTableStmt &stmt)
{
  int ret = OB_SUCCESS;
  obcall::ObCreateTableArg &create_table_arg = const_cast<obcall::ObCreateTableArg &>(stmt.get_create_table_arg());
  if (stmt.get_index_partition_resolve_results().count()
      != stmt.get_index_arg_list().count()) {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < stmt.get_index_arg_list().count(); i++) {
    HEAP_VAR(ObCreateIndexStmt, index_stmt) {
      ObPartitionResolveResult &resolve_result = stmt.get_index_partition_resolve_results().at(i);
      index_stmt.get_part_fun_exprs() = resolve_result.get_part_fun_exprs();
      index_stmt.get_part_values_exprs() = resolve_result.get_part_values_exprs();
      index_stmt.get_subpart_fun_exprs() = resolve_result.get_subpart_fun_exprs();
      index_stmt.get_template_subpart_values_exprs() = resolve_result.get_template_subpart_values_exprs();
      index_stmt.get_individual_subpart_values_exprs() = resolve_result.get_individual_subpart_values_exprs();
      if (OB_FAIL(index_stmt.get_create_index_arg().assign(stmt.get_index_arg_list().at(i)))) {
      } else if (OB_FAIL(ObPartitionExecutorUtils::calc_values_exprs(ctx, index_stmt))) {
      } else if (OB_FAIL(create_table_arg.index_arg_list_.push_back(index_stmt.get_create_index_arg()))) {
      }
    }
  }
  return ret;
}

ObAlterTableExecutor::ObAlterTableExecutor()
{
}

ObAlterTableExecutor::~ObAlterTableExecutor()
{
}

int ObAlterTableExecutor::refresh_schema_for_table()
{
  int ret = OB_SUCCESS;
  share::schema::ObSchemaGetterGuard schema_guard;
  const ObGlobalContext &gctx = GCTX;
  ObMultiVersionSchemaService *schema_service = gctx.schema_service_;
  int64_t local_version = OB_INVALID_VERSION;
  int64_t global_version = OB_INVALID_VERSION;

  if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_service->get_runtime_refreshed_schema_version(
          local_version))) {
  } else if (OB_FAIL(schema_service->get_published_schema_version(
          global_version))) {
  } else if (local_version < global_version) {
    LOG_INFO("try to refresh schema", K(local_version), K(global_version));
    // force refresh schema latest version
    if (OB_FAIL(schema_service->refresh_and_add_schema())) {
    }
  }
  return ret;
}

namespace command
{
struct AlterTableExecutionAdapter
{
  int observe_index(obcall::ObCreateIndexArg &index, size_t position);

  ObExecContext &execution;
  ObAlterTableStmt &statement;
  ObAlterTableExecutor &executor;
  ObString ddl_sql;
  obcall::ObAlterTableRes result;
  ObSArray<obcall::ObIndexArg *> original_indexes;

  AlterTableExecutionAdapter(ObExecContext &execution, ObAlterTableStmt &statement,
      ObAlterTableExecutor &executor, const ObString &ddl_sql)
    : execution(execution), statement(statement), executor(executor), ddl_sql(ddl_sql)
  {}

  int prepare()
  {
    int ret = OB_SUCCESS;
    auto &request = statement.get_alter_table_arg();
    auto *session = execution.get_my_session();
    if (session == nullptr) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      request.ddl_stmt_str_ = ddl_sql;
      statement.get_exchange_partition_arg().ddl_stmt_str_ = ddl_sql;
      request.sql_mode_ = session->get_sql_mode();
      request.parallelism_ = statement.get_parallelism();
      OZ(executor.check_alter_partition(execution, statement, request));
      OZ(executor.check_alter_part_key(execution, request));
      OZ(executor.set_index_arg_list(execution, statement));
      if (OB_SUCC(ret)) {
        if (request.session_id_ == OB_INVALID_ID && session->get_sessid_for_table() != 0) {
          request.session_id_ = session->get_sessid_for_table();
        }
        int64_t foreign_key_checks = 0;
        session->get_foreign_key_checks(foreign_key_checks);
        request.foreign_key_checks_ = foreign_key_checks;
      }
    }
    return ret;
  }

  int check_version()
  {
    return executor.populate_based_schema_obj_info_(statement.get_alter_table_arg());
  }

  int refresh_schema()
  {
    return executor.refresh_schema_for_table();
  }
};

PreparedAlterationFact prepare_alter_table(AlterTableExecutionAdapter &ctx) noexcept
{
  PreparedAlterationFact fact{};
  fact.code = ctx.prepare();
  fact.constraints = AlterConstraintMode::None;
  if (fact.code == OB_SUCCESS) {
    const auto &request = ctx.statement.get_alter_table_arg();
    using Arg = obcall::ObAlterTableArg;
    fact.update_global_indexes = request.is_update_global_indexes_;
    fact.drop_or_truncate_partition = request.alter_part_type_ == Arg::DROP_PARTITION
        || request.alter_part_type_ == Arg::DROP_SUB_PARTITION
        || request.alter_part_type_ == Arg::TRUNCATE_PARTITION
        || request.alter_part_type_ == Arg::TRUNCATE_SUB_PARTITION;
    if (request.alter_constraint_type_ == Arg::ADD_CONSTRAINT) {
      fact.constraints = AlterConstraintMode::Add;
    } else if (request.alter_constraint_type_ == Arg::ALTER_CONSTRAINT_STATE) {
      fact.constraints = AlterConstraintMode::ChangeState;
    }
    if (request.foreign_key_checks_ && request.foreign_key_arg_list_.count() == 1) {
      const auto &key = request.foreign_key_arg_list_.at(0);
      fact.has_foreign_key = true;
      fact.modify_fk_state = key.is_modify_fk_state_;
      fact.modify_fk_validation = key.is_modify_validate_flag_;
      fact.foreign_key_validated = key.validate_flag_;
    }
  }
  return fact;
}

rust::Vec<AlterConstraintFact> alter_constraint_facts(const AlterTableExecutionAdapter &ctx) noexcept
{
  rust::Vec<AlterConstraintFact> facts;
  const auto &schema = ctx.statement.get_alter_table_arg().alter_table_schema_;
  for (auto iter = schema.constraint_begin(); iter != schema.constraint_end(); ++iter) {
    const auto &constraint = **iter;
    AlterConstraintKind kind = AlterConstraintKind::Unknown;
    if (constraint.get_constraint_type() == CONSTRAINT_TYPE_CHECK) {
      kind = AlterConstraintKind::Check;
    } else if (constraint.get_constraint_type() == CONSTRAINT_TYPE_NOT_NULL) {
      kind = AlterConstraintKind::NotNull;
    }
    const auto count = static_cast<size_t>(constraint.get_column_cnt());
    facts.push_back({kind, constraint.is_validated(), constraint.get_is_modify_validate_flag(), count,
        count == 1 && *constraint.cst_col_begin() != OB_INVALID_ID});
  }
  return facts;
}

void omit_constraint_validation(AlterTableExecutionAdapter &ctx, size_t constraint) noexcept
{
  auto &schema = ctx.statement.get_alter_table_arg().alter_table_schema_;
  const auto position = schema.constraint_begin() + constraint;
  (*position)->set_need_validate_data(false);
}

AlterIndexActions read_alter_index_actions(AlterTableExecutionAdapter &ctx) noexcept
{
  int ret = OB_SUCCESS;
  AlterIndexActions result{};
  OZ(ctx.original_indexes.assign(ctx.statement.get_alter_table_arg().index_arg_list_));
  for (int64_t i = 0; OB_SUCC(ret) && i < ctx.original_indexes.count(); ++i) {
    const auto *action = ctx.original_indexes.at(i);
    if (OB_ISNULL(action)) {
      ret = OB_INVALID_ARGUMENT;
    } else if (action->index_action_type_ == obcall::ObIndexArg::ADD_INDEX) {
      const auto type = static_cast<const obcall::ObCreateIndexArg *>(action)->index_type_;
      const bool observed = type != INDEX_TYPE_PRIMARY && !is_fts_index(type) && !is_multivalue_index(type);
      result.actions.push_back(observed ? AlterIndexAction::AddObserved : AlterIndexAction::AddInternal);
    } else if (action->index_action_type_ == obcall::ObIndexArg::DROP_INDEX) {
      result.actions.push_back(AlterIndexAction::Drop);
    } else {
      result.actions.push_back(AlterIndexAction::Other);
    }
  }
  result.code = ret;
  return result;
}

static AlterationSubmissionFact alteration_result(int code, const obcall::ObAlterTableRes &response)
{
  AlterationSubmissionFact result{};
  result.code = code;
  if (code == OB_SUCCESS) {
    result.primary_task = response.task_id_;
    result.retry = response.ddl_need_retry_at_executor_;
    result.rebuild = is_double_table_long_running_ddl(response.ddl_type_)
        || is_simple_table_long_running_ddl(response.ddl_type_);
    result.instant_drop_with_lob = response.ddl_type_ == ObDDLType::DDL_DROP_COLUMN_INSTANT
        && response.task_id_ > 0;
    result.verify_indexes = is_create_index(response.ddl_type_) || response.ddl_type_ == DDL_NORMAL_TYPE;
    result.index_results = response.res_arg_array_.count();
    for (int64_t i = 0; i < response.ddl_res_array_.count(); ++i) {
      result.tasks.push_back(response.ddl_res_array_.at(i).task_id_);
    }
  }
  return result;
}

AlterationSubmissionFact submit_alteration(AlterTableExecutionAdapter &ctx, rust::Slice<const size_t> order) noexcept
{
  int ret = OB_SUCCESS;
  auto &request = ctx.statement.get_alter_table_arg();
  request.index_arg_list_.reset();
  for (const auto index : order) {
    if (index >= static_cast<size_t>(ctx.original_indexes.count())) {
      ret = OB_ERR_UNEXPECTED;
      break;
    }
    auto *action = ctx.original_indexes.at(index);
    if (action->index_action_type_ == obcall::ObIndexArg::DROP_INDEX) {
      static_cast<obcall::ObDropIndexArg *>(action)->is_add_to_scheduler_ = true;
    }
    if (OB_FAIL(request.index_arg_list_.push_back(action))) {
      break;
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(ctx.check_version())) {
    } else {
      request.data_version_ = DATA_CURRENT_VERSION;
    }
    DEBUG_SYNC(BEFORE_SEND_ALTER_TABLE);
    OZ(share::local_ddl_serial_call([&] { return ctx.execution.root_command_service().alter_table(request, ctx.result); }));
    if (OB_SUCC(ret)) {
      request.based_schema_object_infos_.reset();
    }
  }
  return alteration_result(ret, ctx.result);
}

AlterationSubmissionFact submit_partition_exchange(AlterTableExecutionAdapter &ctx) noexcept
{
  int ret = OB_SUCCESS;
  auto &request = ctx.statement.get_exchange_partition_arg();
  if (!request.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(share::local_ddl_serial_call([&] {
      return ctx.execution.root_command_service().exchange_partition(request, ctx.result);
    }))) {
  } else {
    request.based_schema_object_infos_.reset();
  }
  return alteration_result(ret, ctx.result);
}

int32_t wait_alter_task(AlterTableExecutionAdapter &ctx, int64_t task, bool retry, bool cancellable) noexcept
{
  return ObDDLExecutorUtil::wait_ddl_finish(task, retry, ctx.execution.get_my_session(),
      *ctx.execution.get_query_runtime_environment(), ctx.execution.local_command_service(), cancellable);
}

int32_t refresh_alter_schema(AlterTableExecutionAdapter &ctx) noexcept
{
  return ctx.refresh_schema();
}

int AlterTableExecutionAdapter::observe_index(obcall::ObCreateIndexArg &index, size_t position)
{
  const auto &details = result.res_arg_array_.at(position);
  index.index_schema_.set_table_id(details.schema_id_);
  index.index_schema_.set_schema_version(details.schema_version_);
  ObCreateIndexExecutor observer;
  return observer.sync_check_index_status(*execution.get_my_session(), execution.root_command_service(),
      index, result, execution.get_allocator());
}

int32_t observe_alter_added_index(AlterTableExecutionAdapter &ctx, size_t action, size_t result) noexcept
{
  auto *index = static_cast<obcall::ObCreateIndexArg *>(ctx.original_indexes.at(action));
  return ctx.observe_index(*index, result);
}

int32_t observe_alter_partition_index(AlterTableExecutionAdapter &ctx, size_t result) noexcept
{
  int ret = OB_SUCCESS;
  SMART_VAR(obcall::ObCreateIndexArg, index) {
    ret = ctx.observe_index(index, result);
  }
  return ret;
}

int32_t discard_alter_added_index(AlterTableExecutionAdapter &ctx, size_t action, size_t result) noexcept
{
  int ret = OB_SUCCESS;
  const auto *index = static_cast<const obcall::ObCreateIndexArg *>(ctx.original_indexes.at(action));
  obcall::ObDropIndexArg request;
  obcall::ObDropIndexRes response;
  request.index_table_id_ = ctx.result.res_arg_array_.at(result).schema_id_;
  request.session_id_ = index->session_id_;
  request.index_name_ = index->index_name_;
  request.table_name_ = index->table_name_;
  request.database_name_ = index->database_name_;
  request.index_action_type_ = obcall::ObIndexArg::DROP_INDEX;
  request.is_add_to_scheduler_ = false;
  OZ(set_drop_index_stmt_str(request, ctx.execution.get_allocator()));
  OZ(share::local_ddl_serial_call([&] { return ctx.execution.root_command_service().drop_index(request, response); }));
  return ret;
}

void observe_failed_alter_index(AlterTableExecutionAdapter &ctx) noexcept
{
  bool finished = false;
  ObDDLExecutorUtil::wait_build_index_finish(ctx.result.task_id_, finished);
}
} // namespace command

int ObAlterTableExecutor::execute(ObExecContext &ctx, ObAlterTableStmt &stmt)
{
  int ret = OB_SUCCESS;
  ObString first_stmt;
  OZ(stmt.get_first_stmt(first_stmt));
  OV(GET_SQL_EXECUTOR_CTX(ctx) != nullptr, OB_NOT_INIT);
  if (OB_SUCC(ret)) {
    const auto *request = static_cast<const AlterTableCommandStmt &>(stmt).alteration_request();
    command::AlterTableExecutionAdapter adapter(ctx, stmt, *this, first_stmt);
    ret = request == nullptr ? OB_ERR_UNEXPECTED : request->execute_table_alteration(adapter);
    const auto &arg = stmt.get_alter_table_arg();
    char table_info[256];
    snprintf(table_info, sizeof(table_info), "table_id:%" PRId64 ", hidden_table_id:%" PRId64, arg.table_id_, arg.hidden_table_id_);
    SERVER_EVENT_ADD("ddl", "alter table execute finish", "ret", ret, "trace_id",
        *ObCurTraceId::get_trace_id(), "task_id", adapter.result.task_id_, "table_info", table_info,
        "schema_version", adapter.result.schema_version_);
    SQL_ENG_LOG(INFO, "finish alter table execute.", K(ret), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()), K(first_stmt));
  }
  return ret;
}

int ObAlterTableExecutor::resolve_alter_column_partition_expr(
    const share::schema::ObColumnSchemaV2 &col_schema,
    const share::schema::ObTableSchema &table_schema,
    ObSchemaGetterGuard &schema_guard,
    ObSQLSessionInfo &session_info,
    common::ObIAllocator &allocator,
    const bool is_sub_part,
    ObRawExprResType &dst_res_type)
{
  int ret = OB_SUCCESS;
  ObRawExpr *part_expr = NULL;
  ObRawExprFactory expr_factory(allocator);
  ObSchemaChecker schema_checker;
  if (OB_FAIL(schema_checker.init(schema_guard))) {
  } else {
    ObResolverParams resolver_ctx;
    ObStmtFactory stmt_factory(allocator);
    TableItem table_item;
    resolver_ctx.allocator_ = &allocator;
    resolver_ctx.schema_checker_ = &schema_checker;
    resolver_ctx.session_info_ = &session_info;
    resolver_ctx.disable_privilege_check_ = PRIV_CHECK_FLAG_DISABLE;
    resolver_ctx.expr_factory_ = &expr_factory;
    resolver_ctx.stmt_factory_ = &stmt_factory;
    resolver_ctx.query_ctx_ = stmt_factory.get_query_ctx();
    table_item.table_id_ = table_schema.get_table_id();
    table_item.ref_id_ = table_schema.get_table_id();
    table_item.type_ = TableItem::BASE_TABLE;
    // This is just to use the resolver to resolve the partition expr interface.
    // The resolver of any statement has this ability. The reason for using the delete
    // resolver is that the delete resolver is the simplest
    ObPartitionFuncType part_type;
    SMART_VAR (ObDeleteResolver, delete_resolver, resolver_ctx) {
      ObDeleteStmt *delete_stmt = delete_resolver.create_stmt<ObDeleteStmt>();
      CK (OB_NOT_NULL(delete_stmt));
      CK (OB_NOT_NULL(resolver_ctx.query_ctx_));
      OZ (delete_stmt->get_table_items().push_back(&table_item));
      OZ (delete_stmt->set_table_bit_index(table_schema.get_table_id()));
      if (!is_sub_part) {
        const ObString &part_str = table_schema.get_part_option().get_part_func_expr_str();
        part_type = table_schema.get_part_option().get_part_func_type();
        OZ (delete_resolver.resolve_partition_expr(table_item, table_schema,
        part_type, part_str, part_expr));
      } else {
        const ObString &part_str = table_schema.get_sub_part_option().get_part_func_expr_str();
        part_type = table_schema.get_sub_part_option().get_part_func_type();
        OZ (delete_resolver.resolve_partition_expr(table_item, table_schema,
        part_type, part_str, part_expr));
      }
      CK (OB_NOT_NULL(part_expr));
    }
  }
  if (OB_FAIL(ret)) {
  } else if (part_expr->is_column_ref_expr()) {
    ObColumnRefRawExpr *column_ref = static_cast<ObColumnRefRawExpr*>(part_expr);
    if (column_ref->get_column_id() == col_schema.get_column_id()) {
      if (OB_FAIL(ObRawExprUtils::init_column_expr(col_schema, &session_info, *column_ref))) {
      } else if (CS_TYPE_INVALID == column_ref->get_collation_type()) {
        column_ref->set_collation_type(table_schema.get_collation_type());
      }
    }
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < part_expr->get_param_count(); ++i) {
      ObRawExpr *sub_expr = part_expr->get_param_expr(i);
      if (OB_ISNULL(sub_expr)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (sub_expr->is_column_ref_expr()) {
        ObColumnRefRawExpr *column_ref = static_cast<ObColumnRefRawExpr*>(sub_expr);
        if (column_ref->get_column_id() == col_schema.get_column_id()) {
          if (OB_FAIL(ObRawExprUtils::init_column_expr(col_schema, &session_info, *column_ref))) {
          } else if (CS_TYPE_INVALID == column_ref->get_collation_type()) {
            column_ref->set_collation_type(table_schema.get_collation_type());
          }
        }
      }
    }
  }
  OZ (part_expr->formalize(&session_info));
  OX (dst_res_type = part_expr->get_result_type());
  return ret;
}

template<class T>
int ObAlterTableExecutor::calc_range_part_high_bound(
    const ObPartitionFuncType part_func_type,
    const ObString &col_name,
    const ObRawExprResType &dst_res_type,
    T &part,
    ObExecContext &ctx)
{
  int ret = OB_SUCCESS;
  ObExprCtx expr_ctx;
  ObAccuracy accuracy(dst_res_type.get_accuracy());
  const ObObjType fun_expr_type = dst_res_type.get_type();
  const ObCollationType fun_collation_type = dst_res_type.get_collation_type();
  ObObjType expected_obj_type = fun_expr_type;
  ObSEArray<ObObj, obcall::OB_DEFAULT_ARRAY_SIZE> range_partition_obj;
  if (OB_FAIL(ObSQLUtils::wrap_expr_ctx(stmt::T_ALTER_TABLE, ctx, ctx.get_allocator(), expr_ctx))) {
  } else {
    expr_ctx.cast_mode_ = CM_WARN_ON_FAIL; //always set to WARN_ON_FAIL to allow calculate
    const common::ObRowkey &row_key = part.get_high_bound_val();
    int64_t obj_cnt = row_key.get_obj_cnt();
    for (int64_t i = 0; OB_SUCC(ret) && i < obj_cnt; ++i) {
      const ObObj &src_obj = row_key.get_obj_ptr()[i];
      if (src_obj.is_max_value()) {
        if (OB_FAIL(range_partition_obj.push_back(src_obj))) {
        }
      } else {
        if (ob_is_integer_type(fun_expr_type)) {
          // Type promotion to int64 or uint64
          expected_obj_type = ob_is_int_tc(fun_expr_type) ? ObIntType : ObUInt64Type;
        }
        const ObObj *dst_obj = NULL;
        EXPR_DEFINE_CAST_CTX(expr_ctx, CM_NONE);
        cast_ctx.dest_collation_ = fun_collation_type;
        cast_ctx.res_accuracy_ = &accuracy;
        EXPR_CAST_OBJ_V2(expected_obj_type, src_obj, dst_obj);
        if (OB_SUCC(ret)) {
          if (OB_ISNULL(dst_obj)) {
            ret = OB_ERR_UNEXPECTED;
          } else if ((PARTITION_FUNC_TYPE_RANGE_COLUMNS == part_func_type
                    || PARTITION_FUNC_TYPE_LIST_COLUMNS == part_func_type)
                    && OB_FAIL(ObResolverUtils::check_partition_range_value_result_type(part_func_type,
                                                                                        dst_res_type,
                                                                                        col_name,
                                                                                        const_cast<ObObj&>(*dst_obj)))) {
          } else if (OB_FAIL(range_partition_obj.push_back(*dst_obj))) {
          }
        } else if (OB_ERR_UNEXPECTED != ret) {
          ret = OB_ERR_WRONG_TYPE_COLUMN_VALUE_ERROR;
          LOG_WARN("failed to cast obj", K(expected_obj_type), K(fun_expr_type), K(src_obj));
        }
      }
    }
    if (OB_SUCC(ret)) {
      ObRowkey high_rowkey(&range_partition_obj.at(0), range_partition_obj.count());
      part.reset_high_bound_val();
      if (OB_FAIL(part.set_high_bound_val(high_rowkey))) {
      }
    }
  }
  return ret;
}

int ObAlterTableExecutor::calc_range_values_exprs(
    const ObColumnSchemaV2 &col_schema,
    const share::schema::ObTableSchema &orig_table_schema,
    share::schema::ObTableSchema &new_table_schema,
    ObSchemaGetterGuard &schema_guard,
    ObSQLSessionInfo &session_info,
    common::ObIAllocator &allocator,
    ObExecContext &ctx,
    const bool is_subpart)
{
  int ret = OB_SUCCESS;
  ObRawExprResType dst_res_type;
  if (OB_FAIL(resolve_alter_column_partition_expr(col_schema, orig_table_schema, schema_guard,
              session_info, allocator, is_subpart, dst_res_type))) {
  } else if (is_subpart) {
    const int64_t part_num = new_table_schema.get_partition_num();
    const ObPartitionFuncType part_func_type = orig_table_schema.get_sub_part_option().get_part_func_type();
    ObPartition **part_array = new_table_schema.get_part_array();
    CK (OB_NOT_NULL(part_array));
    for (int64_t i = 0; i < part_num && OB_SUCC(ret); ++i) {
      ObPartition *part = part_array[i];
      CK (OB_NOT_NULL(part));
      CK (OB_NOT_NULL(part->get_subpart_array()));
      for (int64_t j = 0; OB_SUCC(ret) && j < part->get_subpartition_num(); j++) {
        ObSubPartition *sub_part = part->get_subpart_array()[j];
        CK (OB_NOT_NULL(sub_part));
        OZ (calc_range_part_high_bound(part_func_type,
                                       col_schema.get_column_name_str(),
                                       dst_res_type,
                                       *sub_part,
                                       ctx));
      }
      if (OB_SUCC(ret)) {
        if (OB_FAIL(ObPartitionExecutorUtils::check_increasing_range_value(part->get_subpart_array(),
                                                                           part->get_subpartition_num(),
                                                                           stmt::T_ALTER_TABLE))) {
        }
      }
    }
  } else {
    const int64_t part_num = new_table_schema.get_partition_num();
    const ObPartitionFuncType part_func_type = orig_table_schema.get_part_option().get_part_func_type();
    ObPartition **part_array = new_table_schema.get_part_array();
    CK (OB_NOT_NULL(part_array));
    for (int64_t i = 0; i < part_num && OB_SUCC(ret); ++i) {
      ObPartition *part = part_array[i];
      CK (OB_NOT_NULL(part));
      OZ (calc_range_part_high_bound(part_func_type,
                                     col_schema.get_column_name_str(),
                                     dst_res_type,
                                     *part,
                                     ctx));
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(ObPartitionExecutorUtils::check_increasing_range_value(part_array,
                                                                         part_num,
                                                                         stmt::T_ALTER_TABLE))) {
      }
    }
  }
  return ret;
}

template<class T>
int ObAlterTableExecutor::calc_list_part_rows(
    const ObPartitionFuncType part_func_type,
    const ObString &col_name,
    const ObRawExprResType &dst_res_type,
    const T &orig_part,
    T &new_part,
    ObExecContext &ctx,
    common::ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  ObExprCtx expr_ctx;
  const ObObjType fun_expr_type = dst_res_type.get_type();
  const ObCollationType fun_collation_type = dst_res_type.get_collation_type();
  ObObjType expected_obj_type = fun_expr_type;
  ObSEArray<ObObj, obcall::OB_DEFAULT_ARRAY_SIZE> range_partition_obj;
  if (OB_FAIL(ObSQLUtils::wrap_expr_ctx(stmt::T_ALTER_TABLE, ctx, ctx.get_allocator(), expr_ctx))) {
  } else {
    new_part.reset_list_row_values();
    expr_ctx.cast_mode_ = CM_WARN_ON_FAIL; //always set to WARN_ON_FAIL to allow calculate
    const common::ObIArray<common::ObNewRow>& row_list = orig_part.get_list_row_values();
    for (int64_t i = 0; OB_SUCC(ret) && i < row_list.count(); i ++) {
      const common::ObNewRow &row = row_list.at(i);
      for (int64_t j = 0; OB_SUCC(ret) && j < row.get_count(); ++j) {
        const ObObj &src_obj = row.get_cell(j);
        if (src_obj.is_max_value()) {
          if (OB_FAIL(range_partition_obj.push_back(src_obj))) {
          }
        } else {
          if (ob_is_integer_type(fun_expr_type)) {
            // Type promotion to int64 or uint64
            expected_obj_type = ob_is_int_tc(fun_expr_type) ? ObIntType : ObUInt64Type;
          }
          const ObObj *dst_obj = NULL;
          EXPR_DEFINE_CAST_CTX(expr_ctx, CM_NONE);
          cast_ctx.dest_collation_ = fun_collation_type;
          EXPR_CAST_OBJ_V2(expected_obj_type, src_obj, dst_obj);
          if (OB_SUCC(ret)) {
            if (OB_ISNULL(dst_obj)) {
              ret = OB_ERR_UNEXPECTED;
            } else if ((PARTITION_FUNC_TYPE_RANGE_COLUMNS == part_func_type
                      || PARTITION_FUNC_TYPE_LIST_COLUMNS == part_func_type)
                      && OB_FAIL(ObResolverUtils::check_partition_range_value_result_type(part_func_type,
                                                                                          dst_res_type,
                                                                                          col_name,
                                                                                          const_cast<ObObj&>(*dst_obj)))) {
            } else if (OB_FAIL(range_partition_obj.push_back(*dst_obj))) {
            }
          } else if (OB_ERR_UNEXPECTED != ret) {
            ret = OB_ERR_WRONG_TYPE_COLUMN_VALUE_ERROR;
            LOG_WARN("failed to cast obj", K(expected_obj_type), K(fun_expr_type), K(src_obj));
          }
        }
      }
      if (OB_SUCC(ret)) {
        ObNewRow row;
        ObObj* obj_array = (ObObj *)allocator.alloc(range_partition_obj.count() * sizeof(ObObj));
        CK (OB_NOT_NULL(obj_array));
        for (int64_t k = 0; OB_SUCC(ret) && k < range_partition_obj.count(); k ++) {
          new (obj_array + k) ObObj();
          obj_array[k] = (&range_partition_obj.at(0))[k];
        }
        OX (row.assign(obj_array, range_partition_obj.count()));
        OZ (new_part.add_list_row(row));
        OX (range_partition_obj.reuse());
      }
    }
  }
  return ret;
}

int ObAlterTableExecutor::calc_list_values_exprs(
    const ObColumnSchemaV2 &col_schema,
    const share::schema::ObTableSchema &orig_table_schema,
    share::schema::ObTableSchema &new_table_schema,
    ObSchemaGetterGuard &schema_guard,
    ObSQLSessionInfo &session_info,
    common::ObIAllocator &allocator,
    ObExecContext &ctx,
    const bool is_subpart)
{
  int ret = OB_SUCCESS;
  ObRawExprResType dst_res_type;
  if (OB_FAIL(resolve_alter_column_partition_expr(col_schema, orig_table_schema, schema_guard,
              session_info, allocator, is_subpart, dst_res_type))) {
  } else if (is_subpart) {
    const int64_t part_num = orig_table_schema.get_partition_num();
    const ObPartitionFuncType part_func_type = orig_table_schema.get_sub_part_option().get_part_func_type();
    ObPartition **orig_part_array = orig_table_schema.get_part_array();
    ObPartition **new_part_array = new_table_schema.get_part_array();
    CK (OB_NOT_NULL(orig_part_array) && OB_NOT_NULL(new_part_array));
    for (int64_t i = 0; i < part_num && OB_SUCC(ret); ++i) {
      ObPartition *orig_part = orig_part_array[i];
      ObPartition *new_part = new_part_array[i];
      CK (OB_NOT_NULL(orig_part) && OB_NOT_NULL(new_part));
      CK (OB_NOT_NULL(orig_part->get_subpart_array()));
      CK (OB_NOT_NULL(orig_part->get_subpart_array()));
      for (int64_t j = 0; OB_SUCC(ret) && j < orig_part->get_subpartition_num(); j++) {
        ObSubPartition *orig_sub_part = orig_part->get_subpart_array()[j];
        ObSubPartition *new_sub_part = new_part->get_subpart_array()[j];
        CK (OB_NOT_NULL(orig_sub_part) && OB_NOT_NULL(new_sub_part));
        OZ (calc_list_part_rows(part_func_type,
                                col_schema.get_column_name_str(),
                                dst_res_type,
                                *orig_sub_part,
                                *new_sub_part,
                                ctx,
                                allocator));
      }
    }
  } else {
    const int64_t part_num = orig_table_schema.get_partition_num();
    const ObPartitionFuncType part_func_type = orig_table_schema.get_part_option().get_part_func_type();
    ObPartition **orig_part_array = orig_table_schema.get_part_array();
    ObPartition **new_part_array = new_table_schema.get_part_array();
    CK (OB_NOT_NULL(orig_part_array) && OB_NOT_NULL(new_part_array));
    for (int64_t i = 0; i < part_num && OB_SUCC(ret); ++i) {
      ObPartition *orig_part = orig_part_array[i];
      ObPartition *new_part = new_part_array[i];
      CK (OB_NOT_NULL(orig_part) && OB_NOT_NULL(new_part));
      OZ (calc_list_part_rows(part_func_type,
                              col_schema.get_column_name_str(),
                              dst_res_type,
                              *orig_part,
                              *new_part,
                              ctx,
                              allocator));
    }
  }
  return ret;
}

int ObAlterTableExecutor::check_alter_part_key(ObExecContext &ctx,
                                               obcall::ObAlterTableArg &arg)
{
  int ret = OB_SUCCESS;
  if (arg.is_alter_columns_) {
    bool is_contain_part_key = false;
    ObSchemaGetterGuard schema_guard;
    common::ObIAllocator &allocator = arg.allocator_;
    AlterTableSchema &table_schema = const_cast<AlterTableSchema &>(arg.alter_table_schema_);
    share::schema::ObTableSchema::const_column_iterator it_begin = table_schema.column_begin();
    share::schema::ObTableSchema::const_column_iterator it_end = table_schema.column_end();

    schema_guard.set_session_id(arg.session_id_);
    const ObString &origin_database_name = table_schema.get_origin_database_name();
    const ObString &origin_table_name = table_schema.get_origin_table_name();
    ObSQLSessionInfo *my_session = ctx.get_my_session();
    const share::schema::ObTableSchema *orig_table_schema = NULL;
    AlterColumnSchema *alter_column_schema = NULL;
    const ObColumnSchemaV2 *orig_column_schema = NULL;
    CK (!origin_database_name.empty() && !origin_table_name.empty());
    CK (OB_NOT_NULL(my_session));
    OZ (ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(
    schema_guard));
    if (FAILEDx(schema_guard.get_table_schema(
                                              origin_database_name,
                                              origin_table_name,
                                              false/*is_index*/,
                                              orig_table_schema))) {
    } else if (OB_ISNULL(orig_table_schema)) {
      ret = OB_TABLE_NOT_EXIST;
    } else {
      OZ (table_schema.assign_partition_schema(*orig_table_schema));
      for(;OB_SUCC(ret) && it_begin != it_end; it_begin++) {
        if (OB_ISNULL(alter_column_schema = static_cast<AlterColumnSchema *>(*it_begin))) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_DDL_CHANGE_COLUMN == alter_column_schema->alter_type_
          || OB_DDL_MODIFY_COLUMN == alter_column_schema->alter_type_) {
          bool is_same = false;
          const ObString &orig_column_name = alter_column_schema->get_origin_column_name();
          orig_column_schema = orig_table_schema->get_column_schema(orig_column_name);
          if (OB_ISNULL(orig_column_schema)) {
            ret = OB_ERR_CANT_DROP_FIELD_OR_KEY;
            LOG_USER_ERROR(OB_ERR_CANT_DROP_FIELD_OR_KEY, orig_column_name.length(), orig_column_name.ptr());
          } else if (OB_FAIL(ObTableSchema::check_is_exactly_same_type(
            *orig_column_schema, *alter_column_schema, is_same))) {
          } else if (!is_same && orig_column_schema->is_tbl_part_key_column()) {
            const bool is_part = orig_column_schema->is_part_key_column();
            const bool is_subpart = orig_column_schema->is_subpart_key_column();
            if (is_contain_part_key) {
              ret = OB_NOT_SUPPORTED;
              LOG_USER_ERROR(OB_NOT_SUPPORTED, "There are several mutually exclusive "
              "DDL in single statement");
            }
            // The column may be part key column, and may be subpart key column too.
            if (OB_SUCC(ret) && is_part) {
              if (orig_table_schema->is_list_part()) {
                OZ (calc_list_values_exprs(*alter_column_schema, *orig_table_schema, table_schema,
                  schema_guard, *my_session, allocator, ctx, false));
              } else if (orig_table_schema->is_range_part()) {
                OZ (calc_range_values_exprs(*alter_column_schema, *orig_table_schema, table_schema,
                  schema_guard, *my_session, allocator, ctx, false));
              }
            }
            if (OB_SUCC(ret) && is_subpart) {
              if (orig_table_schema->is_list_subpart()) {
                OZ (calc_list_values_exprs(*alter_column_schema, *orig_table_schema, table_schema,
                  schema_guard, *my_session, allocator, ctx, true));
              } else if (orig_table_schema->is_range_subpart()) {
                OZ (calc_range_values_exprs(*alter_column_schema, *orig_table_schema, table_schema,
                  schema_guard, *my_session, allocator, ctx, true));
              }
            }
            is_contain_part_key = true;
          }
        }
      }
    }
  }
  return ret;
}

int ObAlterTableExecutor::check_alter_partition(ObExecContext &ctx,
                                                ObAlterTableStmt &stmt,
                                                const obcall::ObAlterTableArg &arg)
{
  int ret = OB_SUCCESS;
  AlterTableSchema &table_schema = const_cast<AlterTableSchema &>(arg.alter_table_schema_);

  if (arg.is_alter_partitions_) {
    if (obcall::ObAlterTableArg::REPARTITION_TABLE == arg.alter_part_type_) {
      if (table_schema.is_range_part() || table_schema.is_list_part()
         || table_schema.is_range_subpart() || table_schema.is_list_subpart()) {
        if (OB_FAIL(ObPartitionExecutorUtils::calc_values_exprs_for_alter_table(ctx,
                                                                                table_schema,
                                                                                stmt))) {
        }
      }
    } else if (obcall::ObAlterTableArg::ADD_PARTITION == arg.alter_part_type_) {
      if (table_schema.is_range_part() || table_schema.is_list_part()) {
        if (OB_FAIL(ObPartitionExecutorUtils::calc_values_exprs_for_alter_table(ctx,
                                                                                table_schema,
                                                                                stmt))) {
        }
      } else {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_WARN(OB_NOT_SUPPORTED, "add hash partition");
      }
    } else if (obcall::ObAlterTableArg::ADD_SUB_PARTITION == arg.alter_part_type_) {
      if (table_schema.is_range_subpart()) {
        if (OB_FAIL(ObPartitionExecutorUtils::set_individual_range_part_high_bound(
                    ctx, stmt::T_CREATE_TABLE, table_schema, stmt))) {
        }
      } else if (table_schema.is_list_subpart()) {
        if (OB_FAIL(ObPartitionExecutorUtils::set_individual_list_part_rows(
                    ctx, stmt, stmt::T_CREATE_TABLE, table_schema,
                    stmt.get_subpart_fun_exprs(),
                    stmt.get_individual_subpart_values_exprs()))) {
        }
      } else {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_WARN(OB_NOT_SUPPORTED, "add hash subpartition");
      }
    } else if (obcall::ObAlterTableArg::DROP_PARTITION == arg.alter_part_type_
               || obcall::ObAlterTableArg::DROP_SUB_PARTITION == arg.alter_part_type_
               || obcall::ObAlterTableArg::RENAME_PARTITION == arg.alter_part_type_
               || obcall::ObAlterTableArg::RENAME_SUB_PARTITION == arg.alter_part_type_
               || obcall::ObAlterTableArg::TRUNCATE_PARTITION == arg.alter_part_type_
               || obcall::ObAlterTableArg::TRUNCATE_SUB_PARTITION == arg.alter_part_type_) {
      // do-nothing
    } else if ((obcall::ObAlterTableArg::EXCHANGE_PARTITION == arg.alter_part_type_)
        || (obcall::ObAlterTableArg::EXCHANGE_SUBPARTITION == arg.alter_part_type_)) {
      // do-nothing
    } else {
      ret = OB_ERR_UNEXPECTED;
    }
  }

  return ret;
}

int ObAlterTableExecutor::set_index_arg_list(ObExecContext &ctx, ObAlterTableStmt &stmt)
{
  int ret = OB_SUCCESS;
  ObSQLSessionInfo *my_session = ctx.get_my_session();
  obcall::ObAlterTableArg &alter_table_arg = const_cast<obcall::ObAlterTableArg &>(stmt.get_alter_table_arg());
  if (OB_ISNULL(my_session)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (stmt.get_index_partition_resolve_results().count()
      != stmt.get_index_arg_list().count()) {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < stmt.get_index_arg_list().count(); i++) {
    HEAP_VAR(ObCreateIndexStmt, index_stmt) {
      obcall::ObCreateIndexArg &create_index_arg = *(stmt.get_index_arg_list().at(i));
      ObPartitionResolveResult &resolve_result = stmt.get_index_partition_resolve_results().at(i);
      index_stmt.get_part_fun_exprs() = resolve_result.get_part_fun_exprs();
      index_stmt.get_part_values_exprs() = resolve_result.get_part_values_exprs();
      index_stmt.get_subpart_fun_exprs() = resolve_result.get_subpart_fun_exprs();
      index_stmt.get_template_subpart_values_exprs() = resolve_result.get_template_subpart_values_exprs();
      index_stmt.get_individual_subpart_values_exprs() = resolve_result.get_individual_subpart_values_exprs();
      if (OB_FAIL(index_stmt.get_create_index_arg().assign(create_index_arg))) {
      } else if (OB_FAIL(ObPartitionExecutorUtils::calc_values_exprs(ctx, index_stmt))) {
      } else {
        create_index_arg.is_inner_ = my_session->is_inner();
        if (OB_FAIL(create_index_arg.assign(index_stmt.get_create_index_arg()))) {
        } else if (OB_FAIL(alter_table_arg.index_arg_list_.push_back(&create_index_arg))) {
        }
      }
    }
  }
  return ret;
}

namespace command
{
int32_t write_optimize_tables(const ObExecContext &ctx, rust::Slice<const TableNameInput> names,
    int8_t mode, rust::Slice<const uint8_t> ddl_sql) noexcept
{
  int ret = OB_SUCCESS;
  obcall::ObOptimizeTableArg request;
  request.ddl_stmt_str_ = syntax_text(ddl_sql);
  for (const auto &name : names) {
    obcall::ObTableItem item;
    item.mode_ = static_cast<ObNameCaseMode>(mode);
    item.database_name_ = syntax_text(name.database);
    item.table_name_ = syntax_text(name.table);
    if (OB_FAIL(request.tables_.push_back(item))) {
      break;
    }
  }
  OZ(share::local_ddl_serial_call([&] { return ctx.root_command_service().optimize_table(request); }));
  return ret;
}

MutationSubmission submit_drop_tables(const ObExecContext &ctx, rust::Slice<const TableNameInput> names,
    DropTableOptions options, rust::Slice<const uint8_t> ddl_sql) noexcept
{
  int ret = OB_SUCCESS;
  obcall::ObDropTableArg arg;
  obcall::ObDDLRes res;
  switch (options.kind) {
    case DropObjectType::Table: arg.table_type_ = share::schema::USER_TABLE; break;
    case DropObjectType::TemporaryTable: arg.table_type_ = share::schema::TMP_TABLE; break;
    case DropObjectType::View: arg.table_type_ = share::schema::USER_VIEW; break;
    default: ret = OB_ERR_UNEXPECTED; break;
  }
  arg.ddl_stmt_str_ = syntax_text(ddl_sql);
  arg.if_exist_ = options.if_exists;
  arg.to_recyclebin_ = options.recycle;
  arg.session_id_ = ctx.get_my_session()->get_sessid_for_table();
  int64_t foreign_key_checks = 0;
  ctx.get_my_session()->get_foreign_key_checks(foreign_key_checks);
  arg.foreign_key_checks_ = foreign_key_checks;
  for (const auto &name : names) {
    if (OB_FAIL(ret)) {
      break;
    }
    obcall::ObTableItem table;
    table.mode_ = static_cast<ObNameCaseMode>(options.case_mode);
    table.database_name_ = syntax_text(name.database);
    table.table_name_ = syntax_text(name.table);
    OZ(arg.tables_.push_back(table));
  }
  OZ(share::local_ddl_serial_call([&] { return ctx.root_command_service().drop_table(arg, res); }));
  return {ret, res.schema_id_, res.task_id_};
}

MutationSubmission submit_truncate_table(const ObExecContext &ctx, TableNameInput name,
    rust::Slice<const uint8_t> ddl_sql) noexcept
{
  obcall::ObTruncateTableArg arg;
  obcall::ObDDLRes res;
  arg.ddl_stmt_str_ = syntax_text(ddl_sql);
  arg.database_name_ = syntax_text(name.database);
  arg.table_name_ = syntax_text(name.table);
  arg.session_id_ = ctx.get_my_session()->get_sessid_for_table();
  int64_t foreign_key_checks = 0;
  ctx.get_my_session()->get_foreign_key_checks(foreign_key_checks);
  arg.foreign_key_checks_ = foreign_key_checks;
  const int ret = share::local_ddl_serial_call([&] { return ctx.root_command_service().truncate_table(arg, res); });
  return {ret, res.schema_id_, res.task_id_};
}

int32_t rename_tables(const ObExecContext &ctx, rust::Slice<const RenameItem> pairs,
    RenameOptions options, rust::Slice<const uint8_t> ddl_sql) noexcept
{
  int ret = OB_SUCCESS;
  obcall::ObRenameTableArg arg;
  arg.ddl_stmt_str_ = syntax_text(ddl_sql);
  arg.lock_session_id_ = options.lock_session;
  arg.lock_session_create_ts_ = options.session_creation;
  if (options.high_priority) {
    arg.lock_priority_ = transaction::tablelock::ObTableLockPriority::HIGH1;
  }
  for (const auto &pair : pairs) {
    if (OB_FAIL(ret)) {
      break;
    }
    obcall::ObRenameTableItem item;
    item.origin_db_name_ = syntax_text(pair.source.database);
    item.origin_table_name_ = syntax_text(pair.source.table);
    item.new_db_name_ = syntax_text(pair.destination.database);
    item.new_table_name_ = syntax_text(pair.destination.table);
    item.origin_table_id_ = pair.source_id;
    OZ(arg.rename_table_items_.push_back(item));
  }
  OZ(share::local_ddl_serial_call([&] { return ctx.root_command_service().rename_table(arg); }));
  return ret;
}

MutationSubmission submit_drop_index(const ObExecContext &ctx, TableNameInput table,
    rust::Slice<const uint8_t> index, rust::Slice<const uint8_t> ddl_sql) noexcept
{
  obcall::ObDropIndexArg arg;
  obcall::ObDropIndexRes res;
  arg.database_name_ = syntax_text(table.database);
  arg.table_name_ = syntax_text(table.table);
  arg.index_name_ = syntax_text(index);
  arg.ddl_stmt_str_ = syntax_text(ddl_sql);
  arg.session_id_ = ctx.get_my_session()->get_sessid_for_table();
  arg.is_add_to_scheduler_ = true;
  const int ret = share::local_ddl_serial_call([&] { return ctx.root_command_service().drop_index(arg, res); });
  return {ret, res.index_table_id_, res.task_id_, res.schema_version_};
}

int32_t wait_for_index_drop(const ObExecContext &ctx, int64_t task_id) noexcept
{
  return ObDDLExecutorUtil::wait_drop_index_finish(task_id, *ctx.get_my_session());
}

int32_t wait_for_table_change(const ObExecContext &ctx, int64_t task_id) noexcept
{
  int64_t affected_rows = 0;
  return ObDDLExecutorUtil::wait_ddl_retry_task_finish(task_id, *ctx.get_my_session(),
      *ctx.get_query_runtime_environment(), ctx.local_command_service(), affected_rows);
}
} // namespace command

int TableMutationExecutor::execute(ObExecContext &ctx, TableMutationStmt &stmt)
{
  int ret = OB_SUCCESS;
  ObString first_stmt;
  const auto type = stmt.get_stmt_type();
  const auto *request = stmt.request();
  const bool needs_session = type == stmt::T_DROP_TABLE || type == stmt::T_TRUNCATE_TABLE || type == stmt::T_DROP_INDEX;
  if (type == stmt::T_RENAME_TABLE) {
    first_stmt = stmt.get_ddl_arg().ddl_stmt_str_;
  } else {
    OZ(stmt.get_first_stmt(first_stmt));
  }
  if (OB_FAIL(ret)) {
  } else if (request == nullptr || (needs_session && ctx.get_my_session() == nullptr)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (GET_SQL_EXECUTOR_CTX(ctx) == nullptr) {
    ret = type == stmt::T_OPTIMIZE_TABLE ? OB_ERR_UNEXPECTED : OB_NOT_INIT;
    LOG_WARN("get task executor context failed");
  } else {
    const auto result = request->execute_table_mutation(ctx, sql_bytes(first_stmt));
    ret = result.code;
    if (type == stmt::T_DROP_TABLE) {
      SERVER_EVENT_ADD("ddl", "drop table execute finish",
          "ret", ret,
          "trace_id", *ObCurTraceId::get_trace_id(),
          "task_id", result.task_id,
          "schema_id", result.schema_id);
      SQL_ENG_LOG(INFO, "finish drop table execute.", KR(ret), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));
    } else if (type == stmt::T_TRUNCATE_TABLE) {
      SERVER_EVENT_ADD("ddl", "truncate table execute finish",
          "ret", ret,
          "trace_id", *ObCurTraceId::get_trace_id(),
          "task_id", result.task_id,
          "table_info", syntax_text(request->mutation_table()),
          "schema_id", result.schema_id);
      SQL_ENG_LOG(INFO, "finish truncate table execute.", K(ret), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));
    } else if (type == stmt::T_DROP_INDEX) {
      SERVER_EVENT_ADD("ddl", "drop index execute finish",
          "ret", ret,
          "trace_id", *ObCurTraceId::get_trace_id(),
          "task_id", result.task_id,
          "table_id", result.schema_id,
          "schema_version", result.schema_version);
      SQL_ENG_LOG(INFO, "finish drop index execute.", K(ret), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));
    }
  }
  return ret;
}

namespace command
{
int32_t create_table_like(const ObExecContext &ctx, TablePair names, TableLikeOptions options,
    rust::Slice<const uint8_t> ddl_sql) noexcept
{
  obcall::ObCreateTableLikeArg arg;
  arg.origin_db_name_ = syntax_text(names.source_database);
  arg.origin_table_name_ = syntax_text(names.source_table);
  arg.new_db_name_ = syntax_text(names.destination_database);
  arg.new_table_name_ = syntax_text(names.destination_table);
  arg.table_type_ = options.temporary ? share::schema::TMP_TABLE : share::schema::USER_TABLE;
  arg.if_not_exist_ = options.if_not_exists;
  arg.define_user_id_ = options.defining_user;
  arg.session_id_ = ctx.get_my_session()->get_sessid_for_table();
  arg.ddl_stmt_str_ = syntax_text(ddl_sql);
  return share::local_ddl_serial_call([&] { return ctx.root_command_service().create_table_like(arg); });
}

ForkResult submit_fork_table(const ObExecContext &ctx, TablePair names,
    rust::Slice<const uint8_t> ddl_sql) noexcept
{
  obcall::ObForkTableArg arg;
  obcall::ObDDLRes res;
  arg.src_database_name_ = syntax_text(names.source_database);
  arg.src_table_name_ = syntax_text(names.source_table);
  arg.dst_database_name_ = syntax_text(names.destination_database);
  arg.dst_table_name_ = syntax_text(names.destination_table);
  arg.session_id_ = ctx.get_my_session()->get_sessid_for_table();
  arg.ddl_stmt_str_ = syntax_text(ddl_sql);
  const int ret = share::local_ddl_serial_call([&] { return ctx.root_command_service().fork_table(arg, res); });
  if (ret == OB_SUCCESS) {
    LOG_INFO("fork table executor finished", K(arg));
  }
  return {ret, res.schema_id_, res.task_id_};
}
} // namespace command

int TableCopyExecutor::execute(ObExecContext &ctx, TableCopyStmt &stmt)
{
  int ret = OB_SUCCESS;
  ObString first_stmt;
  if (OB_FAIL(stmt.get_first_stmt(first_stmt))) {
  } else if (ctx.get_my_session() == nullptr || stmt.request() == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  } else if (GET_SQL_EXECUTOR_CTX(ctx) == nullptr) {
    ret = OB_NOT_INIT;
    LOG_WARN("get task executor context failed");
  } else {
    ret = stmt.request()->execute_table_copy(ctx, sql_bytes(first_stmt));
  }
  return ret;
}

int ObAlterTableExecutor::populate_based_schema_obj_info_(obcall::ObAlterTableArg &alter_table_arg) {
  int ret = OB_SUCCESS;
  const uint64_t table_id = alter_table_arg.alter_table_schema_.get_table_id();
  if (OB_INVALID_ID != table_id) {

    SMART_VAR(ObSchemaGetterGuard, guard) {
    const ObTableSchema *orig_table = nullptr;
    if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(
                guard))) {
    } else if (OB_FAIL(guard.get_table_schema( table_id, orig_table))) {
    } else if (OB_ISNULL(orig_table)) {
      ret = OB_TABLE_NOT_EXIST;
    } else {
      bool found = false;
      const auto &versions = alter_table_arg.based_schema_object_infos_;
      for (int64_t i = 0; OB_SUCC(ret) && !found && i < versions.count(); ++i) {
        const auto &version = versions.at(i);
        if (version.schema_id_ == alter_table_arg.table_id_) {
          found = true;
          if (version.schema_version_ != orig_table->get_schema_version()) {
            ret = OB_ERR_PARALLEL_DDL_CONFLICT;
          }
        }
      }
      if (OB_SUCC(ret) && !found) {
        if (OB_FAIL(alter_table_arg.based_schema_object_infos_.push_back(
                    ObBasedSchemaObjectInfo(table_id, TABLE_SCHEMA,
                                            orig_table->get_schema_version())))) {
        }
      }
    }
    } // end smart var
  }
  return ret;
}

} //end namespace sql
} //end namespace oceanbase
