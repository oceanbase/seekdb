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

#define USING_LOG_PREFIX SQL_RESV
#include "rust/sql_command.h"
#include "ob_create_routine_resolver.h"
#include "ob_create_routine_stmt.h"
#include "sql/pl/ob_pl_router.h"
#include "sql/pl/ob_pl_resolver.h"

namespace oceanbase
{
using namespace common;
using namespace share::schema;
using namespace pl;
namespace sql
{
int ObCreateRoutineResolver::check_dup_routine_param(const ObIArray<ObRoutineParam*> &params, const ObString &param_name)
{
  int ret = OB_SUCCESS;
  for (int i = 0; OB_SUCC(ret) && i < params.count(); ++i) {
    ObRoutineParam* param = params.at(i);
    CK(OB_NOT_NULL(param));
    if (OB_SUCC(ret) && 0 == param_name.case_compare(param->get_param_name())) {
      ret = OB_ERR_SP_DUP_PARAM;
      LOG_USER_ERROR(OB_ERR_SP_DUP_PARAM, param_name.length(), param_name.ptr());
      break;
    }
  }
  return ret;
}

int ObCreateRoutineResolver::set_routine_info(const ObRoutineType &type,
                                              ObRoutineInfo &routine_info)
{
  int ret = OB_SUCCESS;
  uint64_t user_id;
  CK(OB_NOT_NULL(session_info_));
  OZ (schema_checker_->get_user_id(session_info_->get_user_name(),  session_info_->get_host_name(), user_id));
  if (OB_SUCC(ret)) {
    routine_info.set_routine_type(type);
    
    routine_info.set_owner_id(user_id);
    routine_info.set_overload(ROUTINE_STANDALONE_OVERLOAD);
    routine_info.set_subprogram_id(ROUTINE_STANDALONE_SUBPROGRAM_ID);
    routine_info.set_tg_timing_event(static_cast<TgTimingEvent>(params_.tg_timing_event_));
    char buf[OB_MAX_PROC_ENV_LENGTH];
    int64_t pos = 0;
    if (OB_FAIL(ObExecEnv::gen_exec_env(*session_info_, buf, OB_MAX_PROC_ENV_LENGTH, pos))) {
    } else {
      routine_info.set_exec_env(ObString(pos, buf));
    }
  }
  return ret;
}

int ObCreateRoutineResolver::analyze_router_sql(obcall::ObCreateRoutineArg *crt_routine_arg)
{
  int ret = OB_SUCCESS;
  ObRoutineInfo &routine_info = crt_routine_arg->routine_info_;
  CK(OB_NOT_NULL(schema_checker_), OB_NOT_NULL(params_.sql_proxy_), OB_NOT_NULL(session_info_));
  if (OB_SUCC(ret)) {
    pl::ObPLRouter router(routine_info,
                          *session_info_,
                          *schema_checker_->get_schema_guard(),
                          *params_.sql_proxy_,
                          params_.pl_sql_runtime_,
                          params_.pl_engine_);
    ObString route_sql;
    if (OB_FAIL(router.analyze(route_sql, crt_routine_arg->dependency_infos_, routine_info, crt_routine_arg))) {
    } else if (OB_FAIL(ObSQLUtils::convert_sql_text_to_schema_for_storing(
                         *allocator_, session_info_->get_dtc_params(), route_sql))) {
    } else if (OB_FAIL(routine_info.set_route_sql(route_sql))) {
    } else { /*do nothing*/ }
  }
  return ret;
}

int ObCreateRoutineResolver::store_definer(const ObString &username, const ObString &host,
    bool explicitly_named, ObRoutineInfo &routine)
{
  int ret = OB_SUCCESS;
  if (explicitly_named) {
    const ObUserInfo *user = nullptr;
    if (OB_FAIL(schema_checker_->get_schema_guard()->get_user_info(username, host, user))) {
    } else if (OB_ISNULL(user)) {
      LOG_USER_WARN(OB_ERR_USER_NOT_EXIST, username.length(), username.ptr());
      ObPL::insert_error_msg(OB_ERR_USER_NOT_EXIST);
    }
  }
  if (OB_SUCC(ret)) {
    char text[OB_MAX_USER_NAME_LENGTH + OB_MAX_HOST_NAME_LENGTH + 2] = {};
    snprintf(text, sizeof(text), "%.*s@%.*s", username.length(), username.ptr(), host.length(), host.ptr());
    ObString qualified(text);
    if (OB_FAIL(ObSQLUtils::convert_sql_text_to_schema_for_storing(
        *allocator_, session_info_->get_dtc_params(), qualified))) {
    } else {
      ret = routine.set_priv_user(qualified);
    }
  }
  return ret;
}

int ObCreateRoutineResolver::resolve_sp_name(const peg::Node *parse_node,
                                             obcall::ObCreateRoutineArg *crt_routine_arg)
{
  int ret = OB_SUCCESS;
  CK(OB_NOT_NULL(parse_node), OB_NOT_NULL(session_info_), OB_NOT_NULL(crt_routine_arg));
  if (OB_SUCC(ret)) {
    ObRoutineInfo &proc_info = crt_routine_arg->routine_info_;
    ObString db_name, sp_name;
    if (OB_FAIL(ObResolverUtils::resolve_sp_name(*session_info_, peg::name_parts(*parse_node), *allocator_, db_name, sp_name))) {
    } else if (OB_FAIL(proc_info.set_routine_name(sp_name))) {
    } else {
      crt_routine_arg->db_name_ = db_name;
    }
  }
  return ret;
}

int ObCreateRoutineResolver::resolve_sp_body(const peg::Node *parse_node,
                                             ObRoutineInfo &routine_info)
{
  int ret = OB_SUCCESS;
  CK(OB_NOT_NULL(parse_node), OB_NOT_NULL(params_.syntax_));
  if (OB_SUCC(ret)) {
    ObString routine_body;
    routine_body = params_.syntax_->source(*parse_node);
    if (OB_FAIL(ObSQLUtils::convert_sql_text_to_schema_for_storing(
                  *allocator_, session_info_->get_dtc_params(), routine_body))) {
    } else if (OB_FAIL(routine_info.set_routine_body(routine_body))) {
    }
  }
  return ret;
}

int ObCreateRoutineResolver::collect_ref_obj_info(int64_t ref_obj_id, int64_t ref_timestamp,
                                                  ObDependencyTableType dependent_type)
{
  int ret = OB_SUCCESS;
  CK (OB_NOT_NULL(stmt_));
  if (OB_SUCC(ret)) {
    obcall::ObCreateRoutineArg &crt_routine_arg =
        static_cast<ObCreateRoutineStmt *>(stmt_)->get_routine_arg();
    ObObjectType dep_obj_type = crt_routine_arg.routine_info_.get_object_type();
    OV (ObObjectType::INVALID != dep_obj_type);
    OZ (ObDependencyInfo::collect_dep_info(crt_routine_arg.dependency_infos_, dep_obj_type,
                                           ref_obj_id, ref_timestamp, dependent_type));
    OZ (ob_add_ddl_dependency(ref_obj_id,
                              ObSchemaObjVersion::get_schema_type(dependent_type),
                              ref_timestamp,
                              crt_routine_arg));
  }
  return ret;
}

int ObCreateRoutineResolver::set_routine_param(const ObIArray<ObObjAccessIdx> &access_idxs,
                                               ObRoutineParam &routine_param)
{
  int ret = OB_SUCCESS;
  CK (ObObjAccessIdx::is_table_column(access_idxs)
      || ObObjAccessIdx::is_package_variable(access_idxs)
      || ObObjAccessIdx::is_table(access_idxs)
      || ObObjAccessIdx::is_pkg_type(access_idxs));
  CK (OB_NOT_NULL(params_.session_info_));
  if (ObObjAccessIdx::is_table_column(access_idxs)) {
    const ObTableSchema *table = nullptr;
    CK (2 == access_idxs.count() || 3 == access_idxs.count()); // table.col or db.table.col
    OX (routine_param.set_param_type(ObExtendType));
    OX (routine_param.set_table_col_type());
    OX (routine_param.set_type_name(access_idxs.at(access_idxs.count() - 1).var_name_)); // table column name
    OX (routine_param.set_type_subname(access_idxs.at(access_idxs.count() - 2).var_name_));
    if (OB_FAIL(ret)) {
    } else if (3 == access_idxs.count()) {
      routine_param.set_type_owner(access_idxs.at(0).var_index_);
      CK (OB_NOT_NULL(params_.schema_checker_));
      OZ (params_.schema_checker_->get_table_schema(
              access_idxs.at(1).var_index_, table));
      CK (OB_NOT_NULL(table));
    } else {
      CK (OB_NOT_NULL(params_.schema_checker_));
      OZ (params_.schema_checker_->get_table_schema(
              access_idxs.at(0).var_index_, table));
      CK (OB_NOT_NULL(table));
      if (OB_SUCC(ret) && ObCharset::case_insensitive_equal(table->get_table_name_str(), routine_param.get_type_subname())) {
        routine_param.set_type_owner(table->get_database_id());
      }
    }
    OZ (collect_ref_obj_info(table->get_table_id(), table->get_schema_version(),
                             ObDependencyTableType::DEPENDENCY_TABLE));
  } else if (ObObjAccessIdx::is_package_variable(access_idxs)) {
    CK (2 == access_idxs.count() || 3 == access_idxs.count()); // pkg.var or db.pkg.var
    OX (routine_param.set_param_type(ObExtendType));
    OX (routine_param.set_pkg_var_type());
    OX (routine_param.set_type_name(access_idxs.at(access_idxs.count() - 1).var_name_));
    OX (routine_param.set_type_subname(access_idxs.at(access_idxs.count() - 2).var_name_));
    if (OB_FAIL(ret)) {
    } else if (3 == access_idxs.count()) {
      {
        OX (routine_param.set_type_owner(OB_SYS_DATABASE_ID));
      }
    } else { // var in system package
      OX (routine_param.set_type_owner(OB_SYS_DATABASE_ID));
    }
    if (OB_SUCC(ret)) {
      const int64_t package_id = access_idxs.at(access_idxs.count() - 2).var_index_;
      const ObPackageInfo* package_info = nullptr;
      ObSchemaGetterGuard* schema_guard = nullptr;
      CK (OB_NOT_NULL(params_.schema_checker_));
      OX (schema_guard = schema_checker_->get_schema_guard());
      CK (OB_NOT_NULL(schema_guard));
      OZ (schema_guard->get_package_info(
                                         package_id, package_info),
          package_id);
      CK (OB_NOT_NULL(package_info));
      OZ (collect_ref_obj_info(package_id, package_info->get_schema_version(),
                               ObDependencyTableType::DEPENDENCY_PACKAGE));
    }
  } else if (ObObjAccessIdx::is_table(access_idxs)) {
    const ObTableSchema *table = nullptr;
    CK (1 == access_idxs.count() || 2 == access_idxs.count());
    OX (routine_param.set_param_type(ObExtendType));
    OX (routine_param.set_table_row_type());
    OX (routine_param.set_type_name(access_idxs.at(access_idxs.count() - 1).var_name_)); // table name
    if (OB_FAIL(ret)) {
    } else if (2 == access_idxs.count()) {
      routine_param.set_type_owner(access_idxs.at(0).var_index_);
      CK (OB_NOT_NULL(params_.schema_checker_));
      OZ (params_.schema_checker_->get_table_schema(
              access_idxs.at(1).var_index_, table));
      CK (OB_NOT_NULL(table));
    } else {
      CK (OB_NOT_NULL(params_.schema_checker_));
      OZ (params_.schema_checker_->get_table_schema(
              access_idxs.at(0).var_index_, table));
      CK (OB_NOT_NULL(table));
      if (OB_SUCC(ret) && ObCharset::case_insensitive_equal(table->get_table_name_str(), routine_param.get_type_name())) {
        routine_param.set_type_owner(table->get_database_id());
      }
    }
    OZ (collect_ref_obj_info(table->get_table_id(), table->get_schema_version(),
                             ObDependencyTableType::DEPENDENCY_TABLE));
  } else if (ObObjAccessIdx::is_pkg_type(access_idxs)) {
    CK (access_idxs.count() >= 1 && access_idxs.count() <= 3);
    if (OB_FAIL(ret)) {
    } else {
      OX (routine_param.set_param_type(ObExtendType));
      OX (routine_param.set_pkg_type());
      OX (routine_param.set_type_name(access_idxs.at(access_idxs.count()-1).var_name_));
      if (2 == access_idxs.count()) { // pkg.type
        OX (routine_param.set_type_subname(access_idxs.at(0).var_name_));
        { // type in system package
          OX (routine_param.set_type_owner(OB_SYS_DATABASE_ID));
        }
      } else if (3 == access_idxs.count()) { // db.pkg.type
        OX (routine_param.set_type_subname(access_idxs.at(1).var_name_));
        {
          OX (routine_param.set_type_owner(OB_SYS_DATABASE_ID));
        }
      }
      if (OB_SUCC(ret)) {
        const int64_t package_id = access_idxs.at(access_idxs.count() - 2).var_index_;
        const ObPackageInfo* package_info = nullptr;
        ObSchemaGetterGuard* schema_guard = nullptr;
        CK (OB_NOT_NULL(params_.schema_checker_));
        OX (schema_guard = schema_checker_->get_schema_guard());
        CK (OB_NOT_NULL(schema_guard));
        OZ (schema_guard->get_package_info(
                                           package_id, package_info), package_id);
        CK (OB_NOT_NULL(package_info));
        OZ (collect_ref_obj_info(package_id, package_info->get_schema_version(),
                                 ObDependencyTableType::DEPENDENCY_PACKAGE));
      }
    }
  }
  return ret;
}

int ObCreateRoutineResolver::resolve_param_type(const peg::Node *type_node,
                                                const ObString &param_name,
                                                ObSQLSessionInfo &session_info,
                                                ObRoutineParam &routine_param)
{
  int ret = OB_SUCCESS;
  CK (OB_NOT_NULL(type_node));
  CK (OB_NOT_NULL(allocator_));
  if (OB_SUCC(ret)) {
    if (peg::NodeKind::RowType == type_node->kind()) { // %ROWTYPE
      ObArray<ObObjAccessIdx> access_idxs;
      ObArray<ObObjAccessIdent> obj_access_idents;
      CK (OB_NOT_NULL(schema_checker_),
          OB_NOT_NULL(schema_checker_->get_schema_guard()),
          OB_NOT_NULL(params_.expr_factory_),
          OB_NOT_NULL(params_.sql_proxy_));
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(ObPLResolver::resolve_obj_access_node(*type_node, params_.syntax_->source(),
                                                               session_info,
                                                               *(params_.expr_factory_),
                                                               *(schema_checker_->get_schema_guard()),
                                                               *(params_.sql_proxy_),
                                                               obj_access_idents,
                                                               access_idxs,
                                                               params_.package_guard_))) {
        // maybe dependent object not exist yet!
        if (ObPLResolver::is_object_not_exist_error(ret)) {
          ret = OB_SUCCESS;
          ObArray<ObObjAccessIdent> obj_access_idents;
          ObPLExternTypeInfo extern_type_info;
          CK (OB_NOT_NULL(params_.expr_factory_));
          OZ (ObPLResolver::resolve_obj_access_idents(*type_node,
                                                      *(params_.expr_factory_),
                                                      obj_access_idents,
                                                      session_info));
          OZ (ObPLResolver::resolve_extern_type_info(true,
                                                     *(schema_checker_->get_schema_guard()),
                                                     session_info,
                                                     obj_access_idents,
                                                     &extern_type_info));
          OX (routine_param.set_param_type(ObExtendType));
          OX (routine_param.set_type_owner(extern_type_info.type_owner_));
          OX (routine_param.set_type_name(extern_type_info.type_name_));
          OX (routine_param.set_type_subname(extern_type_info.type_subname_));
          OX (routine_param.set_extern_type_flag(
                              static_cast<ObParamExternType>(extern_type_info.flag_)));
          if (OB_SUCC(ret)) {
            LOG_USER_ERROR(OB_ERR_SP_UNDECLARED_TYPE,
                           extern_type_info.type_name_.length(), extern_type_info.type_name_.ptr());
          }
        }
      } else {
        uint64_t owner_id = OB_INVALID_ID;
        CK (!session_info.get_database_name().empty());
        OZ (schema_checker_->get_database_id(session_info.get_database_name(),
                                             owner_id));
        OX (routine_param.set_type_owner(owner_id));
        CK (OB_LIKELY(access_idxs.count() > 0));
        if (OB_SUCC(ret)) {
          if (ObObjAccessIdx::is_table(access_idxs) ||
              ObObjAccessIdx::is_package_cursor_variable(access_idxs)) {
            OZ (set_routine_param(access_idxs, routine_param));
          } else {
            ret = OB_ERR_WRONG_ROWTYPE;
            LOG_USER_ERROR(OB_ERR_WRONG_ROWTYPE,
                           access_idxs.at(access_idxs.count() - 1).var_name_.length(), access_idxs.at(access_idxs.count() - 1).var_name_.ptr());
          }
        }
      }
    } else { // Basic Type
      ObPLDataType data_type;
      pl::ObPLEnumSetCtx enum_set_ctx(*allocator_);
      data_type.reset();
      OX (data_type.set_enum_set_ctx(&enum_set_ctx));
      OZ (ObPLResolver::resolve_sp_scalar_type(*allocator_,
                                               type_node,
                                               param_name,
                                               *session_info_,
                                               data_type));
      if (OB_SUCC(ret) && data_type.is_pl_integer_type()) {
        routine_param.set_pl_integer_type(data_type.get_pl_integer_type());
      }
      if (OB_SUCC(ret) && OB_NOT_NULL(data_type.get_data_type())
          && data_type.get_data_type()->get_charset_type() == CHARSET_ANY) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED,
                       "character set ANY_CS not supported in standalone function/procedure");
      }
      common::ObIArray<common::ObString>* type_info = NULL;
      CK (OB_NOT_NULL(data_type.get_data_type()));
      OZ (data_type.get_type_info(type_info));
      if (OB_NOT_NULL(type_info)) {
        OZ (routine_param.set_extended_type_info(*type_info));
      }
      OX (routine_param.set_param_type(*(data_type.get_data_type())));
    }
  }
  return ret;
}



