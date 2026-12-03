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

#define USING_LOG_PREFIX PL

#include "pl/ob_pl_router.h"
#include "pl/ob_pl_package.h"
#include "pl/pl_native_program.h"
#include "sql/resolver/ddl/ob_ddl_resolver.h"
#include "pl/ob_pl_dependency_util.h"

namespace oceanbase {
using namespace common;
using namespace share;
using namespace schema;
using namespace sql;

namespace pl {

int ObPLRouter::check_error_in_resolve(int code)
{
  int ret = OB_SUCCESS;
  switch (code) {
    case OB_ER_STMT_NOT_ALLOWED_IN_SF_OR_TRG:
    case OB_ER_COMMIT_NOT_ALLOWED_IN_SF_OR_TRG:
    case OB_ER_SP_NO_RETSET:
    case OB_ERR_SP_COND_MISMATCH:
    case OB_ERR_SP_LILABEL_MISMATCH:
    case OB_ERR_SP_CURSOR_MISMATCH:
    case OB_ERR_SP_DUP_VAR:
    case OB_ERR_SP_DUP_TYPE:
    case OB_ERR_SP_DUP_CONDITION:
    case OB_ERR_SP_DUP_LABEL:
    case OB_ERR_SP_DUP_CURSOR:
    case OB_ERR_SP_DUP_HANDLER:
    case OB_ER_SP_NO_RECURSIVE_CREATE:
    case OB_ER_SP_BADRETURN:
    case OB_ER_SP_BAD_CURSOR_SELECT:
    case OB_ER_SP_VARCOND_AFTER_CURSHNDLR:
    case OB_ER_SP_CURSOR_AFTER_HANDLER:
    case OB_ER_SP_BAD_SQLSTATE:
    case OB_ERR_UNKNOWN_TABLE:
    case OB_ER_SP_CANT_SET_AUTOCOMMIT:
    case OB_ERR_UNEXPECTED:
    case OB_ERR_TOO_LONG_IDENT:
    case OB_ERR_PL_JSONTYPE_USAGE: {
      ret = code;
    }
    break;
    case OB_ERR_SP_UNDECLARED_VAR: {
      ret = code;
    }
    break;
    case OB_ERR_NO_RETURN_IN_FUNCTION:
    case OB_ERR_REDEFINE_LABEL:
    case OB_ERR_STMT_NOT_ALLOW_IN_MYSQL_PROCEDRUE:
    case OB_ERR_TOO_BIG_PRECISION:
    case OB_ERR_TOO_BIG_SCALE:
    case OB_ERR_TOO_BIG_DISPLAYWIDTH:
    case OB_ERR_TOO_LONG_COLUMN_LENGTH:
    case OB_ERR_TRIGGER_CANT_CHANGE_ROW:
    case OB_ERR_SET_USAGE:
    case OB_ERR_COLUMN_SPEC:
    case OB_ERR_TRIGGER_NO_SUCH_ROW:
    case OB_ERR_SP_NO_DROP_SP:
    case OB_ERR_SP_BAD_CONDITION_TYPE:
    case OB_ERR_DUP_SIGNAL_SET:
    case OB_ERR_WRONG_PARAMETERS_TO_NATIVE_FCT:
    case OB_ERR_CANNOT_UPDATE_VIRTUAL_COL_IN_TRG:
    case OB_ERR_VIEW_SELECT_CONTAIN_QUESTIONMARK:
    case OB_ERR_VIEW_SELECT_CONTAIN_INTO: {
      {
        ret = code;
        break;
      }
    }
    default: {
      // do not recover the ret intentionaly.
      ObPL::insert_error_msg(code);
    }
    break;
  }
  return ret;
}

int ObPLRouter::analyze(ObString &route_sql, ObIArray<ObDependencyInfo> &dep_info, ObRoutineInfo &routine_info, obcall::ObDDLArg *ddl_arg)
{
  int ret = OB_SUCCESS;
  HEAP_VAR(ObPLFunctionAST, func_ast, inner_allocator_) {
    bool native_body = false;
    if (OB_FAIL(simple_resolve(func_ast, route_sql, native_body))) {
      // Compatible with MySQL, some resolve stage errors need to be thrown at creation time
      if (OB_FAIL(check_error_in_resolve(ret))) {
      } else {
        LOG_USER_WARN(OB_ERR_RESOLVE_SQL);
      }
    } else if (!native_body && OB_FAIL(analyze_stmt(func_ast.get_body(), route_sql))) {
    } else {
      ObString dep_attr;
      OZ (ObDependencyInfo::collect_dep_infos(func_ast.get_dependency_table(),
                                            dep_info,
                                            routine_info_.get_object_type(),
                                            0, dep_attr, dep_attr));
      OZ (ObDDLResolver::ob_add_ddl_dependency(func_ast.get_dependency_table(),
                                               *ddl_arg));
    }
    if (OB_SUCC(ret)) {
      if (func_ast.is_modifies_sql_data()) {
        routine_info.set_modifies_sql_data();
      } else if (func_ast.is_reads_sql_data()) {
        routine_info.set_reads_sql_data();
      } else if (func_ast.is_contains_sql()) {
        routine_info.set_contains_sql();
      } else if (func_ast.is_no_sql()) {
        routine_info.set_no_sql();
      }
      if (func_ast.is_wps()) {
        routine_info.set_wps();
      }
      if (func_ast.is_rps()) {
        routine_info.set_rps();
      }
      if (func_ast.is_has_out_param()) {
        routine_info.set_has_out_param();
      }
      if (func_ast.is_external_state()) {
        routine_info.set_external_state();
      }
    }
  }
  return ret;
}

int ObPLRouter::simple_resolve(ObPLFunctionAST &func_ast, ObString &route_sql, bool &native_body)
{
  int ret = OB_SUCCESS;
  func_ast.set_name(routine_info_.get_routine_name());
  if (ROUTINE_PROCEDURE_TYPE == routine_info_.get_routine_type()) {
    func_ast.set_proc_type(STANDALONE_PROCEDURE);
  } else if (ROUTINE_FUNCTION_TYPE == routine_info_.get_routine_type()) {
    func_ast.set_proc_type(STANDALONE_FUNCTION);
  }
  //Add parameter list
  for (int64_t i = 0; OB_SUCC(ret) && i < routine_info_.get_routine_params().count(); ++i) {
    ObRoutineParam *param = routine_info_.get_routine_params().at(i);
    ObPLDataType param_type;
    ObSEArray<ObSchemaObjVersion, 4> deps;
    CK (OB_NOT_NULL(param));
    OX (param_type.set_enum_set_ctx(&func_ast.get_enum_set_ctx()));
    OZ (pl::ObPLDataType::transform_from_iparam(param,
                                                schema_guard_,
                                                session_info_,
                                                inner_allocator_,
                                                sql_proxy_,
                                                param_type,
                                                &deps));
    if (OB_SUCC(ret)) {
      if (param->is_ret_param()) {
        func_ast.set_ret_type(param_type);
        if (OB_FAIL(func_ast.set_ret_type_info(param->get_extended_type_info(), &func_ast.get_enum_set_ctx()))) {
        }
      } else if (OB_FAIL(func_ast.add_argument(param->get_param_name(),
                                               param_type,
                                               NULL,
                                               &param->get_extended_type_info(),
                                               param->is_in_sp_param()))) {
      } else {
        // do nothing
      }
      if (OB_SUCC(ret)) {
        if (OB_FAIL(ObPLDependencyUtil::add_dependency_objects(&func_ast.get_dependency_table(), deps))) {
        }
      }
    }
  }
  const auto trigger_event = routine_info_.get_tg_timing_event();
  const bool is_trigger = session_info_.is_for_trigger_package() && trigger_event != TG_TIMING_EVENT_INVALID;
  //Parser
  sql::ParsedSql syntax;
  if (OB_SUCC(ret)) {
    ObString body = routine_info_.get_routine_body(); // get body string
    ObParser parser(inner_allocator_, session_info_.get_sql_mode());
    if (OB_FAIL(ObSQLUtils::convert_sql_text_from_schema_for_resolve(
                  inner_allocator_, session_info_.get_dtc_params(), body))) {
    } else if (OB_FAIL(parser.parse_routine_body(body, syntax))) {
    }
  }

  if (OB_SUCC(ret)) {
    if (OB_ISNULL(syntax.statement())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!is_trigger) {
      std::optional<runtime::BodyCompilation> compilation;
      NativeSqlPrepareContext context{inner_allocator_, session_info_, schema_guard_,
                                      pl_sql_runtime_, func_ast, syntax.source()};
      ret = compile_routine_body(routine_info_, syntax, context, compilation);
      native_body = compilation.has_value();
      if (native_body) {
        if (compilation->has_return) {
          func_ast.set_return();
        }
        if (compilation->has_signal) {
          func_ast.set_contains_sql();
        }
        std::vector<NativeCommand> commands;
        OZ (prepare_routine_sql(context, compilation->sql_commands, commands, &route_sql));
        LOG_TRACE("compiled PL body in Rust", "phase", "create", "routine", routine_info_.get_routine_name(), K(ret));
      }
    }
  }

  // Resolver for bodies outside the Rust compiler's coverage.
  if (OB_SUCC(ret) && !native_body) {
    const bool is_prepare_protocol = false;
    ObPLPackageGuard package_guard{};
    ObPLResolver resolver(inner_allocator_,
                          session_info_,
                          schema_guard_,
                          package_guard,
                          sql_proxy_,
                          nullptr,
                          pl_sql_runtime_,
                          pl_engine_,
                          nullptr,
                          nullptr,
                          expr_factory_,
                          NULL,
                          is_prepare_protocol,
                          false,
                          false,
                          NULL,
                          NULL,
                          routine_info_.get_tg_timing_event());
    OZ (resolver.init(func_ast));
    if (OB_SUCC(ret) && is_trigger) {
      const bool writable_new = trigger_event == TG_BEFORE_INSERT || trigger_event == TG_BEFORE_UPDATE;
      OZ (resolver.compile_trigger_row_body(*syntax.statement(), syntax.source(), func_ast,
                                           trigger_event, writable_new, route_sql));
      native_body = func_ast.has_native_trigger();
      if (native_body) {
        LOG_TRACE("validated trigger PL body in Rust", "routine", routine_info_.get_routine_name(), K(ret));
      }
    }
    if (OB_SUCC(ret) && !native_body) {
      OZ (resolver.resolve(syntax, func_ast));
    }
  }
  if (OB_SUCC(ret) && func_ast.is_function() && !func_ast.has_return()) {
    ret = OB_ERR_NO_RETURN_IN_FUNCTION;
    LOG_USER_ERROR(OB_ERR_NO_RETURN_IN_FUNCTION, func_ast.get_name().length(), func_ast.get_name().ptr());
  }
  return ret;
}

int ObPLRouter::analyze_stmt(const ObPLStmt *stmt, ObString &route_sql)
{
  int ret = OB_SUCCESS;
  if (NULL != stmt && route_sql.empty()) {
    switch (stmt->get_type()) {
    case PL_SQL: {
      const ObPLSqlStmt *sql_stmt = static_cast<const ObPLSqlStmt*>(stmt);
      if (OB_FAIL(check_route_sql(sql_stmt, route_sql))) {
      }
    }
    break;
    case PL_OPEN: {
      const ObPLOpenStmt *open_stmt = static_cast<const ObPLOpenStmt*>(stmt);
      const ObPLCursor *cursor = open_stmt->get_cursor();
      if (OB_ISNULL(cursor)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        if (OB_FAIL(check_route_sql(&cursor->get_value(), route_sql))) {
        }
      }
    }
    break;
    case PL_HANDLER: {
      // skip
    }
    break;
    case PL_CALL: {
      const ObPLCallStmt *inner_call_stmt = static_cast<const ObPLCallStmt*>(stmt);
      route_sql = inner_call_stmt->get_route_sql();
    }
    break;
    default: {
      for (int64_t i = 0; OB_SUCC(ret) && route_sql.empty() && i < stmt->get_child_size(); ++i) {
        if (OB_FAIL(analyze_stmt(stmt->get_child_stmt(i), route_sql))) {
        }
      }
    }
    break;
    }
  }
  return ret;
}

int ObPLRouter::check_route_sql(const ObPLSql *pl_sql, ObString &route_sql)
{
  int ret = OB_SUCCESS;
  bool has_table = false;
  for (int64_t i = 0; OB_SUCC(ret) && !has_table && i < pl_sql->get_ref_objects().count(); ++i) {
    if (pl_sql->get_ref_objects().at(i).is_base_table()) {
      has_table = true;
    }
  }

  if (OB_SUCC(ret) && has_table) {
    route_sql = pl_sql->get_sql();
  }
  return ret;
}

}
}
