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
#include "share/ob_server_struct.h"
#include "sql/engine/cmd/ob_database_executor.h"
#include "share/ob_local_ddl_serial_call.h"
#include "query/command/ob_root_command_service.h"
#include "sql/engine/cmd/ob_ddl_executor_util.h"
#include "share/ob_ex_rpc.h"
#include "sql/resolver/ddl/ob_use_database_stmt.h"
#include "sql/resolver/ddl/database_command_stmt.h"
#include "share/ob_structured_event_logger.h"

namespace oceanbase
{
using namespace common;
namespace sql
{
ObUseDatabaseExecutor::ObUseDatabaseExecutor()
{
}

ObUseDatabaseExecutor::~ObUseDatabaseExecutor()
{
}

int ObUseDatabaseExecutor::execute(ObExecContext &ctx, ObUseDatabaseStmt &stmt)
{
  int ret = OB_SUCCESS;
  ObSQLSessionInfo *session = NULL;
  if (OB_ISNULL(session = ctx.get_my_session())) {
    ret = OB_NOT_INIT;
    SQL_ENG_LOG(WARN, "session is NULL");
  } else {
    ObCollationType db_coll_type = ObCharset::collation_type(stmt.get_db_collation());
    if (OB_UNLIKELY(CS_TYPE_INVALID == db_coll_type)) {
      ret = OB_ERR_UNEXPECTED;
      SQL_ENG_LOG(ERROR, "invalid collation", K(ret), K(stmt.get_db_name()), K(stmt.get_db_collation()));
    } else if (OB_FAIL(session->set_default_database(stmt.get_db_name(), db_coll_type))) {
    } else {
      session->set_db_priv_set(stmt.get_db_priv_set());
      SQL_ENG_LOG(INFO, "use default database", "db", stmt.get_db_name());
      session->set_database_id(stmt.get_db_id());
    }
  }
  return ret;
}

namespace command
{
int32_t submit_create_database(const ObExecContext &ctx, rust::Slice<const uint8_t> name,
    bool if_not_exists, DefinitionOptions options, rust::Slice<const uint8_t> ddl_sql) noexcept
{
  int ret = OB_SUCCESS;
  if (ctx.get_physical_plan_ctx() == nullptr) {
    ret = OB_ERR_UNEXPECTED;
    SQL_ENG_LOG(WARN, "fail to get physical plan ctx", K(ret), K(ctx));
  } else if (ctx.get_root_command_service() == nullptr) {
    ret = OB_NOT_INIT;
    SQL_ENG_LOG(WARN, "local_management_service_ not initialized");
  } else {
    obcall::ObCreateDatabaseArg arg;
    obcall::UInt64 database_id(0);
    arg.if_not_exist_ = if_not_exists;
    arg.ddl_stmt_str_ = syntax_text(ddl_sql);
    arg.database_schema_.set_charset_type(static_cast<ObCharsetType>(options.charset));
    arg.database_schema_.set_collation_type(static_cast<ObCollationType>(options.collation));
    arg.database_schema_.set_read_only(options.read_only);
    OZ(arg.database_schema_.set_database_name(syntax_text(name)));
    OZ(share::local_ddl_serial_call([&] { return ctx.root_command_service().create_database(arg, database_id); }));
  }
  SQL_ENG_LOG(INFO, "finish execute create database.", K(ret));
  return ret;
}

int32_t submit_alter_database(const ObExecContext &ctx, rust::Slice<const uint8_t> name,
    DefinitionOptions options, rust::Slice<const uint8_t> ddl_sql) noexcept
{
  int ret = OB_SUCCESS;
  if (ctx.get_my_session() == nullptr) {
    ret = OB_NOT_INIT;
    SQL_ENG_LOG(WARN, "session is NULL");
  } else {
    obcall::ObAlterDatabaseArg arg;
    arg.ddl_stmt_str_ = syntax_text(ddl_sql);
    OZ(arg.database_schema_.set_database_name(syntax_text(name)));
    if (options.change_encoding) {
      arg.database_schema_.set_charset_type(static_cast<ObCharsetType>(options.charset));
      arg.database_schema_.set_collation_type(static_cast<ObCollationType>(options.collation));
      OZ(arg.alter_option_bitset_.add_member(obcall::ObAlterDatabaseArg::COLLATION_TYPE));
    }
    if (options.change_read_only) {
      arg.database_schema_.set_read_only(options.read_only);
      OZ(arg.alter_option_bitset_.add_member(obcall::ObAlterDatabaseArg::READ_ONLY));
    }
    OZ(share::local_ddl_serial_call([&] { return ctx.root_command_service().alter_database(arg); }));
  }
  return ret;
}

bool current_database_is(const ObExecContext &ctx, rust::Slice<const uint8_t> name) noexcept
{
  return 0 == ctx.get_my_session()->get_database_name().compare(syntax_text(name));
}

int32_t update_session_database_encoding(const ObExecContext &ctx, uint16_t collation) noexcept
{
  int ret = OB_SUCCESS;
  const int64_t database_collation = collation;
  OZ(ctx.get_my_session()->update_sys_variable(share::SYS_VAR_CHARACTER_SET_DATABASE, database_collation));
  OZ(ctx.get_my_session()->update_sys_variable(share::SYS_VAR_COLLATION_DATABASE, database_collation));
  return ret;
}

DropResult submit_drop_database(const ObExecContext &ctx,
    rust::Slice<const uint8_t> name, bool if_exists, bool to_recyclebin,
    rust::Slice<const uint8_t> ddl_sql) noexcept
{
  int ret = OB_SUCCESS;
  obcall::ObDropDatabaseRes res;
  if (ctx.get_my_session() == nullptr) {
    ret = OB_ERR_UNEXPECTED;
    SQL_ENG_LOG(WARN, "fail to get my session", K(ctx));
  } else {
    obcall::ObDropDatabaseArg arg;
    arg.database_name_ = syntax_text(name);
    arg.if_exist_ = if_exists;
    arg.to_recyclebin_ = to_recyclebin;
    arg.ddl_stmt_str_ = syntax_text(ddl_sql);
    ret = share::local_ddl_serial_call([&] {
      return ctx.root_command_service().drop_database(arg, res);
    });
  }
  return {ret, static_cast<int64_t>(res.affected_row_)};
}

CurrentDatabaseMatch drop_database_matches_current(const ObExecContext &ctx,
    rust::Slice<const uint8_t> name) noexcept
{
  int ret = OB_SUCCESS;
  bool matches = false;
  ObNameCaseMode mode = OB_NAME_CASE_INVALID;
  if (ctx.get_physical_plan_ctx() == nullptr) {
    ret = OB_ERR_UNEXPECTED;
    SQL_ENG_LOG(WARN, "fail to get physical plan ctx", K(ret), K(ctx));
  } else if (OB_FAIL(ctx.get_my_session()->get_name_case_mode(mode))) {
  } else {
    matches = ObCharset::case_mode_equal(
        mode, ctx.get_my_session()->get_database_name(), syntax_text(name));
  }
  return {ret, matches};
}

int32_t clear_current_database(const ObExecContext &ctx,
    rust::Slice<const uint8_t> collation) noexcept
{
  int ret = OB_SUCCESS;
  const auto collation_name = syntax_text(collation);
  const ObCollationType type = ObCharset::collation_type(collation_name);
  if (type == CS_TYPE_INVALID) {
    ret = OB_ERR_UNEXPECTED;
    SQL_ENG_LOG(ERROR, "invalid collation", K(ret), K(collation_name));
  } else if (OB_FAIL(ctx.get_my_session()->set_default_database(ObString(), type))) {
  } else {
    ctx.get_my_session()->set_database_id(OB_INVALID_ID);
  }
  return ret;
}

ForkResult submit_fork_database(const ObExecContext &ctx,
    rust::Slice<const uint8_t> source, rust::Slice<const uint8_t> destination,
    rust::Slice<const uint8_t> ddl_sql) noexcept
{
  int ret = OB_SUCCESS;
  obcall::ObForkDatabaseArg arg;
  obcall::ObDDLRes res;
  const ObSQLSessionInfo *session = ctx.get_my_session();
  if (OB_ISNULL(session)) {
    ret = OB_ERR_UNEXPECTED;
    SQL_ENG_LOG(WARN, "session is null", K(ret));
  } else {
    arg.src_database_name_ = syntax_text(source);
    arg.dst_database_name_ = syntax_text(destination);
    arg.ddl_stmt_str_ = syntax_text(ddl_sql);
    arg.session_id_ = session->get_sessid_for_table();
    if (OB_FAIL(share::local_ddl_serial_call([&] {
          return ctx.root_command_service().fork_database(arg, res);
        }))) {
    } else {
      SQL_ENG_LOG(INFO, "fork database executor finished", K(arg), K(res));
    }
  }
  return {ret, res.schema_id_, res.task_id_};
}

int32_t restore_recycled_database(const ObExecContext &ctx,
                                  rust::Slice<const uint8_t> source,
                                  rust::Slice<const uint8_t> target,
                                  rust::Slice<const uint8_t> ddl_sql) noexcept
{
  obcall::ObRecyclebinRestoreDatabaseArg arg;
  arg.origin_db_name_ = syntax_text(source);
  arg.new_db_name_ = syntax_text(target);
  arg.ddl_stmt_str_ = syntax_text(ddl_sql);
  const int ret = share::local_ddl_serial_call([&] {
    return ctx.root_command_service().restore_database(arg);
  });
  SERVER_EVENT_ADD("ddl", "restore database execute finish",
      "ret", ret,
      "trace_id", *ObCurTraceId::get_trace_id(),
      "rpc_dst", GCTX.self_addr(),
      "origin_db_name", arg.origin_db_name_,
      "new_db_name", arg.new_db_name_);
  SQL_ENG_LOG(INFO, "finish execute restore database.", K(ret), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));
  return ret;
}

int32_t purge_recycled_database(const ObExecContext &ctx,
                                rust::Slice<const uint8_t> database,
                                rust::Slice<const uint8_t> ddl_sql) noexcept
{
  obcall::ObPurgeDatabaseArg arg;
  arg.db_name_ = syntax_text(database);
  arg.ddl_stmt_str_ = syntax_text(ddl_sql);
  const int ret = share::local_ddl_serial_call([&] {
    return ctx.root_command_service().purge_database(arg);
  });
  SERVER_EVENT_ADD("ddl", "purge database execute finish",
      "ret", ret,
      "trace_id", *ObCurTraceId::get_trace_id(),
      "rpc_dst", GCTX.self_addr(),
      "database_info", arg.db_name_);
  SQL_ENG_LOG(INFO, "finish purge database.", K(ret), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));
  return ret;
}
} // namespace command