int ObCreateRoutineResolver::resolve_param_list(rust::Slice<const peg::Node> param_list, obcall::ObCreateRoutineArg &crt_routine_arg)
{
  int ret = OB_SUCCESS;
  ObString param_name;
  ObRoutineParam routine_param;
  ObPLDataType data_type;
  ObRoutineInfo &routine_info = crt_routine_arg.routine_info_;
  ObPLDependencyTable deps;
  CK(OB_NOT_NULL(session_info_));
  if (OB_SUCC(ret)) {
    if (param_list.size() > OB_MAX_PROC_PARAM_COUNT) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "number of formal parameters large than 65536");
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < param_list.size(); ++i) {
      const peg::Node &param_node = param_list[i];
      const peg::Node &name_node = peg::routine_parameter_name(param_node);
      const peg::Node &type_node = peg::routine_parameter_type(param_node);
      routine_param.reset();
      data_type.reset();
      if (OB_SUCC(ret)) {
        
        routine_param.set_sequence(routine_info.is_procedure()?i+1:i+2);
        routine_param.set_subprogram_id(routine_info.get_subprogram_id());
        routine_param.set_param_position(i+1);
        routine_param.set_param_level(0); //todo user defined type guangang.gg
        const auto name_node_text = name_node.text();
        param_name = syntax_text(name_node_text);
        if (OB_FAIL(check_dup_routine_param(routine_info.get_routine_params(), param_name))) {
        } else if (OB_FAIL(routine_param.set_param_name(param_name))) {
        } else if (OB_FAIL(resolve_param_type(&type_node,
                                              param_name,
                                              *session_info_,
                                              routine_param))) {
        }
      }
      if (OB_SUCC(ret)) {
        if (peg::routine_parameter_input(param_node) && peg::routine_parameter_output(param_node)) {
          routine_param.set_inout_sp_param_flag();
          routine_info.set_has_out_param();
        } else if (peg::routine_parameter_output(param_node)) {
          routine_param.set_out_sp_param_flag();
          routine_info.set_has_out_param();
        } else {
          routine_param.set_in_sp_param_flag();
        }
      }
      // set default value expr str
      if (OB_SUCC(ret)
          && peg::routine_parameter_has_default(param_node)) {
        {
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "stored procedure's paramlist use default value in mysql mode");
        }
      }
      if (OB_SUCC(ret)) {
        if (OB_FAIL(routine_info.add_routine_param(routine_param))) {
        }
      }
    }
  }
  ObString dep_attr;
  OZ (ObDependencyInfo::collect_dep_infos(deps,
                                          crt_routine_arg.dependency_infos_,
                                          routine_info.get_object_type(),
                                          0, dep_attr, dep_attr));
  OZ (ObDDLResolver::ob_add_ddl_dependency(deps, crt_routine_arg));
  return ret;
}

int ObCreateRoutineResolver::resolve_clause_list(
  rust::Slice<const peg::Node> clause_list, share::schema::ObRoutineInfo &func_info)
{
  int ret = OB_SUCCESS;
  if (clause_list.empty()) { // do nothing ...
  } else {
    ObProcType proc_type =
      ObRoutineType::ROUTINE_FUNCTION_TYPE == func_info.get_routine_type() ?
        ObProcType::STANDALONE_FUNCTION
          : ObRoutineType::ROUTINE_PROCEDURE_TYPE == func_info.get_routine_type() ?
            ObProcType::STANDALONE_PROCEDURE
              : ObProcType::INVALID_PROC_TYPE;
    ObPLDataType ret_type;
    if (func_info.is_function()) {
      const ObRoutineParam *routine_param = NULL;
      pl::ObPLEnumSetCtx enum_set_ctx(*(params_.allocator_));
      CK (OB_NOT_NULL(func_info.get_ret_info()));
      OX (routine_param = static_cast<const ObRoutineParam*>(func_info.get_ret_info()));
      CK (OB_NOT_NULL(routine_param));
      OX (ret_type.set_enum_set_ctx(&enum_set_ctx));
      OZ (pl::ObPLDataType::transform_from_iparam(routine_param,
                                                  *schema_checker_->get_schema_guard(),
                                                  *session_info_,
                                                  *allocator_,
                                                  *params_.sql_proxy_,
                                                  ret_type));
    }
    CK (proc_type != ObProcType::INVALID_PROC_TYPE);
    OZ (ObPLResolver::resolve_sf_clause(clause_list, &func_info, proc_type, ret_type));
  }
  return ret;
}