int DatabaseCommandExecutor::execute(ObExecContext &ctx, DatabaseCommandStmt &stmt)
{
  int ret = OB_SUCCESS;
  ObString first_stmt;
  const auto *request = stmt.request();
  if (OB_ISNULL(request)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(stmt.get_first_stmt(first_stmt))) {
  } else if (stmt.get_stmt_type() != stmt::T_CREATE_DATABASE && GET_SQL_EXECUTOR_CTX(ctx) == nullptr) {
    ret = OB_NOT_INIT;
    SQL_ENG_LOG(WARN, "get task executor context failed");
  } else {
    const auto result = request->execute_database(ctx, sql_bytes(first_stmt));
    ret = result.code;
    if (result.update_affected_rows) {
      ctx.get_physical_plan_ctx()->set_affected_rows(result.affected_rows);
    }
  }
  if (stmt.get_stmt_type() == stmt::T_ALTER_DATABASE) {
    SERVER_EVENT_ADD("ddl", "alter database execute finish",
        "ret", ret,
        "trace_id", *ObCurTraceId::get_trace_id(),
        "rpc_dst", GCTX.self_addr(),
        "database_info", OB_INVALID_ID,
        "schema_version", OB_INVALID_VERSION);
    SQL_ENG_LOG(INFO, "finish execute alter database", K(ret), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));
  } else if (stmt.get_stmt_type() == stmt::T_DROP_DATABASE) {
    SERVER_EVENT_ADD("ddl", "drop database execute finish",
        "ret", ret,
        "trace_id", *ObCurTraceId::get_trace_id(),
        "rpc_dst", GCTX.self_addr(),
        "database_info", uint64_t{0});
    SQL_ENG_LOG(INFO, "finish execute drop database.", K(ret), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));
  }
  return ret;
}


}
}