int ObCreateRoutineResolver::resolve_ret_type(const peg::Node *ret_type_node,
                                              share::schema::ObRoutineInfo &func_info)
{
  int ret = OB_SUCCESS;
  ObRoutineParam ret_type_param;
  CK (OB_NOT_NULL(session_info_));
  CK (OB_NOT_NULL(ret_type_node));
  OX (ret_type_param.set_sequence(ROUTINE_RET_TYPE_SEQUENCE));
  OX (ret_type_param.set_param_position(ROUTINE_RET_TYPE_POSITION));
  OX (ret_type_param.set_subprogram_id(func_info.get_subprogram_id()));
  OX (ret_type_param.set_param_level(0));
  OZ (resolve_param_type(ret_type_node, ObString(), *session_info_, ret_type_param));
  OZ (func_info.add_routine_param(ret_type_param));
  return ret;
}



command::DispatchRoute ObCreateRoutineStmt::dispatch_route() const
{
  return command::DispatchRoute::CreateRoutine;
}

ObCreateRoutineStmt::ObCreateRoutineStmt(common::ObIAllocator *name_pool)
    : ObDDLStmt(name_pool, stmt::T_CREATE_ROUTINE)
{}

ObCreateRoutineStmt::ObCreateRoutineStmt() : ObDDLStmt(stmt::T_CREATE_ROUTINE)
{}

ObCreateRoutineStmt::~ObCreateRoutineStmt() = default;

void ObCreateRoutineStmt::set_binding(rust::Box<command::RoutineDefinitionBinding> binding)
{
  binding_.emplace(std::move(binding));
}

const command::RoutineDefinitionBinding *ObCreateRoutineStmt::binding() const
{
  return binding_ ? &**binding_ : nullptr;
}

namespace command
{
struct RoutineDefinitionAdapter
{
  ObCreateRoutineResolver &resolver;
  ObCreateRoutineStmt *statement = nullptr;
  ObSqlString previous_database{};
  uint64_t previous_database_id = OB_INVALID_ID;
  bool switched_database = false;

  RoutineActorFact begin();
  int bind_header(RoutineKind kind, const peg::Node &name, RoutineDefinerInput definer, bool internal);
  int enter_database();
  int compile(RoutinePart part, const peg::Node &syntax);
  int restore_database();
};

static rust::Vec<uint8_t> routine_actor_bytes(const ObString &text)
{
  rust::Vec<uint8_t> result;
  result.reserve(text.length());
  for (const uint8_t byte : sql_bytes(text)) {
    result.push_back(byte);
  }
  return result;
}

RoutineActorFact RoutineDefinitionAdapter::begin()
{
  RoutineActorFact actor{};
  if (OB_ISNULL(statement = resolver.create_stmt<ObCreateRoutineStmt>())) {
    actor.code = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_ISNULL(resolver.session_info_) || OB_ISNULL(resolver.allocator_) ||
             OB_ISNULL(resolver.schema_checker_) || OB_ISNULL(resolver.schema_checker_->get_schema_guard())) {
    actor.code = OB_ERR_UNEXPECTED;
  } else {
    const auto &session = *resolver.session_info_;
    actor.username = routine_actor_bytes(session.get_user_name());
    actor.host = routine_actor_bytes(session.get_host_name());
    actor.superuser = session.has_user_super_privilege();
    actor.internal = session.is_inner();
  }
  return actor;
}

int RoutineDefinitionAdapter::bind_header(RoutineKind kind, const peg::Node &name, RoutineDefinerInput definer,
    bool internal)
{
  int ret = OB_SUCCESS;
  auto &request = statement->get_routine_arg();
  request.is_or_replace_ = internal;
  const auto type = kind == RoutineKind::Function ? ROUTINE_FUNCTION_TYPE : ROUTINE_PROCEDURE_TYPE;
  if (OB_FAIL(resolver.store_definer(syntax_text(definer.username), syntax_text(definer.host),
      definer.explicitly_named, request.routine_info_))) {
  } else if (OB_FAIL(resolver.resolve_sp_name(&name, &request))) {
  } else if (OB_FAIL(resolver.set_routine_info(type, request.routine_info_))) {
  }
  return ret;
}

int RoutineDefinitionAdapter::enter_database()
{
  int ret = OB_SUCCESS;
  auto &request = statement->get_routine_arg();
  uint64_t database_id = OB_INVALID_ID;
  const ObDatabaseSchema *database = nullptr;
  auto &guard = *resolver.schema_checker_->get_schema_guard();
  auto &session = *resolver.session_info_;
  if (OB_FAIL(guard.get_database_id(request.db_name_, database_id)) ||
      OB_FAIL(guard.get_database_schema(database_id, database)) || OB_ISNULL(database)) {
    ret = OB_ERR_BAD_DATABASE;
    LOG_USER_ERROR(OB_ERR_BAD_DATABASE, request.db_name_.length(), request.db_name_.ptr());
  } else if (database->get_database_name_str() != session.get_database_name()) {
    if (OB_FAIL(previous_database.append(session.get_database_name()))) {
    } else if (FALSE_IT(previous_database_id = session.get_database_id())) {
    } else if (OB_FAIL(session.set_default_database(database->get_database_name_str()))) {
    } else {
      session.set_database_id(database_id);
      request.routine_info_.set_database_id(database_id);
      switched_database = true;
    }
  } else {
    request.routine_info_.set_database_id(database_id);
  }
  return ret;
}

int RoutineDefinitionAdapter::compile(RoutinePart part, const peg::Node &syntax)
{
  auto &request = statement->get_routine_arg();
  switch (part) {
    case RoutinePart::Body:
      return resolver.resolve_sp_body(&syntax, request.routine_info_);
    case RoutinePart::ReturnType:
      return resolver.resolve_ret_type(&syntax, request.routine_info_);
    case RoutinePart::ParametersAndCharacteristics: {
      int ret = resolver.resolve_param_list(peg::routine_parameters(syntax), request);
      if (OB_SUCC(ret)) {
        ret = resolver.resolve_clause_list(peg::routine_characteristics(syntax), request.routine_info_);
      }
      return ret;
    }
    case RoutinePart::Dependencies:
      return resolver.analyze_router_sql(&request);
  }
  return OB_ERR_UNEXPECTED;
}

int RoutineDefinitionAdapter::restore_database()
{
  int ret = OB_SUCCESS;
  if (switched_database) {
    if (OB_FAIL(resolver.session_info_->set_default_database(previous_database.string()))) {
      LOG_ERROR("failed to reset default database", K(ret), K(previous_database));
    } else {
      resolver.session_info_->set_database_id(previous_database_id);
    }
  }
  return ret;
}

RoutineActorFact begin_routine_definition(RoutineDefinitionAdapter &ctx) noexcept
{
  return ctx.begin();
}

int32_t prepare_routine_header(RoutineDefinitionAdapter &ctx, RoutineKind kind, const peg::Node &name,
    RoutineDefinerInput definer, bool internal) noexcept
{
  return ctx.bind_header(kind, name, definer, internal);
}

int32_t enter_routine_database(RoutineDefinitionAdapter &ctx) noexcept
{
  return ctx.enter_database();
}

int32_t compile_routine_part(RoutineDefinitionAdapter &ctx, RoutinePart part, const peg::Node &syntax) noexcept
{
  return ctx.compile(part, syntax);
}

int32_t restore_routine_database(RoutineDefinitionAdapter &ctx) noexcept
{
  return ctx.restore_database();
}
} // namespace command

int ObCreateRoutineResolver::resolve(const peg::Node &statement)
{
  int ret = OB_SUCCESS;
  command::RoutineDefinitionAdapter adapter{*this};
  auto binding = command::bind_create_routine(statement, adapter);
  using Status = command::RoutineDefinitionStatus;
  switch (binding->routine_definition_status()) {
    case Status::Bound: {
      auto &request = adapter.statement->get_routine_arg();
      request.error_info_.collect_error_info(&request.routine_info_);
      adapter.statement->set_binding(std::move(binding));
      break;
    }
    case Status::WrongStatement:
      ret = OB_INVALID_ARGUMENT;
      break;
    case Status::ServiceError:
      ret = binding->routine_definition_code();
      break;
    case Status::DefinerDenied:
      ret = OB_ERR_NO_PRIVILEGE;
      LOG_WARN("no privilege", K(ret));
      break;
  }
  return ret;
}

} // namespace sql
} // namespace oceanbase
