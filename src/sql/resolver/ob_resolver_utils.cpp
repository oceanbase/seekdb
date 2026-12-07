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

#include "rust/sql_binding.h"
#include "lib/file/path_operations.h"
#include "rust/config.h"
#include <inttypes.h>
#include <optional>
#include "rust/sql_command.h"
#include "sql/sql_text.h"
#include "share/config/ob_config_helper.h"
#include "sql/resolver/cmd/ob_load_data_stmt.h"

#include "sql/engine/cmd/ob_load_data_parser.h"
#include "sql/resolver/ob_resolver_utils.h"
#include "sql/resolver/ob_schema_checker.h"
#include "sql/resolver/expr/ob_raw_expr_util.h"
#include "sql/ddl_schema_utils.h"
#include "sql/pl/resolve_context.h"
#include "sql/resolver/expr/schema_partition_expr.h"
#include "sql/code_generator/ob_column_index_provider.h"
#include "lib/utility/utility.h"
#include "sql/resolver/expr/partition_expression_adapter.h"
#include "sql/pl/ob_pl_package.h"
#include "sql/pl/ob_pl_build.h"
#include "sql/rewrite/ob_transform_utils.h"
#include "sql/engine/expr/ob_datum_cast.h"
#include "sql/engine/expr/ob_expr_cast.h"
#include "sql/pl/ob_pl_dependency_util.h"

namespace oceanbase
{
using namespace common;
using namespace share::schema;
using namespace obcall;
using namespace pl;
namespace sql
{
ObItemType ObResolverUtils::item_type_ = T_INVALID;

const ObString ObResolverUtils::stmt_type_string[] = {
#define OB_STMT_TYPE_DEF(stmt_type, priv_check_func, id, action_type) ObString::make_string(#stmt_type),
#include "share/statement/ob_stmt_type.h"
#undef OB_STMT_TYPE_DEF
};

int ObResolverUtils::append_generated_column(
    ObIArray<const ObColumnSchemaV2 *> &cols,
    const ObColumnSchemaV2 *existing_col,
    ObColumnSchemaV2 *generated_col)
{
  int ret = OB_SUCCESS;
  if (OB_NOT_NULL(existing_col)) {
    if (OB_FAIL(cols.push_back(existing_col))) {
    }
  } else {
    if (OB_ISNULL(generated_col)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(cols.push_back(generated_col))) {
    }
  }
  return ret;
}

int ObResolverUtils::get_user_type(ObIAllocator *allocator,
                                   ObSQLSessionInfo *session_info,
                                   ObPlanCache *plan_cache,
                                   ObMySQLProxy *sql_proxy,
                                   share::schema::ObSchemaGetterGuard *schema_guard,
                                   pl::ObPLPackageGuard &package_guard,
                                   uint64_t type_id,
                                   const pl::ObUserDefinedType *&user_type)
{
  int ret = OB_SUCCESS;
  CK (OB_NOT_NULL(allocator));
  CK (OB_NOT_NULL(session_info));
  CK (OB_NOT_NULL(plan_cache));
  CK (OB_NOT_NULL(sql_proxy));
  CK (OB_NOT_NULL(schema_guard));
  OX (user_type = NULL);
  if (OB_SUCC(ret)) {
    pl::ObPLResolveCtx resolve_ctx(
      *allocator, *session_info, *schema_guard, package_guard, *sql_proxy, false);
    resolve_ctx.params_.plan_cache_ = plan_cache;
    resolve_ctx.params_.srs_provider_ = nullptr;
    resolve_ctx.params_.lob_read_service_ = nullptr;
    if (!package_guard.is_inited()) {
      OZ (package_guard.init());
    }
    OZ (resolve_ctx.get_user_type(type_id, user_type, allocator));
  }
  return ret;
}

int ObResolverUtils::get_all_function_table_column_names(const TableItem &table_item,
                                                         ObResolverParams &params,
                                                         ObIArray<ObString> &column_names)
{
  int ret = OB_SUCCESS;
  ObRawExpr *table_expr = NULL;
  ObPLPackageGuard *package_guard = nullptr;
  const ObUserDefinedType *user_type = NULL;
  ObExecContext *exec_ctx = params.session_info_->get_cur_exec_ctx();
  CK (OB_NOT_NULL(exec_ctx));
  OZ (exec_ctx->get_package_guard(package_guard));
  CK (OB_NOT_NULL(package_guard));
  CK (OB_LIKELY(table_item.is_function_table()));
  CK (OB_NOT_NULL(table_expr = table_item.function_table_expr_));
  CK (table_expr->get_udt_id() != OB_INVALID_ID);

  CK (OB_NOT_NULL(params.schema_checker_));
  OZ (ObResolverUtils::get_user_type(
    params.allocator_, params.session_info_, params.plan_cache_, params.sql_proxy_,
    params.schema_checker_->get_schema_guard(),
    *package_guard,
    table_expr->get_udt_id(), user_type));
  CK (OB_NOT_NULL(user_type));
  if (OB_SUCC(ret) && !user_type->is_collection_type()) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "user define type is not collation type in function table");
  }
  const ObCollectionType *coll_type = NULL;
  CK (OB_NOT_NULL(coll_type = static_cast<const ObCollectionType*>(user_type)));
  if (OB_SUCC(ret)
      && !coll_type->get_element_type().is_obj_type()
      && !coll_type->get_element_type().is_record_type()
      && !coll_type->get_element_type().is_collection_type()) {
    ret = OB_NOT_SUPPORTED;
    ObString err;
    err.write(coll_type->get_name().ptr(), coll_type->get_name().length());
    err.write(" collation type in table function\0", sizeof(" collation type in table function\0"));
    LOG_USER_ERROR(OB_NOT_SUPPORTED, err.ptr());
  }
  if (OB_SUCC(ret) && (coll_type->get_element_type().is_obj_type()
                      || coll_type->get_element_type().is_collection_type())) {
    OZ (column_names.push_back(ObString("COLUMN_VALUE")));
  }
  if (OB_SUCC(ret) && coll_type->get_element_type().is_record_type()) {
    const ObRecordType *record_type = NULL;
    const ObUserDefinedType *user_type = NULL;
    CK (OB_NOT_NULL(params.schema_checker_));
    OZ (ObResolverUtils::get_user_type(
      params.allocator_, params.session_info_, params.plan_cache_, params.sql_proxy_,
      params.schema_checker_->get_schema_guard(),
      *package_guard,
      coll_type->get_element_type().get_user_type_id(), user_type));
    CK (OB_NOT_NULL(user_type));
    CK (user_type->is_record_type());
    CK (OB_NOT_NULL(record_type = static_cast<const ObRecordType *>(user_type)));
    for (int64_t i = 0; OB_SUCC(ret) && i < record_type->get_member_count(); ++i) {
      ObString name;
      const ObString *member_name = record_type->get_record_member_name(i);
      CK (OB_NOT_NULL(member_name));

      if (OB_FAIL(ret)) {
        // do nothing
      } else if (PL_TYPE_PACKAGE == user_type->get_type_from()) {
        OZ (ob_write_string(*params.allocator_, *member_name, name));
      } else {
        name = *member_name;
      }

      OZ (column_names.push_back(name));
    }
  }
  return ret;
}

int ObResolverUtils::check_function_table_column_exist(const TableItem &table_item,
                                                       ObResolverParams &params,
                                                       const ObString &column_name)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObString, 16> column_names;
  bool exist = false;
  OZ (get_all_function_table_column_names(table_item, params, column_names));
  for (int64_t i = 0; OB_SUCC(ret) && i < column_names.count(); ++i) {
    if (ObCharset::case_insensitive_equal(column_names.at(i), column_name)) {
      exist = true;
      break;
    }
  }
  if (!exist) {
    ret = OB_ERR_BAD_FIELD_ERROR;
  }
  return ret;
}

int ObResolverUtils::check_json_table_column_exists(const TableItem &table_item,
                                                    ObResolverParams &params,
                                                    const ObString &column_name,
                                                    bool& exists)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObString, 16> column_names;
  bool exist = false;
  CK(table_item.is_json_table());
  CK (OB_NOT_NULL(table_item.json_table_def_));

  ObJsonTableDef* jt_def = table_item.json_table_def_;

  for (size_t i = 0; OB_SUCC(ret) && i < jt_def->all_cols_.count(); ++i) {
    ObJtColBaseInfo* col_info = jt_def->all_cols_.at(i);
    if (col_info->col_type_ != NESTED_COL_TYPE) {
      ObString& cur_column_name = col_info->col_name_;
      if (ObCharset::case_insensitive_equal(cur_column_name, column_name)) {
        exists = true;
        break;
      }
    }
  }

  if (OB_SUCC(ret) && !exists) {
    ret = OB_ERR_BAD_FIELD_ERROR;
  }
  return ret;
}

int ObResolverUtils::collect_schema_version(share::schema::ObSchemaGetterGuard &schema_guard,
                                            const ObSQLSessionInfo *session_info,
                                            ObRawExpr *expr,
                                            ObIArray<ObSchemaObjVersion> &dependency_objects,
                                            bool is_called_in_sql,
                                            ObIArray<uint64_t> *dep_db_array)
{
  int ret = OB_SUCCESS;
  CK (OB_NOT_NULL(session_info));
  CK (OB_NOT_NULL(expr));

  if (OB_FAIL(ret)) {
  } else if (T_OP_GET_PACKAGE_VAR == expr->get_expr_type()) {
    uint64_t package_id = OB_INVALID_ID;
    const ObPackageInfo *spec_info = NULL;
    const ObPackageInfo *body_info = NULL;
    ObSchemaObjVersion ver;
    CK (expr->get_param_count() >= 3);
    OX (package_id = static_cast<const ObConstRawExpr *>(expr->get_param_expr(0))->get_value().get_uint64());
    if (package_id != OB_INVALID_ID) {
      OZ (pl::ObPLPackageManager::get_package_schema_info(schema_guard, package_id, spec_info, body_info));
    }
    if (OB_NOT_NULL(spec_info)) {
      OX (ver.object_id_ = spec_info->get_package_id());
      OX (ver.version_ = spec_info->get_schema_version());
      OX (ver.object_type_ = DEPENDENCY_PACKAGE);
      OZ (dependency_objects.push_back(ver));
      if (OB_NOT_NULL(dep_db_array)) {
        OZ (dep_db_array->push_back(spec_info->get_database_id()));
      }
    }
    if (OB_NOT_NULL(body_info)) {
      OX (ver.object_id_ = body_info->get_package_id());
      OX (ver.version_ = body_info->get_schema_version());
      OX (ver.object_type_ = DEPENDENCY_PACKAGE_BODY);
      OZ (dependency_objects.push_back(ver));
      if (OB_NOT_NULL(dep_db_array)) {
        OZ (dep_db_array->push_back(body_info->get_database_id()));
      }
    }
  } else if (T_FUN_UDF == expr->get_expr_type()) {
    ObUDFRawExpr *udf_expr = static_cast<ObUDFRawExpr*>(expr);
    ObSchemaObjVersion ver;
    uint64_t database_id = OB_INVALID_ID;
    CK (OB_NOT_NULL(udf_expr));
    if (OB_SUCC(ret) && udf_expr->need_add_dependency()) {
      OZ (schema_guard.get_database_id((udf_expr->get_database_name().empty() || (0 == udf_expr->get_database_name().case_compare(OB_SYS_DATABASE_NAME)))
                                        ? session_info->get_database_name() : udf_expr->get_database_name(),
					database_id));
      ObArray<ObSchemaObjVersion> vers;
      OZ (udf_expr->get_schema_object_version(schema_guard, vers));
      for (int64_t i = 0; OB_SUCC(ret) && i < vers.count(); ++i) {
        OZ (dependency_objects.push_back(vers.at(i)));
        if (OB_NOT_NULL(dep_db_array)) {
          OZ (dep_db_array->push_back(database_id));
        }
      }
    }
    OX (expr->set_is_called_in_sql(is_called_in_sql));
  } else if (T_FUN_PL_OBJECT_CONSTRUCT == expr->get_expr_type()
             || T_FUN_PL_COLLECTION_CONSTRUCT == expr->get_expr_type()
             || T_OBJ_ACCESS_REF == expr->get_expr_type()) {
    for (int64_t i = 0; OB_SUCC(ret) && i < expr->get_param_count(); ++i) {
      OZ (collect_schema_version(schema_guard,
                                 session_info,
                                 expr->get_param_expr(i),
                                 dependency_objects,
                                 is_called_in_sql,
                                 dep_db_array));
    }
  }

  return ret;
}

namespace {

}

int32_t command::compare_enum_set_members(int32_t collation, rust::Slice<const uint8_t> left,
    rust::Slice<const uint8_t> right) noexcept
{
  return ObCharset::strcmp(static_cast<ObCollationType>(collation),
      reinterpret_cast<const char *>(left.data()), left.size(),
      reinterpret_cast<const char *>(right.data()), right.size());
}

int ObResolverUtils::enum_set_display_length(const ObIArray<ObString> &labels,
                                            ObCollationType collation,
                                            bool is_set,
                                            int32_t &length)
{
  int ret = OB_SUCCESS;
  ObSEArray<int32_t, 8> character_counts;
  FOREACH_CNT_X(label, labels, OB_SUCC(ret)) {
    OZ(character_counts.push_back(static_cast<int32_t>(
        ObCharset::strlen_char(collation, label->ptr(), label->length()))));
  }
  if (OB_SUCC(ret)) {
    const auto &separator = ObCharsetUtils::get_const_str(collation, ',');
    length = command::enum_set_display_length(
        is_set, {character_counts.get_data(), static_cast<size_t>(character_counts.count())}, separator.length());
  }
  return ret;
}

int ObResolverUtils::check_extended_type_info(ObIAllocator &alloc,
                                              ObIArray<ObString> &type_infos,
                                              ObCollationType ori_cs_type,
                                              const ObString &col_name,
                                              ObObjType col_type,
                                              ObCollationType cs_type,
                                              ObSQLMode sql_mode,
                                              int32_t &display_length)
{
  int ret = OB_SUCCESS;
  const bool is_set = col_type == ObSetType;
  const ObString &separator = ObCharsetUtils::get_const_str(cs_type, ',');
  ObSEArray<command::EnumSetMemberFact, 8> members;
  FOREACH_CNT_X(value, type_infos, OB_SUCC(ret)) {
    OZ(ObCharset::charset_convert(alloc, *value, ori_cs_type, cs_type, *value));
  }
  FOREACH_CNT_X(value, type_infos, OB_SUCC(ret)) {
    const auto length = static_cast<ObString::obstr_size_t>(
        ObCharset::strlen_byte_no_sp(cs_type, value->ptr(), value->length()));
    value->assign_ptr(value->ptr(), length);
    const auto character_count = static_cast<int32_t>(
        ObCharset::strlen_char(cs_type, value->ptr(), value->length()));
    const bool contains_separator = is_set && ObCharset::instr(
        cs_type, value->ptr(), value->length(), separator.ptr(), separator.length()) != 0;
    OZ(members.push_back(command::EnumSetMemberFact{sql_bytes(*value), character_count, contains_separator}));
  }
  if (OB_SUCC(ret)) {
    using Status = command::EnumSetStatus;
    const auto validation = command::validate_enum_set_members({members.get_data(), static_cast<size_t>(members.count())},
        is_set, separator.length(), cs_type, is_strict_mode(sql_mode));
    for (const size_t index : validation.warnings) {
      const ObString &value = type_infos.at(index);
      LOG_USER_WARN(OB_ER_DUPLICATED_VALUE_IN_TYPE, col_name.length(), col_name.ptr(),
                     value.length(), value.ptr(), ob_sql_type_str(col_type));
    }
    switch (validation.status) {
      case Status::Valid:
        display_length = validation.display_length;
        break;
      case Status::MemberTooLong:
        ret = OB_ER_TOO_LONG_SET_ENUM_VALUE;
        LOG_USER_ERROR(OB_ER_TOO_LONG_SET_ENUM_VALUE, col_name.length(), col_name.ptr());
        break;
      case Status::SetSeparator: {
        const ObString &value = type_infos.at(validation.member);
        ret = OB_ERR_ILLEGAL_VALUE_FOR_TYPE;
        LOG_USER_ERROR(OB_ERR_ILLEGAL_VALUE_FOR_TYPE, "set", value.length(), value.ptr());
        break;
      }
      case Status::Duplicate: {
        const ObString &value = type_infos.at(validation.member);
        ret = OB_ER_DUPLICATED_VALUE_IN_TYPE;
        LOG_USER_ERROR(OB_ER_DUPLICATED_VALUE_IN_TYPE, col_name.length(), col_name.ptr(),
                       value.length(), value.ptr(), ob_sql_type_str(col_type));
        break;
      }
      case Status::TooMany:
        if (is_set) {
          ret = OB_ERR_TOO_BIG_SET;
          LOG_USER_ERROR(OB_ERR_TOO_BIG_SET, col_name.length(), col_name.ptr());
        } else {
          ret = OB_ER_TOO_BIG_ENUM;
          LOG_USER_ERROR(OB_ER_TOO_BIG_ENUM, col_name.length(), col_name.ptr());
        }
        break;
    }
  }
  return ret;
}

static int compatible_routine_parameter(const ObUserDefinedType *actual_param_type,
                                             const ObUserDefinedType *formal_param_type,
                                             bool &is_compatible)
{
  int ret = OB_SUCCESS;
  is_compatible = false;
  // Assigning One Record Variable to Another
  // You can assign the value of one record variable to another record variable only in these cases:
  // 1. The two variables have the same RECORD type.
  // 2. The target variable is declared with a RECORD type, the source variable is declared with %ROWTYPE,
  //    their fields match in number and order, and corresponding fields have the same data type.
  // 3. For record components of composite variables, the types of the composite variables need not match.
  if (actual_param_type->is_cursor_type() && formal_param_type->is_cursor_type()) {
    is_compatible = true;
  } else if (formal_param_type->is_generic_type()) {
    if ((formal_param_type->is_generic_adt_type() || formal_param_type->is_generic_record_type())
        && actual_param_type->is_record_type()) {
      is_compatible = true;
    } else if ((formal_param_type->is_generic_varray_type()
                || formal_param_type->is_generic_v2_table_type()
                || formal_param_type->is_generic_table_type()
                || formal_param_type->is_generic_collection_type())
               && actual_param_type->is_collection_type()) {
      is_compatible = true;
    }
  } else if (actual_param_type->is_record_type()
             && formal_param_type->is_record_type()
             && !actual_param_type->is_udt_type()
             && !formal_param_type->is_udt_type()
             && (actual_param_type->is_rowtype_type() || formal_param_type->is_rowtype_type())) {
    const ObRecordType *actual_r_type = static_cast<const ObRecordType *>(actual_param_type);
    const ObRecordType *formal_r_type = static_cast<const ObRecordType *>(formal_param_type);
    CK (OB_NOT_NULL(actual_r_type) && OB_NOT_NULL(formal_r_type));
    OZ (actual_r_type->is_compatble(*formal_r_type, is_compatible), KPC(actual_r_type), KPC(formal_r_type));
  }
  return ret;
}

static int compatible_routine_parameter(const ObPLINS &ns,
                                             uint64_t actual_param_type_id,
                                             uint64_t formal_param_type_id,
                                             bool &is_compatible)
{
  int ret = OB_SUCCESS;
  const ObUserDefinedType *actual_param_type = nullptr;
  const ObUserDefinedType *formal_param_type = nullptr;
  ObArenaAllocator allocator;
  is_compatible = false;
  // NOTICE: do not call this function when left_type_id equal to right_type_id
  CK (actual_param_type_id != formal_param_type_id);

  OZ (ns.get_user_type(actual_param_type_id, actual_param_type, &allocator));
  CK (OB_NOT_NULL(actual_param_type));
  OZ (ns.get_user_type(formal_param_type_id, formal_param_type, &allocator));
  CK (OB_NOT_NULL(formal_param_type));
  OZ (compatible_routine_parameter(actual_param_type, formal_param_type, is_compatible));
  return ret;
}

#define IS_NUMRIC_TYPE(type)  \
  (ob_is_int_tc(type)         \
   || ob_is_uint_tc(type)     \
   || ob_is_float_tc(type)    \
   || ob_is_double_tc(type)   \
   || ob_is_number_tc(type)   \
   || ob_is_decimal_int_tc(type))

int ObResolverUtils::check_type_match(ObResolverParams &params,
                                      ObRoutineMatchInfo::MatchInfo &match_info,
                                      ObRawExpr *expr,
                                      ObObjType src_type,
                                      uint64_t src_type_id,
                                      ObPLDataType &dst_pl_type)
{
  int ret = OB_SUCCESS;
  ObPLPackageGuard package_guard{};
  ObPLResolveCtx resolve_ctx(*(params.allocator_),
                             *(params.session_info_),
                             *(params.schema_checker_->get_schema_guard()),
                             package_guard,
                             *(params.sql_proxy_),
                             false);
  resolve_ctx.params_.plan_cache_ = params.plan_cache_;
  resolve_ctx.params_.pl_sql_runtime_ = params.pl_sql_runtime_;
  resolve_ctx.params_.pl_engine_ = params.pl_engine_;
  resolve_ctx.params_.srs_provider_ = params.srs_provider_;
  resolve_ctx.params_.lob_read_service_ = params.lob_read_service_;
  OZ (package_guard.init());
  OZ (check_type_match(
    resolve_ctx, match_info, expr, src_type, src_type_id, dst_pl_type));
  return ret;
}

int ObResolverUtils::check_type_match(const pl::ObPLResolveCtx &resolve_ctx,
                                      ObRoutineMatchInfo::MatchInfo &match_info,
                                      ObRawExpr *expr,
                                      ObObjType src_type,
                                      uint64_t src_type_id,
                                      ObPLDataType &dst_pl_type,
                                      bool is_sys_package)
{
  int ret = OB_SUCCESS;
  CK (OB_NOT_NULL(expr));
  if (OB_FAIL(ret)) {
    // do nothing ...
  } else if (T_QUESTIONMARK == expr->get_expr_type()
             && (resolve_ctx.is_prepare_protocol_
                 || !resolve_ctx.is_sql_scope_
                 || resolve_ctx.session_info_.get_pl_context() != NULL)
             && (ObUnknownType == expr->get_result_type().get_type()
                 || ObNullType == expr->get_result_type().get_type()
                 || (expr->get_result_type().is_mysql_question_mark_type()))) {
    OX (match_info =
      (ObRoutineMatchInfo::MatchInfo(false,
                                     ObUnknownType,
                                     dst_pl_type.get_obj_type())));
  } else if (T_NULL == expr->get_expr_type()
            || ObNullTC == ob_obj_type_class(src_type)) {
    // NULL can match any type
    OX (match_info =
      (ObRoutineMatchInfo::MatchInfo(false,
                                     dst_pl_type.get_obj_type(),
                                     dst_pl_type.get_obj_type())));
  } else {
    if (T_REF_QUERY == expr->get_expr_type() && !dst_pl_type.is_cursor_type()) {
      const ObQueryRefRawExpr *query_expr = static_cast<const ObQueryRefRawExpr*>(expr);
      CK (OB_NOT_NULL(query_expr));
      if (OB_SUCC(ret) && 1 != query_expr->get_output_column()) {
        ret = OB_ERR_TOO_MANY_VALUES;
      }
    }
    ObCollationType src_coll_type = expr->get_result_type().get_collation_type();
    if (OB_SUCC(ret)
        && dst_pl_type.is_cursor_type()
        && expr->get_result_type().get_extend_type() != ObPLType::PL_CURSOR_TYPE) {
      ret = OB_ERR_INVALID_TYPE_FOR_OP;
    }
    if (OB_FAIL(ret)) {
    } else if ((ObLongTextType == src_type)
               && (ObLongTextType == dst_pl_type.get_obj_type())) {
      if (src_coll_type
            == dst_pl_type.get_meta_type()->get_collation_type()
          || (src_coll_type != CS_TYPE_BINARY
              && dst_pl_type.get_meta_type()->get_collation_type() != CS_TYPE_BINARY)) {
        OX (match_info =
          (ObRoutineMatchInfo::MatchInfo(
            false, dst_pl_type.get_obj_type(), dst_pl_type.get_obj_type())));
      } else {
        // BLOB and CLOB cannot be implicitly converted, if LOB types are different, directly discard
        ret = OB_ERR_INVALID_TYPE_FOR_OP;
      }
    } else if (((ObLongTextType == src_type)\
                 && CS_TYPE_BINARY == src_coll_type)
              || ((ObLongTextType == dst_pl_type.get_obj_type())
                  && CS_TYPE_BINARY == dst_pl_type.get_meta_type()->get_collation_type())) {
      // BLOB cannot be converted to other types, other types cannot be converted to Blob, therefore Blob is directly eliminated
      ret = OB_ERR_INVALID_TYPE_FOR_OP;
    } else {
      OZ (check_type_match(
        resolve_ctx, match_info, expr, src_type, src_coll_type, src_type_id, dst_pl_type, is_sys_package));
    }
  }
  return ret;
}

int ObResolverUtils::check_type_match(const pl::ObPLResolveCtx &resolve_ctx,
                                      ObRoutineMatchInfo::MatchInfo &match_info,
                                      ObRawExpr *expr,
                                      ObObjType src_type,
                                      ObCollationType src_coll_type,
                                      uint64_t src_type_id,
                                      ObPLDataType &dst_pl_type,
                                      bool is_sys_package)
{
  int ret = OB_SUCCESS;

#define OBJ_TO_TYPE_CLASS(type) \
  (ObRawTC == ob_obj_type_class(type) ? ObStringTC : ob_obj_type_class(type))

  ObObjType dst_type = dst_pl_type.get_obj_type();
  // Case1: processing the same TypeClass scenario
  if (OBJ_TO_TYPE_CLASS(src_type) == OBJ_TO_TYPE_CLASS(dst_type)) {
    if (ob_obj_type_class(src_type) != ObExtendTC // Normal type TypeClass is the same
        || src_type_id == dst_pl_type.get_user_type_id()) { // Complex type TypeID is the same
      OX (match_info =
        (ObRoutineMatchInfo::MatchInfo(
          ObLongTextType == dst_type ? true : false,
          dst_type,
          dst_type)));
    } else if (dst_pl_type.is_cursor_type()) {
      // TODO: check cursor type compatible
      OX (match_info = (ObRoutineMatchInfo::MatchInfo(false, src_type, dst_type)));
    } else if (resolve_ctx.is_prepare_protocol_ &&
               ObExtendType == src_type &&
               is_mocked_anonymous_array_id(src_type_id) &&
               T_QUESTIONMARK == expr->get_expr_type()) { // anonymous array
      const ObConstRawExpr *const_expr = static_cast<const ObConstRawExpr*>(expr);
      int64_t idx = const_expr->get_value().get_unknown();
      CK (OB_NOT_NULL(resolve_ctx.params_.param_list_));
      CK (idx < resolve_ctx.params_.param_list_->count());
      if (OB_SUCC(ret)) {
        const ObObjParam &param = resolve_ctx.params_.param_list_->at(idx);
        const pl::ObPLComposite *src_composite = NULL;
        CK (OB_NOT_NULL(src_composite = reinterpret_cast<const ObPLComposite *>(param.get_ext())));
        if (OB_FAIL(ret)) {
        } else if (!dst_pl_type.is_collection_type()) {
          ret = OB_ERR_EXPRESSION_WRONG_TYPE;
        } else {
          const pl::ObPLCollection *src_coll = NULL;
          ObPLResolveCtx pl_resolve_ctx(resolve_ctx.allocator_,
                                        resolve_ctx.session_info_,
                                        resolve_ctx.schema_guard_,
                                        resolve_ctx.package_guard_,
                                        resolve_ctx.sql_proxy_,
                                        false);
          pl_resolve_ctx.params_.plan_cache_ = resolve_ctx.params_.plan_cache_;
          pl_resolve_ctx.params_.pl_sql_runtime_ = resolve_ctx.params_.pl_sql_runtime_;
          pl_resolve_ctx.params_.pl_engine_ = resolve_ctx.params_.pl_engine_;
          pl_resolve_ctx.params_.srs_provider_ = resolve_ctx.params_.srs_provider_;
          pl_resolve_ctx.params_.lob_read_service_ = resolve_ctx.params_.lob_read_service_;
          const pl::ObUserDefinedType *pl_user_type = NULL;
          const pl::ObCollectionType *coll_type = NULL;
          OZ (pl_resolve_ctx.get_user_type(dst_pl_type.get_user_type_id(), pl_user_type));
          CK (OB_NOT_NULL(coll_type = static_cast<const ObCollectionType *>(pl_user_type)));
          CK (OB_NOT_NULL(src_coll = static_cast<const ObPLCollection *>(src_composite)));
          if (OB_FAIL(ret)) {
          } else if (coll_type->get_element_type().is_obj_type() ^
                     src_coll->get_element_desc().is_obj_type()) {
            ret = OB_INVALID_ARGUMENT;
          } else if (coll_type->get_element_type().is_obj_type()) { // basic data type
            const ObDataType *src_data_type = &src_coll->get_element_desc();
            const ObDataType *dst_data_type = coll_type->get_element_type().get_data_type();
            if (dst_data_type->get_obj_type() == src_data_type->get_obj_type()) {
              // do nothing
            } else if (cast_supported(src_data_type->get_obj_type(),
                                      src_data_type->get_collation_type(),
                                      dst_data_type->get_obj_type(),
                                      dst_data_type->get_collation_type())) {
              // do nothing
            } else {
              ret = OB_INVALID_ARGUMENT;
            }
          } else {
            // element is composite type
            uint64_t element_type_id = src_coll->get_element_desc().get_udt_id();
            bool is_compatible = element_type_id == coll_type->get_element_type().get_user_type_id();
            if (!is_compatible) {
              OZ (compatible_routine_parameter(
                NULL == resolve_ctx.params_.secondary_namespace_
                    ? static_cast<const ObPLINS&>(resolve_ctx)
                    : static_cast<const ObPLINS&>(*resolve_ctx.params_.secondary_namespace_),
                element_type_id, coll_type->get_element_type().get_user_type_id(), is_compatible));
            }
            if (OB_SUCC(ret) && !is_compatible) {
              ret = OB_INVALID_ARGUMENT;
            }
          }
          OX (match_info = (ObRoutineMatchInfo::MatchInfo(false, src_type, dst_type)));
        }
      }
    } else {
      // Complex type TypeClass is the same, need to check compatibility
      bool is_compatible = false;
      OZ (compatible_routine_parameter(
              NULL == resolve_ctx.params_.secondary_namespace_
                  ? static_cast<const ObPLINS &>(resolve_ctx)
                  : static_cast<const ObPLINS &>(*resolve_ctx.params_.secondary_namespace_),
              src_type_id,
              dst_pl_type.get_user_type_id(),
              is_compatible),
          K(src_type_id), K(dst_pl_type), K(resolve_ctx.params_.is_execute_call_stmt_));
      if (OB_FAIL(ret)) {
      } else if (is_compatible) {
        OX (match_info = ObRoutineMatchInfo::MatchInfo(true, src_type, dst_type));
      } else {
        ret = OB_ERR_EXPRESSION_WRONG_TYPE;
      }
    }
  // Case2: Handle the scenario where TypeClass is different
  } else {
    // xmltype can not cast with varchar,
    if ((ObExtendTC == ob_obj_type_class(src_type)
          && !(ObUserDefinedSQLTC == ob_obj_type_class(dst_type)
                || ObExtendTC == ob_obj_type_class(dst_type)))
        || (ObUserDefinedSQLTC == ob_obj_type_class(src_type)
          && !(ObUserDefinedSQLTC == ob_obj_type_class(dst_type)
                || ObExtendTC == ob_obj_type_class(dst_type)))
        || ((ObUserDefinedSQLTC == ob_obj_type_class(dst_type)
            || ObExtendTC == ob_obj_type_class(dst_type))
          && !(ObUserDefinedSQLTC == ob_obj_type_class(src_type)
                || ObExtendTC == ob_obj_type_class(src_type)
                || ObGeometryTC == ob_obj_type_class(src_type)))) {
      ret = OB_ERR_INVALID_TYPE_FOR_OP;
    } else if (ObExtendTC == ob_obj_type_class(src_type) // Ordinary type cannot be converted to complex type and vice versa
        || ObExtendTC == ob_obj_type_class(dst_type)) {
      if (ObUserDefinedSQLTC == ob_obj_type_class(src_type)
          || ObUserDefinedSQLTC == ob_obj_type_class(dst_type)
          || ObGeometryTC == ob_obj_type_class(dst_type)
          || ObGeometryTC == ob_obj_type_class(src_type)) {
      // check can cast
      } else {
        ret = OB_ERR_INVALID_TYPE_FOR_OP;
      }
    } else { // Check if normal types can be mutually converted
      if (!cast_supported(
        src_type, src_coll_type, dst_type, dst_pl_type.get_meta_type()->get_collation_type())) {
        ret = OB_ERR_INVALID_TYPE_FOR_OP;
        LOG_ERROR("inconsistent datatypes",
          K(ret), K(src_type), K(src_coll_type),
          K(dst_type), K(dst_pl_type.get_meta_type()->get_collation_type()));
      }
    }
    bool is_numric_type = (IS_NUMRIC_TYPE(src_type) && IS_NUMRIC_TYPE(dst_type));
    OX (match_info = ObRoutineMatchInfo::MatchInfo(
      is_numric_type ? false : true, is_numric_type ? src_type : dst_type, dst_type));
    LOG_DEBUG("need cast",
             K(ret),
             K(src_type),
             K(dst_type),
             K(ob_obj_type_class(src_type)),
             K(ob_obj_type_class(dst_type)));
  }

#undef OBJ_TO_TYPE_CLASS
  return ret;
}

int ObResolverUtils::get_type_and_type_id(
  ObRawExpr *expr, ObObjType &type, uint64_t &type_id)
{
  int ret = OB_SUCCESS;
  CK (OB_NOT_NULL(expr));
  OX (type_id = expr->get_result_type().get_expr_udt_id());
  if (OB_FAIL(ret)) {
  } else if (IS_BOOL_OP(expr->get_expr_type())) {
    type = ObTinyIntType;
  } else if (T_FUN_PL_INTEGER_CHECKER == expr->get_expr_type()) {
    type = ObInt32Type;
  } else if (expr->get_result_type().is_geometry()) {
    type = ObGeometryType;
    type_id = T_OBJ_SDO_GEOMETRY;
  } else {
    type = expr->get_result_type().get_type();
  }
  CK (is_valid_obj_type(type));
  return ret;
}
// Check if the current parameters match the current routine
int ObResolverUtils::check_match(const pl::ObPLResolveCtx &resolve_ctx,
                                 const common::ObIArray<ObRawExpr *> &expr_params,
                                 const ObIRoutineInfo *routine_info,
                                 ObRoutineMatchInfo &match_info)
{
  int ret = OB_SUCCESS;
  bool is_sys_package = false;
  CK (OB_NOT_NULL(routine_info));
  if (OB_FAIL(ret)) {
  } else if (expr_params.count() > routine_info->get_param_count()) {
    ret = OB_ERR_SP_WRONG_ARG_NUM;
    LOG_WARN("argument count not match",
             K(ret), K(expr_params.count()), K(routine_info->get_param_count()));
  }
  OX (match_info.routine_info_ = routine_info);
  // MatchInfo initialization
  for (int64_t i = 0; OB_SUCC(ret) && i < routine_info->get_param_count(); ++i) {
    OZ (match_info.match_info_.push_back(ObRoutineMatchInfo::MatchInfo()));
  }

  OX (is_sys_package = (true));

  int64_t offset = 0;
  // Parse parameter expression array
  bool has_assign_param = false;
  int arg_cnt = routine_info->get_param_count();
  for (int64_t i = 0; OB_SUCC(ret) && offset < arg_cnt && i < expr_params.count(); ++i) {
    int64_t position = OB_INVALID_ID;
    ObObjType src_type;
    uint64_t src_type_id;
    ObPLDataType dst_pl_type;
    pl::ObPLEnumSetCtx enum_set_ctx(resolve_ctx.allocator_);
    ObRawExpr* expr = NULL;
    CK (OB_NOT_NULL(expr_params.at(i)));
    if (OB_FAIL(ret)) {
    } else if (T_SP_CPARAM == expr_params.at(i)->get_expr_type()) {
      ObCallParamRawExpr* call_expr = static_cast<ObCallParamRawExpr*>(expr_params.at(i));
      OX (has_assign_param = true);
      CK (OB_NOT_NULL(call_expr) && OB_NOT_NULL(call_expr->get_expr()));
      OZ (call_expr->get_expr()->extract_info());
      OZ (call_expr->get_expr()->deduce_type(&resolve_ctx.session_info_));
      CK (!call_expr->get_name().empty());
      OZ (routine_info->find_param_by_name(call_expr->get_name(), position));
      OX (expr = call_expr->get_expr());
      OZ (get_type_and_type_id(call_expr->get_expr(), src_type, src_type_id));
    } else if (has_assign_param) {
      ret = OB_ERR_POSITIONAL_FOLLOW_NAME;
    } else {
      OZ (expr_params.at(i)->extract_info());
      OZ (expr_params.at(i)->deduce_type(&resolve_ctx.session_info_));
      OX (position = i + offset);
      OX (expr = expr_params.at(i));
      OZ (get_type_and_type_id(expr_params.at(i), src_type, src_type_id));
    }
    // If a match has already been performed at the same position, it means that the given parameter appears twice in the parameter list
    if (OB_SUCC(ret)
        && (OB_INVALID_ID == position
            || position >= match_info.match_info_.count()
            || ObMaxType != match_info.match_info_.at(position).dest_type_)) {
      ret = OB_ERR_SP_WRONG_ARG_NUM;
      LOG_WARN("argument count not match",
             K(ret),
             K(expr_params.count()),
             K(routine_info->get_param_count()),
             K(position));
    }
    // Retrieve the type information at the matching position, for comparison
    ObIRoutineParam *routine_param = NULL;
    OZ (routine_info->get_routine_param(position, routine_param));
    CK (OB_NOT_NULL(routine_param));
    if (OB_FAIL(ret)) {
    } else if (routine_param->is_schema_routine_param()) {
      ObRoutineParam *param = static_cast<ObRoutineParam*>(routine_param);
      CK (OB_NOT_NULL(param));
      OX (dst_pl_type.set_enum_set_ctx(&enum_set_ctx));
      OZ (pl::ObPLDataType::transform_from_iparam(param,
                                                  resolve_ctx.schema_guard_,
                                                  resolve_ctx.session_info_,
                                                  resolve_ctx.allocator_,
                                                  resolve_ctx.sql_proxy_,
                                                  dst_pl_type,
                                                  NULL));
    } else {
      dst_pl_type = pl::get_pl_data_type(*routine_param);
    }
    if (OB_SUCC(ret) && OB_FAIL(check_type_match(resolve_ctx,
                                                 match_info.match_info_.at(position),
                                                 expr,
                                                 src_type,
                                                 src_type_id,
                                                 dst_pl_type,
                                                 is_sys_package))) {
      LOG_WARN("argument type not match", K(ret), K(i), KPC(expr_params.at(i)), K(src_type), K(dst_pl_type));
    }
  }
  // Handle missing parameters
  OZ (match_vacancy_parameters(*routine_info, match_info));
  return ret;
}

int ObResolverUtils::match_vacancy_parameters(
  const ObIRoutineInfo &routine_info, ObRoutineMatchInfo &match_info)
{
  int ret = OB_SUCCESS;
  // Handle missing parameters, if there is a default value fill with default value, otherwise throw an error
  for (int64_t i = 0; OB_SUCC(ret) && i < match_info.match_info_.count(); ++i) {
    ObIRoutineParam *routine_param = NULL;
    if(ObMaxType == match_info.match_info_.at(i).dest_type_) {
      OZ (routine_info.get_routine_param(i, routine_param));
      CK (OB_NOT_NULL(routine_param));
      if (OB_FAIL(ret)) {
      } else if (routine_param->get_default_value().empty()) {
        ret = OB_ERR_SP_WRONG_ARG_NUM;
        LOG_WARN("argument count not match",
               K(ret),
               K(routine_info.get_param_count()),
               K(i),
               K(match_info));
      } else {
        const pl::ObPLDataType routine_pl_type =
            pl::get_pl_data_type(*routine_param);
        OX (match_info.match_info_.at(i) =
          ObRoutineMatchInfo::MatchInfo(routine_param->is_default_cast(),
                                        routine_pl_type.get_obj_type(),
                                        routine_pl_type.get_obj_type()));
      }
    }
  }
  return ret;
}
// Handle the case where there are multiple matches
// Mainly handles cases that require cast, if a routine can be called without any cast, then it is the best match
// However, if there are multiple cases that can match without cast then report an error
// If all matches need to cast the same error
int ObResolverUtils::pick_routine(ObIArray<ObRoutineMatchInfo> &match_infos,
                                  const ObIRoutineInfo *&routine_info)
{
  int ret = OB_SUCCESS;
  routine_info = NULL;
  CK (match_infos.count() > 1);
  CK (OB_NOT_NULL(match_infos.at(0).routine_info_));
  // TODO: processing Prepare protocol selection, because there is no parameter type during Prepare, if multiple matches exist, randomly select one
  for (int64_t i = 0; OB_SUCC(ret) && i < match_infos.count(); ++i) {
    if (match_infos.at(i).has_unknow_type()) {
      routine_info = match_infos.at(i).routine_info_;
      break;
    }
  }
  // Select a Routine that can match without Cast
  ObSEArray<ObRoutineMatchInfo, 16> tmp_match_infos;
  if (OB_SUCC(ret) && OB_ISNULL(routine_info)) {
    for (int64_t i = 0; OB_SUCC(ret) && i < match_infos.count(); ++i) {
      if (!match_infos.at(i).need_cast()) {
        if (match_infos.at(i).match_same_type()) {
          if (OB_NOT_NULL(routine_info)) {
            ret = OB_ERR_FUNC_DUP;
            LOG_USER_ERROR(OB_ERR_FUNC_DUP, match_infos.at(0).routine_info_->get_routine_name().length(),
                           match_infos.at(0).routine_info_->get_routine_name().ptr());
          } else {
            routine_info = match_infos.at(i).routine_info_;
          }
        } else {
          OZ (tmp_match_infos.push_back(match_infos.at(i)));
        }
      }
    }
  }
  if (OB_SUCC(ret) && OB_ISNULL(routine_info)) {
    if (1 == tmp_match_infos.count()) {
      routine_info = tmp_match_infos.at(0).routine_info_;
    } else if (0 == tmp_match_infos.count()) {
      tmp_match_infos.assign(match_infos);
    }
  }

// Formal Parameters that Differ Only in Numeric Data Type:
// PL/SQL looks for matching numeric parameters in this order:
// 1. PLS_INTEGER (or BINARY_INTEGER, an identical data type)
// 2. NUMBER
// 3. BINARY_FLOAT
// 4. BINARY_DOUBLE
// Actually tested, the priority of PLS_INTEGER is the lowest

#define NUMRIC_TYPE_LEVEL(type)                                \
  (ob_is_number_tc(type) || ob_is_decimal_int(type)) ? 1       \
    : ob_is_float_tc(type) ? 2                                 \
      : ob_is_double_tc(type) ? 3                              \
        : ob_is_int_tc(type) || ob_is_uint_tc(type) ? 4 : 5;
  // Processing all matches requires going through Cast
  if (OB_SUCC(ret) && OB_ISNULL(routine_info)) {
    ObSEArray<int, 16> numric_args;
    // Determine if only Numric is different, if not then report an error directly, otherwise record the position of the Numric different parameters
    for (int64_t i = 0; OB_SUCC(ret) && i < tmp_match_infos.at(0).match_info_.count(); ++i) {
      for (int64_t j = 1; OB_SUCC(ret) && j < tmp_match_infos.count(); ++j) {
        if (ob_obj_type_class(tmp_match_infos.at(0).get_type(i))
              == ob_obj_type_class(tmp_match_infos.at(j).get_type(i))) {
          // do nothing ...
        } else if (!(IS_NUMRIC_TYPE(tmp_match_infos.at(0).get_type(i)))
                  || !(IS_NUMRIC_TYPE(tmp_match_infos.at(j).get_type(i)))) {
          ret = OB_ERR_FUNC_DUP;
          LOG_USER_ERROR(OB_ERR_FUNC_DUP, match_infos.at(0).routine_info_->get_routine_name().length(),
                         match_infos.at(0).routine_info_->get_routine_name().ptr());
        } else {
          OZ (numric_args.push_back(i));
        }
      }
    }
    // Select a Routine according to priority
    int64_t pos = -1;
    for (int64_t i = 0; OB_SUCC(ret) && i < numric_args.count(); ++i) {
      int64_t tmp_pos = 0;
      for (int64_t j = 1; OB_SUCC(ret) && j < tmp_match_infos.count(); ++j) {
        int level1 = NUMRIC_TYPE_LEVEL(tmp_match_infos.at(j).get_type(numric_args.at(i)));
        int level2 = NUMRIC_TYPE_LEVEL(tmp_match_infos.at(tmp_pos).get_type(numric_args.at(i)));
        if (level1 < level2) {
          OX (tmp_pos = j);
        }
      }
      if (-1 == pos) {
        pos = tmp_pos;
      } else if (pos != tmp_pos) {
        ret = OB_ERR_FUNC_DUP;
        LOG_USER_ERROR(OB_ERR_FUNC_DUP, match_infos.at(0).routine_info_->get_routine_name().length(),
                       match_infos.at(0).routine_info_->get_routine_name().ptr());
      }
    }
    if (OB_SUCC(ret) && numric_args.count() > 0) {
      CK (pos != -1);
      OX (routine_info = tmp_match_infos.at(pos).routine_info_);
    }
  }

#undef NUMRIC_TYPE_LEVEL

  if (OB_SUCC(ret) && OB_ISNULL(routine_info)) {
    ret = OB_ERR_FUNC_DUP;
    LOG_USER_ERROR(OB_ERR_FUNC_DUP, match_infos.at(0).routine_info_->get_routine_name().length(),
                  match_infos.at(0).routine_info_->get_routine_name().ptr());
  }
  return ret;
}

#undef IS_NUMRIC_TYPE
// Find the best match from multiple routines with the same name
int ObResolverUtils::pick_routine(const pl::ObPLResolveCtx &resolve_ctx,
                                  const common::ObIArray<ObRawExpr *> &expr_params,
                                  const common::ObIArray<const ObIRoutineInfo *> &routine_infos,
                                  const ObIRoutineInfo *&routine_info)
{
  int ret = OB_SUCCESS;
  routine_info = NULL;
  common::ObSEArray<ObRoutineMatchInfo, 16> match_infos;
  for (int64_t i = 0; OB_SUCC(ret) && i < routine_infos.count(); ++i) {
    ObRoutineMatchInfo match_info;
    if (OB_FAIL(check_match(resolve_ctx, expr_params, routine_infos.at(i), match_info))) {
      ret = (OB_ERR_SP_WRONG_ARG_NUM == ret
             || OB_ERR_SP_UNDECLARED_VAR == ret
             || OB_ERR_EXPRESSION_WRONG_TYPE == ret
             || OB_ERR_INVALID_TYPE_FOR_OP == ret) ? OB_SUCCESS : ret;
    } else {
      OZ (match_infos.push_back(match_info));
    }
  }
  if (OB_FAIL(ret)) {
  } else if (0 == match_infos.count()) { // No matching routine, directly report an error
    ret = OB_ERR_SP_WRONG_ARG_NUM;
    // ret = OB_ERR_CALL_WRONG_ARG;
  } else if (1 == match_infos.count()) { // exactly one, directly return
    CK (OB_NOT_NULL(match_infos.at(0).routine_info_));
    OX (routine_info = match_infos.at(0).routine_info_);
  } else { // Multiple matches exist, continue pick
    OZ (pick_routine(match_infos, routine_info));
  }
  return ret;
}


int ObResolverUtils::pick_routine(const pl::ObPLResolveCtx &resolve_ctx,
                              const common::ObIArray<ObRawExpr *> &expr_params,
                              const common::ObIArray<const ObIRoutineInfo *> &routine_infos,
                              const share::schema::ObRoutineInfo *&routine_info)
{
  int ret = OB_SUCCESS;
  const share::schema::ObIRoutineInfo *i_routine_info = NULL;
  OZ (pick_routine(resolve_ctx, expr_params, routine_infos, i_routine_info));
  OX (routine_info = static_cast<const share::schema::ObRoutineInfo*>(i_routine_info));
  return ret;
}

stmt::StmtType ObResolverUtils::get_stmt_type_by_item_type(const ObItemType item_type)
{
  stmt::StmtType type;
  switch (item_type) {
#define SET_STMT_TYPE(item_type) \
  case item_type: {              \
    type = stmt::item_type;      \
  } break;
      // dml
      SET_STMT_TYPE(T_SELECT);
      SET_STMT_TYPE(T_INSERT);
      SET_STMT_TYPE(T_DELETE);
      SET_STMT_TYPE(T_UPDATE);
      SET_STMT_TYPE(T_REPLACE);
      // ps
      SET_STMT_TYPE(T_PREPARE);
      SET_STMT_TYPE(T_EXECUTE);
      SET_STMT_TYPE(T_DEALLOCATE);
      // ddl
      // database
      SET_STMT_TYPE(T_CREATE_DATABASE);
      SET_STMT_TYPE(T_ALTER_DATABASE);
      SET_STMT_TYPE(T_DROP_DATABASE);
      // table
      SET_STMT_TYPE(T_CREATE_TABLE);
      SET_STMT_TYPE(T_DROP_TABLE);
      SET_STMT_TYPE(T_RENAME_TABLE);
      SET_STMT_TYPE(T_TRUNCATE_TABLE);
      SET_STMT_TYPE(T_CREATE_TABLE_LIKE);
      SET_STMT_TYPE(T_FORK_TABLE);
      SET_STMT_TYPE(T_ALTER_TABLE);
      SET_STMT_TYPE(T_OPTIMIZE_TABLE);
      // view
      SET_STMT_TYPE(T_CREATE_VIEW);
      SET_STMT_TYPE(T_ALTER_VIEW);
      SET_STMT_TYPE(T_DROP_VIEW);
      // index
      SET_STMT_TYPE(T_CREATE_INDEX);
      SET_STMT_TYPE(T_DROP_INDEX);
      // recyclebin restore
      SET_STMT_TYPE(T_RECYCLEBIN_RESTORE_DATABASE);
      SET_STMT_TYPE(T_RECYCLEBIN_RESTORE_TABLE);
      // purge
      SET_STMT_TYPE(T_PURGE_RECYCLEBIN);
      SET_STMT_TYPE(T_PURGE_DATABASE);
      SET_STMT_TYPE(T_PURGE_TABLE);
      SET_STMT_TYPE(T_PURGE_INDEX);
      // outline
      SET_STMT_TYPE(T_CREATE_OUTLINE);
      SET_STMT_TYPE(T_ALTER_OUTLINE);
      SET_STMT_TYPE(T_DROP_OUTLINE);
      // variable set
      SET_STMT_TYPE(T_VARIABLE_SET);
      // get diagnostics
      SET_STMT_TYPE(T_DIAGNOSTICS);
      // read only
      SET_STMT_TYPE(T_EXPLAIN);
      SET_STMT_TYPE(T_SHOW_COLUMNS);
      SET_STMT_TYPE(T_SHOW_TABLES);
      SET_STMT_TYPE(T_SHOW_DATABASES);
      SET_STMT_TYPE(T_SHOW_TABLE_STATUS);
      SET_STMT_TYPE(T_SHOW_SERVER_STATUS);
      SET_STMT_TYPE(T_SHOW_VARIABLES);
      SET_STMT_TYPE(T_SHOW_SCHEMA);
      SET_STMT_TYPE(T_SHOW_CREATE_DATABASE);
      SET_STMT_TYPE(T_SHOW_CREATE_TABLE);
      SET_STMT_TYPE(T_SHOW_CREATE_VIEW);
      SET_STMT_TYPE(T_SHOW_WARNINGS);
      SET_STMT_TYPE(T_SHOW_ERRORS);
      SET_STMT_TYPE(T_SHOW_GRANTS);
      SET_STMT_TYPE(T_SHOW_CHARSET);
      SET_STMT_TYPE(T_SHOW_COLLATION);
      SET_STMT_TYPE(T_SHOW_PARAMETERS);
      SET_STMT_TYPE(T_SHOW_INDEXES);
      SET_STMT_TYPE(T_SHOW_PROCESSLIST);
      SET_STMT_TYPE(T_SHOW_TRIGGERS);
      SET_STMT_TYPE(T_SHOW_RECYCLEBIN);
      SET_STMT_TYPE(T_SHOW_STATUS);
      SET_STMT_TYPE(T_SHOW_TRACE);
      SET_STMT_TYPE(T_SHOW_ENGINES);
      SET_STMT_TYPE(T_SHOW_PROFILE);
      SET_STMT_TYPE(T_SHOW_ENGINE);
      SET_STMT_TYPE(T_SHOW_OPEN_TABLES);
      SET_STMT_TYPE(T_SHOW_PRIVILEGES);
      SET_STMT_TYPE(T_SHOW_CREATE_PROCEDURE);
      SET_STMT_TYPE(T_SHOW_CREATE_FUNCTION);
      SET_STMT_TYPE(T_SHOW_PROCEDURE_STATUS);
      SET_STMT_TYPE(T_SHOW_FUNCTION_STATUS);
      SET_STMT_TYPE(T_CREATE_USER);
      SET_STMT_TYPE(T_DROP_USER);
      SET_STMT_TYPE(T_RENAME_USER);
      SET_STMT_TYPE(T_SET_PASSWORD);
      SET_STMT_TYPE(T_GRANT);
      SET_STMT_TYPE(T_GRANT_ROLE);
      SET_STMT_TYPE(T_SYSTEM_GRANT);
      SET_STMT_TYPE(T_SHOW_CREATE_TRIGGER);
      SET_STMT_TYPE(T_REVOKE);
      SET_STMT_TYPE(T_SYSTEM_REVOKE);
      SET_STMT_TYPE(T_REVOKE_ROLE);
      SET_STMT_TYPE(T_SWITCHOVER_TO_STANDBY);
      SET_STMT_TYPE(T_SWITCHOVER_TO_PRIMARY);
      SET_STMT_TYPE(T_ACTIVATE_STANDBY);
      SET_STMT_TYPE(T_SHOW_CREATE_USER);
#undef SET_STMT_TYPE
      case T_ALTER_SYSTEM_KILL: {
        type = stmt::T_KILL;
      }
      break;
      // stored procedure
      case T_SP_CREATE:
      case T_SF_CREATE: {
        type = stmt::T_CREATE_ROUTINE;
      }
      break;
      case T_SP_ALTER:
      case T_SF_ALTER: {
        type = stmt::T_ALTER_ROUTINE;
      }
      break;
      case T_SP_DROP:
      case T_SF_DROP: {
        type = stmt::T_DROP_ROUTINE;
      }
      break;
      // package
      case T_PACKAGE_CREATE: {
        type = stmt::T_CREATE_PACKAGE;
      }
      break;
      case T_PACKAGE_CREATE_BODY: {
        type = stmt::T_CREATE_PACKAGE_BODY;
      }
      break;
      case T_PACKAGE_DROP: {
        type = stmt::T_DROP_PACKAGE;
      }
      break;
      case T_SP_ANONYMOUS_BLOCK: {
        type = stmt::T_ANONYMOUS_BLOCK;
      }
      break;
      case T_TG_CREATE: {
        type = stmt::T_CREATE_TRIGGER;
      }
      break;
      case T_TG_DROP: {
        type = stmt::T_DROP_TRIGGER;
      }
      break;
      case T_TG_ALTER: {
        type = stmt::T_ALTER_TRIGGER;
      } break;
      case T_LOAD_DATA: {
        type = stmt::T_LOAD_DATA;
      }
      break;
      case T_LOCK_TABLE: {
        type = stmt::T_LOCK_TABLE;
      }
      break;
      case T_ALTER_USER_DEFAULT_ROLE: {
        type = stmt::T_ALTER_USER_ROLE;
      }
      break;
      case T_SP_CALL_STMT: {
        type = stmt::T_CALL_PROCEDURE;
      }
      break;
      default: {
        type = stmt::T_NONE;
      }
      break;
    }

    return type;
}

//for recursively process columns item in resolve_const_expr
//just wrap columns process logic in resolve_const_expr


int ObResolverUtils::get_collation_type_of_names(const ObSQLSessionInfo *session_info,
                                                 const ObNameTypeClass type_class,
                                                 ObCollationType &cs_type)
{
  int ret = OB_SUCCESS;
  ObNameCaseMode case_mode = OB_NAME_CASE_INVALID;
  cs_type = CS_TYPE_INVALID;
  {
    if (OB_TABLE_NAME_CLASS == type_class) {
      if (OB_ISNULL(session_info)) {
        ret = OB_NOT_INIT;
      } else if (OB_FAIL(session_info->get_name_case_mode(case_mode))) {
      } else if (OB_ORIGIN_AND_SENSITIVE == case_mode) {
        cs_type = CS_TYPE_UTF8MB4_BIN;
      } else if (OB_ORIGIN_AND_INSENSITIVE == case_mode || OB_LOWERCASE_AND_INSENSITIVE == case_mode) {
        cs_type = CS_TYPE_UTF8MB4_GENERAL_CI;
      }
    } else if (OB_COLUMN_NAME_CLASS == type_class) {
      cs_type = CS_TYPE_UTF8MB4_GENERAL_CI;
    } else if (OB_USER_NAME_CLASS == type_class) {
      cs_type = CS_TYPE_UTF8MB4_BIN;
    }
  }
  return ret;
}

int ObResolverUtils::name_case_cmp(const ObSQLSessionInfo *session_info,
                                   const ObString &name,
                                   const ObString &name_other,
                                   const ObNameTypeClass type_class,
                                   bool &is_equal)
{

  ObCollationType cs_type = CS_TYPE_INVALID;
  int ret = OB_SUCCESS;
  if (OB_FAIL(get_collation_type_of_names(session_info, type_class, cs_type))) {
  } else if (0 == ObCharset::strcmp(cs_type, name, name_other)) {
    is_equal = true;
  } else {
    is_equal = false;
  }
  return ret;
}


namespace
{
std::optional<command::PartitionFamily> partition_family(ObPartitionFuncType type)
{
  using Family = command::PartitionFamily;
  switch (type) {
    case PARTITION_FUNC_TYPE_HASH: return Family::Hash;
    case PARTITION_FUNC_TYPE_KEY:
    case PARTITION_FUNC_TYPE_KEY_IMPLICIT: return Family::Key;
    case PARTITION_FUNC_TYPE_RANGE: return Family::Range;
    case PARTITION_FUNC_TYPE_LIST: return Family::List;
    case PARTITION_FUNC_TYPE_RANGE_COLUMNS: return Family::RangeColumns;
    case PARTITION_FUNC_TYPE_LIST_COLUMNS: return Family::ListColumns;
    default: return std::nullopt;
  }
}

command::PartitionColumnType partition_column_type(ObObjType type)
{
  using Column = command::PartitionColumnType;
  switch (ob_obj_type_class(type)) {
    case ObIntTC: return Column::Signed;
    case ObUIntTC: return Column::Unsigned;
    case ObYearTC: return Column::Year;
    case ObBitTC: return Column::Bit;
    case ObStringTC: return type == ObHexStringType ? Column::HexString : Column::String;
    case ObDateTimeTC: return type == ObTimestampType ? Column::Timestamp : Column::DateTime;
    case ObMySQLDateTimeTC: return Column::DateTime;
    case ObDateTC:
    case ObMySQLDateTC:
    case ObTimeTC: return Column::DateOrTime;
    case ObFloatTC:
    case ObDoubleTC: return Column::Approximate;
    case ObNumberTC: return type == ObUNumberType ? Column::UnsignedNumber : Column::Number;
    case ObDecimalIntTC: return Column::Decimal;
    case ObTextTC: return type == ObMediumTextType ? Column::MediumText : Column::Text;
    case ObJsonTC: return Column::Json;
    case ObCollectionSQLTC: return Column::Collection;
    default: return Column::Other;
  }
}

command::PartitionValueClass partition_value_class(ObObjTypeClass type)
{
  using Class = command::PartitionValueClass;
  switch (type) {
    case ObIntTC: return Class::Signed;
    case ObUIntTC: return Class::Unsigned;
    case ObFloatTC:
    case ObDoubleTC: return Class::Approximate;
    case ObNumberTC: return Class::Number;
    case ObDecimalIntTC: return Class::Decimal;
    case ObStringTC: return Class::String;
    case ObNullTC: return Class::Null;
    default: return Class::Other;
  }
}

int validate_partition_scalar(ObPartitionFuncType method, const ObRawExprResType *column,
    const ObString &column_name, const ObString &partition_name, const ObObjMeta &value, ObObj *constant)
{
  using Action = command::PartitionValueTypeAction;
  const auto family = partition_family(method);
  if (!family) {
    return OB_ERR_UNEXPECTED;
  }
  const auto type = value.get_type();
  const command::PartitionValueTypeFacts facts{
      column == nullptr ? command::PartitionColumnType::Missing : partition_column_type(column->get_type()),
      partition_value_class(value.get_type_class()),
      ob_is_datetime_or_mysql_datetime(type) || ob_is_date_or_mysql_date(type) || type == ObTimeType,
      column != nullptr && type == column->get_type(), constant != nullptr};
  switch (command::bind_partition_value_type(*family, facts)) {
    case Action::Accept:
      return OB_SUCCESS;
    case Action::CastUnsigned: {
      if (column == nullptr || constant == nullptr) {
        return OB_ERR_UNEXPECTED;
      }
      ObCastCtx ctx;
      const int ret = ObObjCaster::to_type(column->get_type(), ctx, *constant, *constant);
      return ret == OB_DATA_OUT_OF_RANGE ? OB_ERR_WRONG_TYPE_COLUMN_VALUE_ERROR : ret;
    }
    case Action::IntegerRequired:
      LOG_USER_ERROR(OB_ERR_VALUES_IS_NOT_INT_TYPE_ERROR, partition_name.length(), partition_name.ptr());
      return OB_ERR_VALUES_IS_NOT_INT_TYPE_ERROR;
    case Action::UnsupportedKey:
      LOG_USER_ERROR(OB_ERR_FIELD_TYPE_NOT_ALLOWED_AS_PARTITION_FIELD, column_name.length(), column_name.ptr());
      return OB_ERR_FIELD_TYPE_NOT_ALLOWED_AS_PARTITION_FIELD;
    case Action::WrongValue:
      return OB_ERR_WRONG_TYPE_COLUMN_VALUE_ERROR;
    case Action::Unexpected:
      return OB_ERR_UNEXPECTED;
  }
  return OB_ERR_UNEXPECTED;
}
} // namespace

bool ObResolverUtils::is_partition_range_column_type(const ObObjType type)
{
  return command::partition_type_requires_range_columns(partition_column_type(type));
}

bool ObResolverUtils::is_expr_can_be_used_in_table_function(const ObRawExpr &expr)
{
  bool bret = false;
  if (expr.get_result_type().is_ext()) {
    // for UDF
    bret = true;
  } else if (T_FUN_SYS_GENERATOR == expr.get_expr_type()) {
    // for generator(N) stream function
    bret = true;
  }
  return bret;
}

int ObResolverUtils::check_partition_range_value_result_type(ObPartitionFuncType part_func_type,
    const ObRawExprResType &column_type, const ObString &column_name, ObObj &part_value)
{
  return validate_partition_scalar(part_func_type, &column_type, column_name, ObString(),
      part_value.get_meta(), &part_value);
}

namespace command
{
struct PartitionKeyValidator
{
  ObRawExpr &expression;
  ObSQLSessionInfo &session;
  const ObTableSchema &table;
  ObPartitionFuncType method;

  ObRawExpr *target(PartitionKeyTarget target) const
  {
    return target.argument ? expression.get_param_expr(target.slot) : &expression;
  }
};

PartitionKeyShape read_partition_key_shape(const PartitionKeyValidator &validator) noexcept
{
  const auto type = validator.expression.get_expr_type();
  auto wrapper = PartitionKeyWrapper::Other;
  if (type == T_FUN_SYS_PART_HASH) {
    wrapper = PartitionKeyWrapper::Hash;
  } else if (type == T_FUN_SYS_PART_KEY) {
    wrapper = PartitionKeyWrapper::Key;
  }
  return {wrapper, validator.expression.get_param_count()};
}

PartitionKeyColumnFacts read_partition_key_column(const PartitionKeyValidator &validator,
    PartitionKeyTarget target) noexcept
{
  const auto *expression = validator.target(target);
  if (expression == nullptr) {
    return {PartitionKeyColumnKind::Missing, PartitionColumnType::Missing, false};
  }
  if (!expression->is_column_ref_expr()) {
    return {PartitionKeyColumnKind::Expression, PartitionColumnType::Missing, false};
  }
  const auto &column = static_cast<const ObColumnRefRawExpr &>(*expression);
  const auto *schema = validator.table.get_column_schema(column.get_column_id());
  return schema == nullptr
      ? PartitionKeyColumnFacts{PartitionKeyColumnKind::Missing, PartitionColumnType::Missing, false}
      : PartitionKeyColumnFacts{PartitionKeyColumnKind::Column,
            partition_column_type(column.get_data_type()), schema->is_string_lob()};
}

int32_t check_partition_key_functions(PartitionKeyValidator &validator, PartitionKeyTarget target) noexcept
{
  return validate_partition_functions(*validator.target(target));
}

int32_t formalize_partition_key_target(PartitionKeyValidator &validator, PartitionKeyTarget target) noexcept
{
  return validator.target(target)->formalize(&validator.session);
}

int32_t check_partition_key_operands(PartitionKeyValidator &validator, PartitionKeyTarget target) noexcept
{
  return validate_partition_operands(*validator.target(target), validator.method);
}

static int report_partition_key_validation(const PartitionKeyValidator &validator,
    const PartitionKeyValidationResult &result)
{
  if (result.code != OB_SUCCESS) {
    return result.code;
  }
  switch (result.status) {
    case PartitionKeyValidationStatus::Valid:
      return OB_SUCCESS;
    case PartitionKeyValidationStatus::InvalidShape:
      return OB_ERR_UNEXPECTED;
    case PartitionKeyValidationStatus::UnsupportedExpression:
      return OB_ERR_FIELD_TYPE_NOT_ALLOWED_AS_PARTITION_FIELD;
    case PartitionKeyValidationStatus::UnsupportedColumn: {
      const auto &column = static_cast<const ObColumnRefRawExpr &>(*validator.target(result.target));
      const auto &name = column.get_column_name();
      LOG_USER_ERROR(OB_ERR_FIELD_TYPE_NOT_ALLOWED_AS_PARTITION_FIELD, name.length(), name.ptr());
      return OB_ERR_FIELD_TYPE_NOT_ALLOWED_AS_PARTITION_FIELD;
    }
  }
  return OB_ERR_UNEXPECTED;
}

static int check_partition_key(ObRawExpr &expression, ObSQLSessionInfo &session,
    ObPartitionFuncType method, const ObTableSchema &table, PartitionKeyValidationStage stage)
{
  PartitionKeyValidator validator{expression, session, table, method};
  const auto family = partition_family(method).value_or(PartitionFamily::Other);
  return report_partition_key_validation(validator, validate_partition_key(validator, family, stage));
}

struct PartitionScalarBinder
{
  ObSQLSessionInfo &session;
  const ObIArray<ObQualifiedName> &references;
  const ObRawExpr &key;
  const ObString &partition_name;
  ObPartitionFuncType method;
  ObRawExpr *&expression;
  ObArray<std::pair<ObRawExpr *, ObRawExpr *>> replacements{};
};

PartitionScalarReferenceFacts read_partition_scalar_reference(const PartitionScalarBinder &binder, size_t slot) noexcept
{
  const auto &name = binder.references.at(slot);
  return {name.is_sys_func(), !name.tbl_name_.empty(), !name.col_name_.empty(), !name.access_idents_.empty()};
}

static int replace_partition_system_function(ObRawExpr *&expression, const ObQualifiedName &name,
    ObIArray<std::pair<ObRawExpr *, ObRawExpr *>> &replacements)
{
  int ret = OB_SUCCESS;
  const auto &access = name.access_idents_.at(0);
  auto *function = access.sys_func_expr_;
  for (int64_t i = 0; OB_SUCC(ret) && i < replacements.count(); ++i) {
    const auto &replacement = replacements.at(i);
    OZ(ObRawExprUtils::replace_ref_column(function, replacement.first, replacement.second));
  }
  OZ(access.check_param_num());
  OZ(ObRawExprUtils::replace_ref_column(expression, name.ref_expr_, function));
  OZ(replacements.push_back({name.ref_expr_, function}));
  return ret;
}

int32_t replace_partition_scalar_function(PartitionScalarBinder &binder, size_t slot) noexcept
{
  return replace_partition_system_function(binder.expression, binder.references.at(slot), binder.replacements);
}

int32_t formalize_partition_scalar(PartitionScalarBinder &binder) noexcept
{
  return binder.expression == nullptr ? OB_ERR_UNEXPECTED : binder.expression->formalize(&binder.session);
}

int32_t validate_partition_scalar_functions(PartitionScalarBinder &binder) noexcept
{
  return validate_partition_functions(*binder.expression);
}

int32_t validate_partition_scalar_type(PartitionScalarBinder &binder) noexcept
{
  const auto *column = binder.key.is_column_ref_expr()
      ? static_cast<const ObColumnRefRawExpr *>(&binder.key) : nullptr;
  auto *constant = binder.expression->is_const_raw_expr()
      ? &static_cast<ObConstRawExpr *>(binder.expression)->get_value() : nullptr;
  return validate_partition_scalar(binder.method, column == nullptr ? nullptr : &column->get_result_type(),
      column == nullptr ? ObString() : column->get_column_name(), binder.partition_name,
      static_cast<const ObObjMeta &>(binder.expression->get_result_type()), constant);
}

static int partition_scalar_error(const PartitionScalarResult &result, const ObIArray<ObQualifiedName> &references)
{
  if (result.code != OB_SUCCESS) {
    return result.code;
  }
  const ObString scope_name("partition function");
  switch (result.status) {
    case PartitionScalarStatus::Bound:
      return OB_SUCCESS;
    case PartitionScalarStatus::Subquery:
      return OB_ERR_PARTITION_FUNCTION_IS_NOT_ALLOWED;
    case PartitionScalarStatus::UnknownTable: {
      const int ret = OB_ERR_UNKNOWN_TABLE;
      const auto &name = references.at(result.reference);
      const auto &scope = name.database_name_.empty() ? scope_name : name.database_name_;
      LOG_USER_ERROR(OB_ERR_UNKNOWN_TABLE, name.tbl_name_.length(), name.tbl_name_.ptr(), scope.length(), scope.ptr());
      LOG_WARN("unknown table in partition function", K(name));
      return ret;
    }
    case PartitionScalarStatus::UnknownColumn: {
      const auto &name = references.at(result.reference);
      LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR,
                     name.col_name_.length(), name.col_name_.ptr(), scope_name.length(), scope_name.ptr());
      return OB_ERR_BAD_FIELD_ERROR;
    }
    case PartitionScalarStatus::UnknownFunction: {
      const auto &names = references.at(result.reference).access_idents_;
      const auto &function = names.at(names.count() - 1).access_name_;
      LOG_USER_ERROR(OB_ERR_FUNCTION_UNKNOWN, "FUNCTION", function.length(), function.ptr());
      return OB_ERR_FUNCTION_UNKNOWN;
    }
    case PartitionScalarStatus::Udf:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "udf");
      return OB_NOT_SUPPORTED;
    case PartitionScalarStatus::Fulltext:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "fulltext search func");
      return OB_NOT_SUPPORTED;
    case PartitionScalarStatus::Unexpected:
      return OB_ERR_UNEXPECTED;
  }
  return OB_ERR_UNEXPECTED;
}
} // namespace command

namespace command
{
struct PartitionKeyReferenceBinder
{
  ObSQLSessionInfo &session;
  const ObIArray<ObQualifiedName> &references;
  const ObTableSchema &table;
  ObPartitionFuncType method;
  ObRawExpr *&expression;
  ObIArray<ObString> &keys;
  const int64_t key_start;
  ObArray<ObColumnRefRawExpr *> bound_columns{};
  ObArray<std::pair<ObRawExpr *, ObRawExpr *>> functions{};
  const ObColumnSchemaV2 *column = nullptr;
};

PartitionKeyReferenceFacts read_partition_key_reference(const PartitionKeyReferenceBinder &binder, size_t slot) noexcept
{
  const auto &name = binder.references.at(slot);
  return {name.is_sys_func(), name.is_pl_udf() || name.is_pl_var(),
      !name.database_name_.empty() || !name.tbl_name_.empty(),
      name.ref_expr_ != nullptr && name.ref_expr_->is_column_ref_expr()};
}

int32_t replace_partition_key_function(PartitionKeyReferenceBinder &binder, size_t slot) noexcept
{
  return replace_partition_system_function(binder.expression, binder.references.at(slot), binder.functions);
}

bool partition_key_column_matches(const PartitionKeyReferenceBinder &binder, size_t reference, size_t bound) noexcept
{
  return ObCharset::case_insensitive_equal(
      binder.keys.at(binder.key_start + static_cast<int64_t>(bound)), binder.references.at(reference).col_name_);
}

bool lookup_partition_key_column(PartitionKeyReferenceBinder &binder, size_t slot) noexcept
{
  binder.column = binder.table.get_column_schema(binder.references.at(slot).col_name_);
  return binder.column != nullptr && !binder.column->is_hidden();
}

int32_t write_partition_key_column(PartitionKeyReferenceBinder &binder, size_t slot) noexcept
{
  int ret = OB_SUCCESS;
  const auto &name = binder.references.at(slot);
  OZ(binder.keys.push_back(name.col_name_));
  OZ(ObRawExprUtils::init_column_expr(*binder.column, &binder.session, *name.ref_expr_));
  OZ(binder.bound_columns.push_back(name.ref_expr_));
  return ret;
}

int32_t reuse_partition_key_column(PartitionKeyReferenceBinder &binder, size_t reference, size_t bound) noexcept
{
  auto *column = binder.bound_columns.at(bound);
  return ObRawExprUtils::replace_ref_column(binder.expression, binder.references.at(reference).ref_expr_, column);
}

int32_t validate_bound_partition_key(PartitionKeyReferenceBinder &binder) noexcept
{
  return binder.expression == nullptr ? OB_ERR_UNEXPECTED
      : check_partition_key(*binder.expression, binder.session, binder.method, binder.table,
            PartitionKeyValidationStage::Create);
}

int32_t formalize_bound_partition_key(PartitionKeyReferenceBinder &binder) noexcept
{
  return binder.expression == nullptr ? OB_ERR_UNEXPECTED : binder.expression->formalize(&binder.session);
}

static PartitionKeyBindingMode partition_key_binding_mode(ObPartitionFuncType method)
{
  if (method == PARTITION_FUNC_TYPE_KEY) {
    return PartitionKeyBindingMode::Key;
  }
  return is_hash_part(method) || is_range_part(method) || is_list_part(method)
      ? PartitionKeyBindingMode::Expression : PartitionKeyBindingMode::Other;
}

static int partition_key_binding_error(const PartitionKeyBindingResult &result,
    const ObIArray<ObQualifiedName> &references)
{
  if (result.code != OB_SUCCESS) {
    return result.code;
  }
  switch (result.status) {
    case PartitionKeyBindingStatus::Bound:
      return OB_SUCCESS;
    case PartitionKeyBindingStatus::Subquery:
      return OB_ERR_PARTITION_FUNCTION_IS_NOT_ALLOWED;
    case PartitionKeyBindingStatus::Constant:
      return OB_ERR_WRONG_EXPR_IN_PARTITION_FUNC_ERROR;
    case PartitionKeyBindingStatus::Udf:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "udf");
      return OB_NOT_SUPPORTED;
    case PartitionKeyBindingStatus::Fulltext:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "fulltext search func");
      return OB_NOT_SUPPORTED;
    case PartitionKeyBindingStatus::PlReference:
      return OB_NOT_SUPPORTED;
    case PartitionKeyBindingStatus::QualifiedColumn:
    case PartitionKeyBindingStatus::MissingColumn: {
      const auto &name = references.at(result.reference);
      const ObString column = result.status == PartitionKeyBindingStatus::QualifiedColumn
          ? concat_qualified_name(name.database_name_, name.tbl_name_, name.col_name_) : name.col_name_;
      const ObString scope("partition function");
      LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, column.length(), column.ptr(), scope.length(), scope.ptr());
      return OB_ERR_BAD_FIELD_ERROR;
    }
    case PartitionKeyBindingStatus::DuplicateColumn: {
      const auto &column = references.at(result.reference).col_name_;
      LOG_USER_ERROR(OB_ERR_SAME_NAME_PARTITION_FIELD, column.length(), column.ptr());
      return OB_ERR_SAME_NAME_PARTITION_FIELD;
    }
    case PartitionKeyBindingStatus::Unexpected:
      return OB_ERR_UNEXPECTED;
  }
  return OB_ERR_UNEXPECTED;
}
} // namespace command

int ObResolverUtils::validate_rebound_partition_key(ObRawExpr &expression, ObSQLSessionInfo &session,
    ObPartitionFuncType method, const ObTableSchema &table)
{
  return command::check_partition_key(expression, session, method, table, command::PartitionKeyValidationStage::Rebound);
}

int ObResolverUtils::generate_subschema_id(ObSQLSessionInfo &session_info,
                                           const common::ObIArray<common::ObString> &extended_type_info,
                                           uint16_t &subschema_id)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(session_info.get_cur_exec_ctx())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (extended_type_info.count() != 1) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(session_info.get_cur_exec_ctx()->get_subschema_id_by_type_string(extended_type_info.at(0), subschema_id))) {
  }
  return ret;
}
namespace command
{
struct GeneratedReferenceBinder
{
  ObSQLSessionInfo &session;
  ObTableSchema &table;
  ObIArray<ObColumnSchemaV2 *> &resolved_columns;
  const ObIArray<ObQualifiedName> &references;
  ObColumnSchemaV2 &generated_column;
  ObColumnSchemaV2 *source_column = nullptr;
};

GeneratedReferenceFacts read_generated_reference(const GeneratedReferenceBinder &binder, size_t slot) noexcept
{
  const auto &reference = binder.references.at(slot);
  return {reference.is_sys_func(), !reference.database_name_.empty() || !reference.tbl_name_.empty()};
}

GeneratedDependencyFacts lookup_generated_dependency(GeneratedReferenceBinder &binder, size_t slot,
    GeneratedReferenceLookup source) noexcept
{
  const auto &name = binder.references.at(slot).col_name_;
  binder.source_column = source == GeneratedReferenceLookup::Table ? binder.table.get_column_schema(name)
      : ObResolverUtils::get_column_schema_from_array(binder.resolved_columns, name);
  const auto *column = binder.source_column;
  return column == nullptr ? GeneratedDependencyFacts{}
      : GeneratedDependencyFacts{true, column->is_hidden(), column->is_generated_column(),
            column->is_autoincrement(), column->get_udt_set_id() > 0};
}

int32_t write_generated_dependency(GeneratedReferenceBinder &binder, size_t slot) noexcept
{
  int ret = OB_SUCCESS;
  const auto &reference = binder.references.at(slot);
  OZ(ObRawExprUtils::init_column_expr(*binder.source_column, &binder.session, *reference.ref_expr_));
  OZ(binder.generated_column.add_cascaded_column_id(binder.source_column->get_column_id()));
  return ret;
}

int32_t add_generated_dependency_group(GeneratedReferenceBinder &binder) noexcept
{
  int ret = OB_SUCCESS;
  ObSEArray<ObColumnSchemaV2 *, 1> hidden_columns;
  const auto &column = *binder.source_column;
  OZ(binder.table.get_column_schema_in_same_col_group(column.get_column_id(), column.get_udt_set_id(), hidden_columns));
  for (int64_t i = 0; OB_SUCC(ret) && i < hidden_columns.count(); ++i) {
    OZ(binder.generated_column.add_cascaded_column_id(hidden_columns.at(i)->get_column_id()));
  }
  return ret;
}

void mark_generated_dependency_source(GeneratedReferenceBinder &binder) noexcept
{
  binder.source_column->add_column_flag(GENERATED_DEPS_CASCADE_FLAG);
}

static int report_generated_reference(const GeneratedReferenceResult &result,
    const ObIArray<ObQualifiedName> &references)
{
  if (result.code != OB_SUCCESS) {
    return result.code;
  }
  switch (result.status) {
    case GeneratedReferenceStatus::Bound:
      return OB_SUCCESS;
    case GeneratedReferenceStatus::InvalidReference: {
      const int ret = OB_ERR_UNEXPECTED;
      const auto &reference = references.at(result.reference);
      LOG_WARN("generated column expr has invalid qualified name", K(reference));
      return ret;
    }
    case GeneratedReferenceStatus::QualifiedColumn:
    case GeneratedReferenceStatus::MissingColumn: {
      const auto &reference = references.at(result.reference);
      const ObString name = result.status == GeneratedReferenceStatus::QualifiedColumn
          ? concat_qualified_name(reference.database_name_, reference.tbl_name_, reference.col_name_)
          : reference.col_name_;
      const ObString scope("generated column function");
      LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, name.length(), name.ptr(), scope.length(), scope.ptr());
      return OB_ERR_BAD_FIELD_ERROR;
    }
    case GeneratedReferenceStatus::GeneratedDependency:
      LOG_USER_ERROR(OB_ERR_UNSUPPORTED_ACTION_ON_GENERATED_COLUMN,
                     "Defining a generated column on generated column(s)");
      return OB_ERR_UNSUPPORTED_ACTION_ON_GENERATED_COLUMN;
    case GeneratedReferenceStatus::AutoIncrementDependency:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "generated column refer to auto-increment column");
      return OB_NOT_SUPPORTED;
  }
  return OB_ERR_UNEXPECTED;
}
struct GeneratedExpressionFinalizer
{
  ObSQLSessionInfo &session;
  ObRawExprFactory &factory;
  ObSchemaChecker *schema_checker;
  ObTableSchema &table;
  ObColumnSchemaV2 &column;
  ObRawExpr *&source;
  ObRawExprResType cast_target{};
  ObRawExpr *validation = nullptr;
};

int32_t formalize_generated_source(GeneratedExpressionFinalizer &finalizer) noexcept
{
  return finalizer.source->formalize(&finalizer.session);
}

int32_t resolve_generated_collection_target(GeneratedExpressionFinalizer &finalizer) noexcept
{
  int ret = OB_SUCCESS;
  uint16_t subschema_id = 0;
  OZ(ObResolverUtils::generate_subschema_id(finalizer.session,
      finalizer.column.get_extended_type_info(), subschema_id));
  OX(finalizer.cast_target.set_subschema_id(subschema_id));
  return ret;
}

int32_t erase_generated_operand_casts(GeneratedExpressionFinalizer &finalizer) noexcept
{
  return ObRawExprUtils::erase_operand_implicit_cast(finalizer.source, finalizer.source);
}

int32_t prepare_generated_validation_expression(GeneratedExpressionFinalizer &finalizer,
    bool use_declared_cast) noexcept
{
  if (use_declared_cast) {
    return ObRawExprUtils::try_add_cast_expr_above(&finalizer.factory, &finalizer.session,
        *finalizer.source, finalizer.cast_target, finalizer.validation);
  }
  finalizer.validation = finalizer.source;
  return OB_SUCCESS;
}

int32_t formalize_generated_validation_expression(GeneratedExpressionFinalizer &finalizer) noexcept
{
  return finalizer.validation->formalize(&finalizer.session, true);
}

GeneratedPurityResult check_generated_function_purity(GeneratedExpressionFinalizer &finalizer) noexcept
{
  const int ret = ObRawExprUtils::check_is_valid_generated_col(finalizer.validation);
  if (ret == OB_ERR_ONLY_PURE_FUNC_CANBE_VIRTUAL_COLUMN_EXPRESSION) {
    return {OB_SUCCESS, false};
  }
  return {ret, ret == OB_SUCCESS};
}

int32_t extract_generated_local_variables(GeneratedExpressionFinalizer &finalizer) noexcept
{
  return finalizer.validation == nullptr ? OB_ERR_UNEXPECTED
      : ObRawExprUtils::extract_local_vars_for_gencol(finalizer.validation, &finalizer.session, finalizer.column);
}

int32_t serialize_generated_source(GeneratedExpressionFinalizer &finalizer) noexcept
{
  return DdlSchemaUtils::print_expr_to_default_value(*finalizer.source, finalizer.column,
      finalizer.schema_checker, finalizer.session.get_timezone_info());
}

int32_t validate_serialized_generated_source(GeneratedExpressionFinalizer &finalizer) noexcept
{
  return ObRawExprUtils::check_generated_column_expr_str(
      finalizer.column.get_cur_default_value().get_string(), finalizer.session, finalizer.table);
}

static GeneratedPurity generated_purity(ObResolverUtils::PureFunctionCheckStatus status)
{
  switch (status) {
    case ObResolverUtils::CHECK_FOR_GENERATED_COLUMN: return GeneratedPurity::GeneratedColumn;
    case ObResolverUtils::CHECK_FOR_FUNCTION_INDEX: return GeneratedPurity::FunctionalIndex;
    default: return GeneratedPurity::Unchecked;
  }
}

static int report_generated_finalization(const GeneratedFinalizationResult &result)
{
  switch (result.status) {
    case GeneratedFinalizationStatus::Finished: return result.code;
    case GeneratedFinalizationStatus::DisallowedGeneratedFunction:
      return OB_ERR_ONLY_PURE_FUNC_CANBE_VIRTUAL_COLUMN_EXPRESSION;
    case GeneratedFinalizationStatus::DisallowedIndexedFunction: return OB_ERR_ONLY_PURE_FUNC_CANBE_INDEXED;
  }
  return OB_ERR_UNEXPECTED;
}
} // namespace command

// Parse the list expression by first looking for dependent columns in column_schema of table_schema, if not found, then look in resolved_cols


int ObResolverUtils::resolve_generated_column_expr(ObResolverParams &params,
                                                   const ObString &expr_str,
                                                   ObTableSchema &tbl_schema,
                                                   ObColumnSchemaV2 &generated_column,
                                                   ObRawExpr *&expr,
                                                   const PureFunctionCheckStatus check_status)
{
  ObArray<ObColumnSchemaV2 *> columns;
  return resolve_generated_column_expr(params, expr_str, tbl_schema, columns, generated_column, expr, check_status);
}

int ObResolverUtils::resolve_generated_column_expr(ObResolverParams &params,
                                                   const ObString &expr_str,
                                                   ObTableSchema &tbl_schema,
                                                   ObIArray<ObColumnSchemaV2 *> &resolved_cols,
                                                   ObColumnSchemaV2 &generated_column,
                                                   ObRawExpr *&expr,
                                                   const PureFunctionCheckStatus check_status,
                                                   bool coltype_not_defined)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObQualifiedName, 2> columns;
  ObSQLSessionInfo *session_info = params.session_info_;
  ObRawExprFactory *expr_factory = params.expr_factory_;
  if (OB_ISNULL(expr_factory) || OB_ISNULL(session_info)) {
    ret = OB_NOT_INIT;
    LOG_WARN("resolve status is invalid", K_(params.expr_factory), K(session_info));
  } else if (OB_FAIL(build_schema_column_expr(*expr_factory, *session_info, expr_str,
                                             SchemaColumnUse::Generated, expr, columns))) {
  }
  if (OB_SUCC(ret)) {
    ret = ObRawExprUtils::check_deterministic(expr, check_status);
  }
  if (OB_SUCC(ret)) {
    command::GeneratedReferenceBinder binder{*session_info, tbl_schema, resolved_cols, columns, generated_column};
    ret = command::report_generated_reference(command::bind_generated_references(binder, columns.count()), columns);
  }

  if (OB_SUCC(ret)) {
    command::GeneratedExpressionFinalizer finalizer{
        *session_info, *expr_factory, params.schema_checker_, tbl_schema, generated_column, expr};
    finalizer.cast_target.set_meta(generated_column.get_meta_type());
    finalizer.cast_target.set_accuracy(generated_column.get_accuracy());
    finalizer.cast_target.set_collation_level(CS_LEVEL_IMPLICIT);
    const command::GeneratedFinalizationFacts facts{generated_column.is_generated_column(),
        ob_is_collection_sql_type(finalizer.cast_target.get_type()), coltype_not_defined,
        command::generated_purity(check_status)};
    ret = command::report_generated_finalization(command::finish_generated_expression(finalizer, facts));
  }
  return ret;
}

ObColumnSchemaV2* ObResolverUtils::get_column_schema_from_array(
                                     ObIArray<ObColumnSchemaV2 *> &resolved_cols,
                                     const ObString &column_name)
{
  for (int64_t i = 0; i < resolved_cols.count(); ++i) {
    if (OB_ISNULL(resolved_cols.at(i))) {
      LOG_WARN_RET(OB_ERR_UNEXPECTED, "resolved_cols has null pointer", K(i), K(resolved_cols));
      return NULL;
    } else if (0 == resolved_cols.at(i)->get_column_name_str().case_compare(column_name)) {
      return resolved_cols.at(i);
    }
  }
  return NULL;
}


namespace command
{
struct StoredDefaultExpressionBinder
{
  const ObIArray<ObQualifiedName> &references;
  ObRawExpr &expression;
  ObSQLSessionInfo &session;
};

int64_t first_stored_default_access_count(const StoredDefaultExpressionBinder &binder) noexcept
{
  return binder.references.empty() ? -1 : binder.references.at(0).access_idents_.count();
}

bool stored_default_access_is_routine(const StoredDefaultExpressionBinder &binder, size_t slot) noexcept
{
  return binder.references.at(0).access_idents_.at(slot).is_pl_udf();
}

int32_t formalize_stored_default(StoredDefaultExpressionBinder &binder) noexcept
{
  return binder.expression.formalize(&binder.session);
}

static int report_stored_default_binding(
    const StoredDefaultExpressionBinder &binder, const ObColumnSchemaV2 &column,
    const StoredDefaultResult &result)
{
  switch (result.status) {
    case StoredDefaultStatus::Formalized:
      LOG_DEBUG("formalized stored default expression", "is_const_expr", binder.expression.is_const_raw_expr(),
                K(binder.expression));
      return OB_SUCCESS;
    case StoredDefaultStatus::EngineError:
      return result.code;
    case StoredDefaultStatus::UnknownRoutine: {
      const auto &name = binder.references.at(0).access_idents_.at(result.slot).access_name_;
      LOG_USER_ERROR(OB_ERR_FUNCTION_UNKNOWN, "FUNCTION", name.length(), name.ptr());
      return OB_ERR_FUNCTION_UNKNOWN;
    }
    case StoredDefaultStatus::ColumnReference: {
      const auto &reference = binder.references.at(0);
      const auto name = concat_qualified_name(reference.database_name_, reference.tbl_name_, reference.col_name_);
      const auto scope = column.get_column_name_str();
      LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, name.length(), name.ptr(), scope.length(), scope.ptr());
      return OB_ERR_BAD_FIELD_ERROR;
    }
  }
  return OB_ERR_UNEXPECTED;
}
} // namespace command

int ObResolverUtils::resolve_default_expr_v2_column_expr(ObResolverParams &params,
    const ObString &expr_str, ObColumnSchemaV2 &column, ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  ObArray<ObQualifiedName> columns;
  if (OB_ISNULL(params.expr_factory_) || OB_ISNULL(params.session_info_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(build_schema_column_expr(*params.expr_factory_, *params.session_info_, expr_str,
                                             SchemaColumnUse::Default, expr, columns))) {
  } else {
    command::StoredDefaultExpressionBinder binder{columns, *expr, *params.session_info_};
    ret = command::report_stored_default_binding(binder, column, command::bind_stored_default_expression(binder));
  }
  return ret;
}


int ObResolverUtils::check_comment_length(
    ObSQLSessionInfo *session_info,
    char *str,
    int64_t *str_len,
    const int64_t max_len)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(session_info) || (NULL == str  && *str_len != 0)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    size_t tmp_len = ObCharset::charpos(CS_TYPE_UTF8MB4_GENERAL_CI, str, *str_len, max_len);
    if (tmp_len < 0) {
      ret = OB_ERR_UNEXPECTED;
    } else if (tmp_len < *str_len) {
      if (!is_strict_mode(session_info->get_sql_mode())) {
        ret = OB_SUCCESS;
        *str_len = tmp_len;
        LOG_USER_WARN(OB_ERR_TOO_LONG_FIELD_COMMENT, max_len);
      } else {
        ret = OB_ERR_TOO_LONG_FIELD_COMMENT;
        LOG_USER_ERROR(OB_ERR_TOO_LONG_FIELD_COMMENT, max_len);
      }
    }
  }
  return ret;
}

int ObResolverUtils::check_user_variable_length(char *str, int64_t str_len)
{
  int ret = OB_SUCCESS;
  char *name = str;
  char *end = str + str_len;
  int name_length = 0;
  bool last_char_is_space = true;
  if ((NULL == str  && str_len != 0)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const ObCharsetInfo *cs = ObCharset::get_charset(CS_TYPE_UTF8MB4_GENERAL_CI);
    while (name < end) {
      last_char_is_space = ObCharset::is_space(CS_TYPE_UTF8MB4_GENERAL_CI, *str);
      if (use_mb(cs)) {
        uint64_t char_len = ob_ismbchar(cs, str, str+cs->mbmaxlen);
        if (char_len) {
          name += char_len;
          name_length++;
        } else {
          name++;
          name_length++;
        }
      }
    }
  }
  if (OB_SUCC(ret)) {
    if (last_char_is_space || (name_length > MAX_NAME_CHAR_LEN)) {
      ret = OB_ERR_ILLEGAL_USER_VAR;
      LOG_USER_ERROR(OB_ERR_ILLEGAL_USER_VAR, name_length, str);
    }
  }
  return ret;
}

namespace command
{
struct CheckExpressionBinder
{
  ObResolverParams &params;
  const ObTableSchema &table;
  ObConstraint &constraint;
  ObRawExpr *&expr;
  const ObColumnSchemaV2 *declared_column;
  ObIArray<ObQualifiedName> *output_references;
  ObArray<ObQualifiedName> references;
  ObArray<std::pair<ObRawExpr *, ObRawExpr *>> resolved_functions;
  ObRawExpr *current_function = nullptr;
  const ObColumnSchemaV2 *selected_column = nullptr;
};

CheckExpressionReference read_check_reference(const CheckExpressionBinder &binder, size_t slot) noexcept
{
  const auto &reference = binder.references.at(slot);
  return {reference.is_sys_func(), !reference.database_name_.empty() || !reference.tbl_name_.empty(),
      binder.declared_column != nullptr && 0 == reference.col_name_.compare(binder.declared_column->get_column_name_str())};
}

CheckFunctionPurity check_function_purity(CheckExpressionBinder &binder, size_t slot) noexcept
{
  auto *function = binder.references.at(slot).access_idents_.at(0).sys_func_expr_;
  binder.current_function = function;
  bool impure = false;
  const int ret = function == nullptr ? OB_ERR_UNEXPECTED : function->is_non_pure_sys_func_expr(impure);
  return {ret, impure};
}

int32_t link_check_function_argument(CheckExpressionBinder &binder, size_t previous) noexcept
{
  const auto &resolved = binder.resolved_functions.at(previous);
  return ObRawExprUtils::replace_ref_column(binder.current_function, resolved.first, resolved.second);
}

int32_t bind_check_function(CheckExpressionBinder &binder, size_t slot) noexcept
{
  auto &reference = binder.references.at(slot);
  int ret = reference.access_idents_.at(0).check_param_num();
  OZ(ObRawExprUtils::replace_ref_column(binder.expr, reference.ref_expr_, binder.current_function));
  OZ(binder.resolved_functions.push_back({reference.ref_expr_, binder.current_function}));
  return ret;
}

CheckExpressionColumn select_check_column(CheckExpressionBinder &binder, size_t slot) noexcept
{
  const auto *column = binder.declared_column == nullptr
      ? binder.table.get_column_schema(binder.references.at(slot).col_name_) : binder.declared_column;
  binder.selected_column = column;
  return column == nullptr ? CheckExpressionColumn{}
      : CheckExpressionColumn{true, column->get_column_id(), column->is_hidden(), column->is_autoincrement()};
}

int32_t bind_selected_check_column(CheckExpressionBinder &binder, size_t slot) noexcept
{
  return ObRawExprUtils::init_column_expr(*binder.selected_column, binder.params.session_info_,
      *binder.references.at(slot).ref_expr_);
}

int32_t publish_check_column_ids(CheckExpressionBinder &binder, rust::Slice<const uint64_t> ids) noexcept
{
  int ret = OB_SUCCESS;
  ObSEArray<uint64_t, SEARRAY_INIT_NUM> columns;
  for (size_t i = 0; OB_SUCC(ret) && i < ids.size(); ++i) {
    OZ(columns.push_back(ids[i]));
  }
  OZ(binder.constraint.assign_column_ids(columns));
  return ret;
}

CheckExpressionType formalize_check_expression(CheckExpressionBinder &binder) noexcept
{
  const int ret = binder.expr->formalize(binder.params.session_info_);
  if (OB_SUCCESS != ret) {
    return {ret, false, false, false, false};
  }
  const auto type = binder.expr->get_expr_type();
  return {ret, type == T_INT || type == T_TINYINT, IS_BOOL_OP(type), binder.expr->is_sys_func_expr(),
      binder.expr->get_result_type().get_type() == ObTinyIntType};
}

int32_t store_check_expression(CheckExpressionBinder &binder) noexcept
{
  int ret = OB_SUCCESS;
  HEAP_VAR(char[OB_MAX_DEFAULT_VALUE_LENGTH], buffer) {
    MEMSET(buffer, 0, sizeof(buffer));
    int64_t pos = 0;
    ObRawExprPrinter printer(buffer, OB_MAX_DEFAULT_VALUE_LENGTH, &pos,
        binder.params.schema_checker_->get_schema_guard(), binder.params.session_info_->get_timezone_info());
    OZ(printer.do_print(binder.expr, T_NONE_SCOPE, true));
    OZ(binder.constraint.set_check_expr(ObString(static_cast<int32_t>(pos), buffer)));
  }
  return ret;
}

int32_t publish_check_references(CheckExpressionBinder &binder) noexcept
{
  return binder.output_references == nullptr ? OB_SUCCESS : append(*binder.output_references, binder.references);
}

int32_t report_check_expression_error(const CheckExpressionBinder &binder, CheckExpressionDiagnostic diagnostic,
    size_t slot) noexcept
{
  const auto &constraint = binder.constraint.get_constraint_name_str();
  switch (diagnostic) {
    case CheckExpressionDiagnostic::ImpureFunction:
      return OB_ERR_CHECK_CONSTRAINT_NAMED_FUNCTION_IS_NOT_ALLOWED;
    case CheckExpressionDiagnostic::QualifiedColumn: {
      const auto &reference = binder.references.at(slot);
      const ObString scope = "constraint column function";
      const auto name = concat_qualified_name(reference.database_name_, reference.tbl_name_, reference.col_name_);
      LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, name.length(), name.ptr(), scope.length(), scope.ptr());
      return OB_ERR_BAD_FIELD_ERROR;
    }
    case CheckExpressionDiagnostic::MissingColumn: {
      const auto &column = binder.references.at(slot).col_name_;
      LOG_USER_ERROR(OB_ERR_CHECK_CONSTRAINT_REFERS_UNKNOWN_COLUMN, constraint.length(), constraint.ptr(),
                     column.length(), column.ptr());
      return OB_ERR_CHECK_CONSTRAINT_REFERS_UNKNOWN_COLUMN;
    }
    case CheckExpressionDiagnostic::OtherColumn:
      LOG_USER_ERROR(OB_ERR_COL_CHECK_CST_REFER_ANOTHER_COL, constraint.length(), constraint.ptr());
      return OB_ERR_COL_CHECK_CST_REFER_ANOTHER_COL;
    case CheckExpressionDiagnostic::AutoIncrement:
      return OB_ERR_CHECK_CONSTRAINT_REFERS_AUTO_INCREMENT_COLUMN;
    case CheckExpressionDiagnostic::NonBoolean:
      LOG_USER_ERROR(OB_ERR_NON_BOOLEAN_EXPR_FOR_CHECK_CONSTRAINT, constraint.length(), constraint.ptr());
      return OB_ERR_NON_BOOLEAN_EXPR_FOR_CHECK_CONSTRAINT;
    default:
      return OB_ERR_UNEXPECTED;
  }
}
} // namespace command

int ObResolverUtils::create_not_null_expr_str(const ObString &column_name,
                                              common::ObIAllocator &allocator,
                                              ObString &expr_str)
{
  int ret = OB_SUCCESS;
  char *buf = NULL;
  int64_t pos = 0;
  const int64_t buf_len = column_name.length() + NOT_NULL_STR_EXTRA_SIZE + 1;
  if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(buf_len)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    LOG_WARN("allocate memory failed", K(column_name));
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
              "`%.*s` IS NOT NULL",
              column_name.length(), column_name.ptr()))) {
  } else if (OB_UNLIKELY(buf_len != pos + 1)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    expr_str.assign_ptr(buf, pos);
  }
  return ret;
}

namespace command
{
struct ImplicitPartitionKeyReader
{
  const ObTableSchema &table;
};

ImplicitKeyColumnFact read_implicit_key_column(const ImplicitPartitionKeyReader &reader, size_t slot) noexcept
{
  const auto *column = slot < static_cast<size_t>(reader.table.get_column_count())
      ? reader.table.get_column_schema_by_idx(slot) : nullptr;
  return column == nullptr ? ImplicitKeyColumnFact{} : ImplicitKeyColumnFact{
      true, column->is_original_rowkey_column(), column->is_hidden()};
}
} // namespace command

int ObResolverUtils::bind_implicit_partition_key_columns(
    const ObTableSchema &table_schema,
    bool require_primary_key,
    ObIArray<const ObColumnSchemaV2 *> &columns)
{
  const auto count = table_schema.get_column_count();
  if (count < 0) {
    return OB_ERR_UNEXPECTED;
  }
  const command::ImplicitPartitionKeyReader reader{table_schema};
  const auto plan = command::bind_implicit_partition_key(reader, static_cast<size_t>(count), require_primary_key);
  switch (plan.status) {
    case command::ImplicitKeyStatus::NoPrimaryKey:
      return OB_ERR_FIELD_NOT_FOUND_PART;
    case command::ImplicitKeyStatus::Bound:
      break;
    default:
      return OB_ERR_UNEXPECTED;
  }

  int ret = OB_SUCCESS;
  for (const auto slot : plan.slots) {
    const auto *column = table_schema.get_column_schema_by_idx(slot);
    if (OB_ISNULL(column)) {
      ret = OB_ERR_UNEXPECTED;
      break;
    } else if (OB_FAIL(columns.push_back(column))) {
      break;
    }
  }
  return ret;
}

int ObResolverUtils::build_partition_key_expr(ObResolverParams &params,
                                              const share::schema::ObTableSchema &table_schema,
                                              ObRawExpr *&partition_key_expr,
                                              ObIArray<ObQualifiedName> *qualified_names)
{
  int ret = OB_SUCCESS;
  ObSysFunRawExpr *func_expr = NULL;
  if (OB_ISNULL(params.expr_factory_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(params.expr_factory_->create_raw_expr(T_FUN_SYS_PART_KEY, func_expr))) {
  } else {
    ObString partition_fun_name("partition_key");
    func_expr->set_func_name(partition_fun_name);
    if (OB_FAIL(func_expr->add_flag(IS_FUNC))) {
    } else if (OB_FAIL(func_expr->add_flag(CNT_COLUMN))) {
    } else if (OB_FAIL(func_expr->add_flag(CNT_FUNC))) {
    } else if (OB_FAIL(func_expr->init_param_exprs(table_schema.get_column_count()))) {
    } else {}
  }
  ObSEArray<const ObColumnSchemaV2 *, 4> key_columns;
  OZ (bind_implicit_partition_key_columns(table_schema, false, key_columns));
  for (int64_t i = 0; OB_SUCC(ret) && i < key_columns.count(); ++i) {
    const auto &column = *key_columns.at(i);
    ObColumnRefRawExpr *column_expr = nullptr;
    if (OB_FAIL(ObRawExprUtils::build_column_expr(*params.expr_factory_, column,
                                                  params.session_info_, column_expr))) {
    } else if (OB_FAIL(func_expr->add_param_expr(column_expr))) {
    } else if (qualified_names != nullptr) {
      ObQualifiedName name;
      name.col_name_ = column.get_column_name_str();
      name.ref_expr_ = column_expr;
      name.is_star_ = false;
      if (OB_FAIL(qualified_names->push_back(name))) {
      }
    }
  }
  if (OB_SUCC(ret)) {
    partition_key_expr = func_expr;
    if (OB_FAIL(partition_key_expr->formalize(params.session_info_))) {
    }
  }
  return ret;
}

int ObResolverUtils::check_column_name(const ObSQLSessionInfo *session_info,
                                       const ObQualifiedName &q_name,
                                       const ObColumnRefRawExpr &col_ref,
                                       bool &is_hit)
{
  int ret = OB_SUCCESS;
  is_hit = true;
  if (!q_name.database_name_.empty()) {
    if (OB_FAIL(name_case_cmp(session_info, q_name.database_name_,
                              col_ref.get_database_name(), OB_TABLE_NAME_CLASS, is_hit))) {
    }
  }
  if (OB_SUCC(ret) && !q_name.tbl_name_.empty() && is_hit) {
    if (OB_FAIL(name_case_cmp(session_info, q_name.tbl_name_, col_ref.get_table_name(),
                              OB_TABLE_NAME_CLASS, is_hit))) {
    }
  }
  if (OB_SUCC(ret) && is_hit) {
    is_hit = ObCharset::case_insensitive_equal(q_name.col_name_, col_ref.get_column_name());
  }
  return ret;
}


int ObResolverUtils::check_unique_index_cover_partition_column(const ObTableSchema &table_schema,
                                                               const ObCreateIndexArg &arg)
{
  int ret = OB_SUCCESS;
  if (!table_schema.is_partitioned_table()
      //todo@lanyi see if it can be abstracted into a unified function
      || (INDEX_TYPE_PRIMARY != arg.index_type_
          && INDEX_TYPE_UNIQUE_LOCAL != arg.index_type_
          && INDEX_TYPE_UNIQUE_MULTIVALUE_LOCAL != arg.index_type_
          && INDEX_TYPE_UNIQUE_GLOBAL != arg.index_type_
          && INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY != arg.index_type_)) {
    //nothing to do
  } else {
    bool is_heap_table_primary_key = INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY == arg.index_type_;
    const common::ObPartitionKeyInfo &partition_info = table_schema.get_partition_key_info();
    const common::ObPartitionKeyInfo &subpartition_info = table_schema.get_subpartition_key_info();
    ObSEArray<uint64_t, 5> idx_col_ids;
    if (OB_FAIL(get_index_column_ids(table_schema, arg.index_columns_, idx_col_ids))) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      if (OB_FAIL(unique_idx_covered_partition_columns(table_schema, idx_col_ids, partition_info, is_heap_table_primary_key))) {
      } else if (OB_FAIL(unique_idx_covered_partition_columns(table_schema, idx_col_ids, subpartition_info, is_heap_table_primary_key))) {
      } else { }//do nothing
    }
  }
  return ret;
}

int ObResolverUtils::get_index_column_ids(
    const ObTableSchema &table_schema,
    const ObIArray<ObColumnSortItem> &columns,
    ObIArray<uint64_t> &column_ids)
{
  int ret = OB_SUCCESS;
  const ObColumnSchemaV2 *column_schema = NULL;
  for  (int64_t idx = 0; OB_SUCC(ret) && idx < columns.count(); ++idx) {
    if (OB_ISNULL(column_schema = table_schema.get_column_schema(columns.at(idx).column_name_))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(column_ids.push_back(column_schema->get_column_id()))) {
    } else { }//do nothing
  }
  return ret;
}

int ObResolverUtils::unique_idx_covered_partition_columns(
    const ObTableSchema &table_schema,
    const ObIArray<uint64_t> &index_columns,
    const ObPartitionKeyInfo &partition_info,
    const bool is_heap_table_primary_key)
{
  int ret = OB_SUCCESS;
  const ObColumnSchemaV2 *column_schema = NULL;
  const ObPartitionKeyColumn *column = NULL;
  for (int64_t i = 0; OB_SUCC(ret) && i < partition_info.get_size(); i++) {
    column = partition_info.get_column(i);
    if (OB_ISNULL(column)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!has_exist_in_array(index_columns, column->column_id_)) {
      if (OB_ISNULL(column_schema = table_schema.get_column_schema(column->column_id_))) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        ret = OB_EER_UNIQUE_KEY_NEED_ALL_FIELDS_IN_PF;
        LOG_USER_ERROR(OB_EER_UNIQUE_KEY_NEED_ALL_FIELDS_IN_PF, is_heap_table_primary_key ? "PRIMARY KEY" : "UNIQUE INDEX");
      }
    } else { }//do nothing
  } // end for
  return ret;
}

bool ObResolverUtils::is_restore_user(ObSQLSessionInfo &session_info)
{
  int bret = false;
  const ObString current_user(session_info.get_user_name());
  if (ObCharset::case_insensitive_equal(current_user, OB_RESTORE_USER_NAME)) {
    bret = true;
  } else {
    bret = false;
  }
  return bret;
}

int ObResolverUtils::resolve_udf_name(const ObString &name, const ObString &database,
                                      const ObString &package, ObNameCaseMode case_mode,
                                      ObIAllocator &allocator, ObUDFInfo &udf_info)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ob_write_string(allocator, name, udf_info.udf_name_))) {
  } else if (OB_FAIL(ob_write_string(allocator, package, udf_info.udf_package_))) {
  } else if (OB_FAIL(ob_write_string(allocator, database, udf_info.udf_database_))) {
  } else if (!database.empty()) {
    const bool preserve_lettercase = case_mode != OB_LOWERCASE_AND_INSENSITIVE;
    ret = ObSQLUtils::check_and_convert_db_name(
        CS_TYPE_UTF8MB4_GENERAL_CI, preserve_lettercase, udf_info.udf_database_);
  }
  return ret;
}

// Check duplicate foreign keys for CREATE TABLE and ALTER TABLE ADD FOREIGN KEY.
int ObResolverUtils::check_dup_foreign_keys_exist(
    const common::ObIArray<share::schema::ObForeignKeyInfo> &fk_infos,
    const common::ObIArray<uint64_t> &child_column_ids,
    const common::ObIArray<uint64_t> &parent_column_ids,
    const uint64_t parent_table_id,
    const uint64_t child_table_id)
{
  int ret = OB_SUCCESS;

  for (int i = 0; OB_SUCC(ret) && (i < fk_infos.count()); ++i) {
    if ((parent_table_id == fk_infos.at(i).parent_table_id_)
        && (child_table_id == fk_infos.at(i).child_table_id_)) {
      if (is_match_columns_with_order(
          fk_infos.at(i).child_column_ids_, fk_infos.at(i).parent_column_ids_,
          child_column_ids, parent_column_ids)) {
        ret = OB_ERR_DUP_FK_EXISTS;
      }
    }
  }

  return ret;
}
namespace command
{
struct ForeignKeyIndexCatalog
{
  const ObTableSchema &parent;
  ObSchemaChecker *checker;
  const ObSArray<ObCreateIndexArg> *declared;
  const ObIArray<ObTableSchema> *staged;
  ObSEArray<ObAuxTableMetaInfo, 16> auxiliary;
  ObSEArray<ObString, 8> columns;
};

ForeignKeyIndexFacts read_foreign_key_primary_key(ForeignKeyIndexCatalog &catalog) noexcept
{
  int ret = OB_SUCCESS;
  catalog.columns.reuse();
  const auto &key = catalog.parent.get_rowkey_info();
  for (int64_t i = 0; OB_SUCC(ret) && i < key.get_size(); ++i) {
    uint64_t id = OB_INVALID_ID;
    const ObColumnSchemaV2 *column = nullptr;
    if (OB_FAIL(key.get_column_id(i, id))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (nullptr == (column = catalog.parent.get_column_schema(id))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!column->is_hidden() && !column->is_shadow_column()) {
      ret = catalog.columns.push_back(column->get_column_name_str());
    }
  }
  return {ret, true, true, catalog.parent.get_table_id(), true,
      static_cast<size_t>(catalog.columns.count())};
}

ForeignKeyIndexCount count_foreign_key_indexes(ForeignKeyIndexCatalog &catalog) noexcept
{
  if (catalog.staged != nullptr) {
    return {OB_SUCCESS, static_cast<size_t>(catalog.staged->count() - 1)};
  }
  if (catalog.declared != nullptr) {
    return {OB_SUCCESS, static_cast<size_t>(catalog.declared->count())};
  }
  const int code = catalog.parent.get_simple_index_infos(catalog.auxiliary);
  return {code, static_cast<size_t>(catalog.auxiliary.count())};
}

ForeignKeyIndexFacts read_foreign_key_index(
    ForeignKeyIndexCatalog &catalog, size_t slot, bool unique_only) noexcept
{
  int ret = OB_SUCCESS;
  catalog.columns.reuse();
  if (catalog.declared != nullptr) {
    const auto &index = catalog.declared->at(slot);
    for (int64_t i = 0; OB_SUCC(ret) && i < index.index_columns_.count(); ++i) {
      if (OB_FAIL(catalog.columns.push_back(index.index_columns_.at(i).column_name_))) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
    return {ret, true, false, OB_INVALID_ID, index.is_unique_primary_index(),
        static_cast<size_t>(catalog.columns.count())};
  }

  const ObTableSchema *index = nullptr;
  if (catalog.staged != nullptr) {
    index = &catalog.staged->at(slot + 1);
    if (index->get_data_table_id() != catalog.parent.get_table_id()) {
      ret = OB_INVALID_ARGUMENT;
    }
  } else if (OB_FAIL(catalog.checker->get_table_schema(catalog.auxiliary.at(slot).table_id_, index))) {
  } else if (index == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  }

  if (OB_FAIL(ret)) {
    return {ret, false, false, OB_INVALID_ID, false, 0};
  }
  const bool unique = index->is_unique_index();
  if (unique_only && !unique) {
    return {OB_SUCCESS, false, false, OB_INVALID_ID, false, 0};
  }
  const auto &key = index->get_index_info();
  for (int64_t i = 0; OB_SUCC(ret) && i < key.get_size(); ++i) {
    const auto *part = key.get_column(i);
    const auto *column = part == nullptr ? nullptr : index->get_column_schema(part->column_id_);
    if (column == nullptr) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!column->is_hidden() && !column->is_shadow_column()) {
      ret = catalog.columns.push_back(column->get_column_name_str());
    }
  }
  return {ret, true, true, index->get_table_id(), unique, static_cast<size_t>(catalog.columns.count())};
}

rust::Slice<const uint8_t> foreign_key_index_column(const ForeignKeyIndexCatalog &catalog, size_t slot) noexcept
{
  return sql_bytes(catalog.columns.at(slot));
}

bool foreign_key_column_names_equal(rust::Slice<const uint8_t> left, rust::Slice<const uint8_t> right) noexcept
{
  return ObColumnSchemaHashWrapper(syntax_text(left)) == ObColumnSchemaHashWrapper(syntax_text(right));
}

static int copy_column_name_views(const ObIArray<ObString> &columns, ObIArray<IndexColumnName> &names)
{
  int ret = OB_SUCCESS;
  for (int64_t i = 0; OB_SUCC(ret) && i < columns.count(); ++i) {
    ret = names.push_back({sql_bytes(columns.at(i))});
  }
  return ret;
}
}  // namespace command

int ObResolverUtils::foreign_key_column_match_index_column(const ObTableSchema &parent_table_schema,
                                                           ObSchemaChecker &schema_checker,
                                                           const ObIArray<ObString> &parent_columns,
                                                           const ObSArray<ObCreateIndexArg> &index_arg_list,
                                                           ObForeignKeyRefType &fk_ref_type,
                                                           uint64_t &ref_cst_id,
                                                           bool &is_match)
{
  int ret = OB_SUCCESS;
  using Kind = command::ForeignKeyReferenceKind;
  is_match = false;
  ObSEArray<command::IndexColumnName, 8> names;
  if (OB_FAIL(command::copy_column_name_views(parent_columns, names))) {
  } else {
    const auto *declared = index_arg_list.empty() ? nullptr : &index_arg_list;
    command::ForeignKeyIndexCatalog catalog{parent_table_schema, &schema_checker, declared, nullptr, {}, {}};
    const auto result = command::bind_foreign_key_reference_index(
        catalog, command::ForeignKeyIndexBinding::Resolver,
        {names.get_data(), static_cast<size_t>(names.count())});
    ret = result.code;
    if (OB_SUCC(ret) && result.kind != Kind::Missing) {
      is_match = true;
      switch (result.kind) {
        case Kind::Primary: fk_ref_type = FK_REF_TYPE_PRIMARY_KEY; break;
        case Kind::Unique: fk_ref_type = FK_REF_TYPE_UNIQUE_KEY; break;
        case Kind::Prefix: fk_ref_type = FK_REF_TYPE_NON_UNIQUE_KEY; break;
        default: ret = OB_ERR_UNEXPECTED; break;
      }
      if (OB_SUCC(ret) && result.has_id) {
        ref_cst_id = result.id;
      }
    }
  }
  return ret;
}

int ObResolverUtils::bind_self_foreign_key_index(const ObIArray<ObTableSchema> &table_schemas,
    const ObCreateForeignKeyArg &arg, ObForeignKeyInfo &foreign_key_info)
{
  int ret = OB_SUCCESS;
  const bool unique = arg.fk_ref_type_ == FK_REF_TYPE_UNIQUE_KEY;
  ObSEArray<command::IndexColumnName, 8> names;
  if (table_schemas.empty()) {
    ret = unique ? OB_SUCCESS : OB_INVALID_ARGUMENT;
  } else if (!unique && !table_schemas.at(0).is_user_table()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(command::copy_column_name_views(arg.parent_columns_, names))) {
  } else {
    command::ForeignKeyIndexCatalog catalog{table_schemas.at(0), nullptr, nullptr, &table_schemas, {}, {}};
    const auto mode = unique ? command::ForeignKeyIndexBinding::SelfUnique : command::ForeignKeyIndexBinding::SelfPrefix;
    const auto result = command::bind_foreign_key_reference_index(
        catalog, mode, {names.get_data(), static_cast<size_t>(names.count())});
    ret = result.code;
    if (OB_SUCC(ret) && result.has_id) {
      foreign_key_info.fk_ref_type_ = arg.fk_ref_type_;
      foreign_key_info.ref_cst_id_ = result.id;
    }
  }
  return ret;
}

int ObResolverUtils::check_self_reference_fk_columns_satisfy(const ObCreateForeignKeyArg &arg)
{
  int ret = OB_SUCCESS;
  using Diagnostic = command::SelfForeignKeyDiagnostic;
  ObSEArray<command::IndexColumnName, 8> child_columns;
  ObSEArray<command::IndexColumnName, 8> parent_columns;
  if (OB_FAIL(command::copy_column_name_views(arg.child_columns_, child_columns))) {
  } else if (OB_FAIL(command::copy_column_name_views(arg.parent_columns_, parent_columns))) {
  } else {
    switch (command::validate_self_foreign_key_columns(
        {child_columns.get_data(), static_cast<size_t>(child_columns.count())},
        {parent_columns.get_data(), static_cast<size_t>(parent_columns.count())})) {
      case Diagnostic::Valid: break;
      case Diagnostic::Empty: ret = OB_INVALID_ARGUMENT; break;
      case Diagnostic::Overlap: ret = OB_ERR_CANNOT_ADD_FOREIGN; break;
      default: ret = OB_ERR_UNEXPECTED; break;
    }
  }
  return ret;
}

namespace command
{
struct ForeignKeyActionCatalog
{
  const ObTableSchema &child;
  const ObIArray<ObString> &columns;
};

ForeignKeyActionColumn read_foreign_key_action_column(const ForeignKeyActionCatalog &catalog, size_t slot) noexcept
{
  const auto *column = catalog.child.get_column_schema(catalog.columns.at(slot));
  return column == nullptr ? ForeignKeyActionColumn{false, OB_INVALID_ID, false, false}
      : ForeignKeyActionColumn{true, column->get_column_id(), column->is_generated_column(), column->is_nullable()};
}

ForeignKeyGeneratedBase read_foreign_key_generated_base(const ForeignKeyActionCatalog &catalog, uint64_t column) noexcept
{
  bool matched = false;
  const int code = catalog.child.check_is_stored_generated_column_base_column(column, matched);
  return {code, matched};
}
}  // namespace command

int ObResolverUtils::check_foreign_key_set_null_satisfy(
    const ObCreateForeignKeyArg &arg, const ObTableSchema &child_table_schema)
{
  using Diagnostic = command::ForeignKeySetNullDiagnostic;
  const command::ForeignKeyActionCatalog catalog{child_table_schema, arg.child_columns_};
  const auto result = command::validate_foreign_key_set_null(catalog, arg.child_columns_.count(),
      arg.delete_action_ == ACTION_SET_NULL, arg.update_action_ == ACTION_SET_NULL);
  switch (result.diagnostic) {
    case Diagnostic::Valid:
      return OB_SUCCESS;
    case Diagnostic::MissingColumn:
      return OB_ERR_COLUMN_NOT_FOUND;
    case Diagnostic::GeneratedColumn:
      return OB_ERR_UNSUPPORTED_FK_SET_NULL_ON_GENERATED_COLUMN;
    case Diagnostic::NotNullable: {
      ObCStringHelper helper;
      LOG_USER_ERROR(OB_ERR_FK_COLUMN_NOT_NULL,
          helper.convert(arg.child_columns_.at(result.slot)), helper.convert(arg.foreign_key_name_));
      return OB_ERR_FK_COLUMN_NOT_NULL;
    }
    case Diagnostic::StoredGeneratedBase:
      return OB_ERR_CANNOT_ADD_FOREIGN;
    case Diagnostic::CatalogError:
      return result.code;
    default:
      return OB_ERR_UNEXPECTED;
  }
}
// description: check whether the foreign key columns in two child tables match
// the associated columns in the parent table.
// (c1, c2) references t1(c1, c2) and (c2, c1) references t1(c2, c1)
// are considered the same foreign key.
//
// eg:
// create table t1(c1 int, c2 int, primary key(c1, c2));
//
//
// create table t2(c1 int, c2 int,
//                 constraint fk foreign key (c1, c2) references t1(c1, c2),
//                 constraint fk2 foreign key (c2, c1) references t1(c2, c1));
// duplicate referential constraint specifications
//
// @return oceanbase error code defined in lib/ob_errno.def
bool ObResolverUtils::is_match_columns_with_order(
     const common::ObIArray<ObString> &child_columns_1,
     const common::ObIArray<ObString> &parent_columns_1,
     const common::ObIArray<ObString> &child_columns_2,
     const common::ObIArray<ObString> &parent_columns_2)
{
  bool dup_foreign_keys_exist = true;

  if (child_columns_1.count() != child_columns_2.count()) {
    dup_foreign_keys_exist = false;
  } else {
    for (int i = 0; dup_foreign_keys_exist && (i < child_columns_1.count()); ++i) {
      int j = 0;
      bool find_same_child_column = false;
      for (j = 0; !find_same_child_column && (j < child_columns_2.count()); ++j) {
        if (0 == child_columns_1.at(i).case_compare(child_columns_2.at(j))) {
          find_same_child_column = true;
          if (0 != parent_columns_1.at(i).case_compare(parent_columns_2.at(j))) {
            dup_foreign_keys_exist = false;
          }
        }
      }
      if (!find_same_child_column) {
        dup_foreign_keys_exist = false;
      }
    }
  }

  return dup_foreign_keys_exist;
}

bool ObResolverUtils::is_match_columns_with_order(
     const common::ObIArray<uint64_t> &child_column_ids_1,
     const common::ObIArray<uint64_t> &parent_column_ids_1,
     const common::ObIArray<uint64_t> &child_column_ids_2,
     const common::ObIArray<uint64_t> &parent_column_ids_2)
{
  bool dup_foreign_keys_exist = true;

  if (child_column_ids_1.count() != child_column_ids_2.count()) {
    dup_foreign_keys_exist = false;
  } else {
    for (int i = 0; dup_foreign_keys_exist && (i < child_column_ids_1.count()); ++i) {
      int j = 0;
      bool find_same_child_column = false;
      for (j = 0; !find_same_child_column && (j < child_column_ids_2.count()); ++j) {
        if (child_column_ids_1.at(i) == child_column_ids_2.at(j)) {
          find_same_child_column = true;
          if (parent_column_ids_1.at(i) != parent_column_ids_2.at(j)) {
            dup_foreign_keys_exist = false;
          }
        }
      }
      if (!find_same_child_column) {
        dup_foreign_keys_exist = false;
      }
    }
  }

  return dup_foreign_keys_exist;
}
int ObResolverUtils::check_match_columns(const ObIArray<ObString> &parent_columns,
                                         const ObIArray<ObString> &key_columns,
                                         bool &is_match)
{
  int ret = OB_SUCCESS;
  is_match = false;
  if (parent_columns.count() == key_columns.count() && !parent_columns.empty()) {
    ObSEArray<command::IndexColumnName, 8> parent;
    ObSEArray<command::IndexColumnName, 8> key;
    if (OB_FAIL(command::copy_column_name_views(parent_columns, parent))) {
    } else if (OB_FAIL(command::copy_column_name_views(key_columns, key))) {
    } else {
      is_match = command::foreign_key_columns_match_key(
          {parent.get_data(), static_cast<size_t>(parent.count())},
          {key.get_data(), static_cast<size_t>(key.count())});
    }
  }
  return ret;
}

// description: check the number and type of foreign key columns in the parent and child tables when creating a foreign key
//
// @param [in] child_table_schema   schema of the child table
// @param [in] parent_table_schema  schema of the parent table
// @param [in] child_columns        column names of the foreign key columns in the child table
// @param [in] parent_columns       foreign key column names of the parent table

// @return oceanbase error code defined in lib/ob_errno.def
namespace command
{
struct ForeignKeyColumnReader
{
  const ObTableSchema &child_table;
  const ObTableSchema &parent_table;
  const ObIArray<ObString> &child_names;
  const ObIArray<ObString> &parent_names;
  const ObColumnSchemaV2 *inline_column;
  const ObColumnSchemaV2 *child = nullptr;
  const ObColumnSchemaV2 *parent = nullptr;
};

bool foreign_key_columns_share_name(const ForeignKeyColumnReader &reader, size_t slot) noexcept
{
  return 0 == reader.parent_names.at(slot).compare(reader.child_names.at(slot));
}

ForeignKeyStorageColumn foreign_key_storage_column(const ObColumnSchemaV2 &column)
{
  using Class = ForeignKeyStorageClass;
  const auto type = column.get_data_type();
  const auto storage_class = ob_is_float_tc(type) ? Class::Float
      : ob_is_double_tc(type) ? Class::Double
      : ob_is_decimal_int_tc(type) ? Class::DecimalInteger
      : ob_is_number_tc(type) ? Class::Number
      : ob_is_string_type(type) ? Class::String
      : Class::Other;
  return {static_cast<int32_t>(type), storage_class, static_cast<int32_t>(column.get_collation_type()),
      column.get_data_length()};
}

ForeignKeyStoragePair read_foreign_key_column_pair(ForeignKeyColumnReader &reader, size_t slot) noexcept
{
  reader.parent = reader.parent_table.get_column_schema(reader.parent_names.at(slot));
  reader.child = reader.inline_column == nullptr ? reader.child_table.get_column_schema(reader.child_names.at(slot))
                                                : reader.inline_column;
  return reader.parent == nullptr || reader.child == nullptr ? ForeignKeyStoragePair{}
      : ForeignKeyStoragePair{true, foreign_key_storage_column(*reader.child), foreign_key_storage_column(*reader.parent)};
}

int report_foreign_key_column_diagnostic(ForeignKeyColumnDiagnostic diagnostic,
    const ObColumnSchemaV2 *child_column, const ObColumnSchemaV2 *parent_column)
{
  using Diagnostic = ForeignKeyColumnDiagnostic;
  switch (diagnostic) {
    case Diagnostic::Valid:
      return OB_SUCCESS;
    case Diagnostic::Arity:
      return OB_ERR_WRONG_FK_DEF;
    case Diagnostic::TooManyColumns:
      LOG_USER_ERROR(OB_ERR_TOO_MANY_ROWKEY_COLUMNS, OB_USER_MAX_ROWKEY_COLUMN_NUMBER);
      return OB_ERR_TOO_MANY_ROWKEY_COLUMNS;
    case Diagnostic::MissingColumn:
      return OB_ERR_COLUMN_NOT_FOUND;
    case Diagnostic::Incompatible:
      return OB_ERR_CANNOT_ADD_FOREIGN;
    case Diagnostic::ShortChildColumn: {
      const auto &child = child_column->get_column_name_str();
      const auto &parent = parent_column->get_column_name_str();
      LOG_USER_ERROR(OB_ERR_INVALID_CHILD_COLUMN_LENGTH_FK,
          child.length(), child.ptr(), parent.length(), parent.ptr());
      return OB_ERR_INVALID_CHILD_COLUMN_LENGTH_FK;
    }
    default:
      return OB_ERR_UNEXPECTED;
  }
}
}  // namespace command

int ObResolverUtils::check_foreign_key_columns_type(const ObTableSchema &child_table_schema,
                                                    const ObTableSchema &parent_table_schema,
                                                    const ObIArray<ObString> &child_columns,
                                                    const ObIArray<ObString> &parent_columns,
                                                    const share::schema::ObColumnSchemaV2 *column)
{
  command::ForeignKeyColumnReader reader{child_table_schema, parent_table_schema, child_columns, parent_columns, column};
  const auto diagnostic = command::validate_foreign_key_column_types(reader, child_columns.count(),
      parent_columns.count(), OB_USER_MAX_ROWKEY_COLUMN_NUMBER,
      child_table_schema.get_table_id() == parent_table_schema.get_table_id());
  return command::report_foreign_key_column_diagnostic(diagnostic, reader.child, reader.parent);
}

int ObResolverUtils::get_columns_name_from_index_table_schema(const ObTableSchema &index_table_schema,
                                                              ObIArray<ObString> &index_columns_name)
{
  int ret = OB_SUCCESS;
  const ObColumnSchemaV2 *index_col = NULL;
  const ObIndexInfo &index_info = index_table_schema.get_index_info();
  index_columns_name.reset();
  for (int64_t i = 0; OB_SUCC(ret) && i < index_info.get_size(); ++i) {
    if (OB_ISNULL(index_col = index_table_schema.get_column_schema(index_info.get_column(i)->column_id_))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (index_col->is_hidden() || index_col->is_shadow_column()) {
      // do nothing
    } else if(OB_FAIL(index_columns_name.push_back(index_col->get_column_name()))) {
      ret = OB_ERR_UNEXPECTED;
    } else { } // do nothing
  }
  return ret;
}

// judge whether pdml stmt contain udf can parallel execute or not has two stage:
// stage1:check has dml write stmt or read/write package var info in this funciton;
// stage2:record udf has select stmt info, and when optimize this stmt,
// according outer stmt type to determine, if udf has select stmt:
// case1: if outer stmt is select, can paralllel
// case2: if outer stmt is dml write stmt, forbid parallel
int ObResolverUtils::set_parallel_info(sql::ObSQLSessionInfo &session_info,
                                       share::schema::ObSchemaGetterGuard &schema_guard,
                                       ObRawExpr &expr,
                                       ObQueryCtx &ctx)
{
  int ret = OB_SUCCESS;
  const ObRoutineInfo *routine_info = NULL;
  ObUDFRawExpr &udf_raw_expr = static_cast<ObUDFRawExpr&>(expr);

  if (udf_raw_expr.is_parallel_enable()) {
    //do nothing
  } else {
    
    bool enable_parallel = true;
    if (udf_raw_expr.get_pkg_id() != OB_INVALID_ID) {
      OZ (schema_guard.get_routine_info_in_package( udf_raw_expr.get_pkg_id(), udf_raw_expr.get_udf_id(), routine_info));
    } else {
      OZ (schema_guard.get_routine_info(
                                        udf_raw_expr.get_udf_id(),
                                        routine_info));
      if (OB_FAIL(ret)) {
        ret = OB_ERR_PRIVATE_UDF_USE_IN_SQL;
        LOG_USER_ERROR(OB_ERR_PRIVATE_UDF_USE_IN_SQL, udf_raw_expr.get_func_name().length(), udf_raw_expr.get_func_name().ptr());
      }
    }

    if (OB_SUCC(ret) && OB_NOT_NULL(routine_info)) {
      if (!routine_info->is_valid() ||
          routine_info->is_modifies_sql_data() ||
          routine_info->is_wps() ||
          routine_info->is_rps() ||
          routine_info->is_external_state()) {
        enable_parallel = false;
      }
      if (routine_info->is_reads_sql_data()) {
        ctx.udf_has_select_stmt_ = true;
      }
      /*
      create table t1(c0 int);
      create function f1() returns int deterministic
      begin
      insert into t1 value(2);
      insert into t1 value('dd');
      return 1;
      end

      create function f2() returns int deterministic
      begin
      set @a = f1();
      return 2;
      end
      f2 can not know whether f1 has dml, so if external_state is true, we assume f2 has dml */
      if (routine_info->is_modifies_sql_data() || routine_info->is_external_state()) {
        ctx.udf_has_dml_stmt_ = true;
      }
      OX (udf_raw_expr.set_parallel_enable(enable_parallel));
    }
  }
  return ret;
}

int ObResolverUtils::revert_external_param_info(ExternalParams &param_infos, ObRawExprFactory &expr_factory, ObRawExpr *expr)
{
  int ret = OB_SUCCESS;
  if (NULL == expr) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < expr->get_param_count(); ++i) {
      ObRawExpr *&child = expr->get_param_expr(i);
      for (int64_t j = 0; OB_SUCC(ret) && j < param_infos.count(); ++j) {
        if (child == param_infos.at(j).element<1>()) {
          child = param_infos.at(j).element<0>();
          param_infos.at(j).element<2>()--;
          if (0 == param_infos.at(j).element<2>()) {
            ObConstRawExpr *null_expr = nullptr;
            if (OB_FAIL(expr_factory.create_raw_expr(T_NULL, null_expr))) {
            } else {
              ObObjParam null_val;
              null_val.set_null();
              null_val.set_param_meta();
              null_expr->set_value(null_val);
              param_infos.at(j).element<0>() = null_expr;
            }
          }
          break;
        }
      }
      if (OB_SUCC(ret)) {
        if (OB_FAIL(revert_external_param_info(param_infos, expr_factory, child))) {
        }
      }
    }
  }
  return ret;
}

int ObResolverUtils::register_dynamic_sql_parameter(ExternalParams &params,
                                                   ObConstRawExpr &expr,
                                                   int64_t &prepare_param_count)
{
  int ret = OB_SUCCESS;
  // A PL SQL request already has parameter indices. Register each input once.
  for (int64_t i = 0; OB_SUCC(ret) && i < params.count(); ++i) {
    const ObRawExpr *original = params.at(i).element<0>();
    CK(OB_NOT_NULL(original));
    if (OB_SUCC(ret) && original->same_as(expr)) {
      return ret;
    }
  }
  OZ(params.push_back(ExternalParamInfo(&expr, &expr, 1)));
  OX(++prepare_param_count);
  return ret;
}

int ObResolverUtils::resolve_external_param_info(ExternalParams &param_infos,
                                                 const ObSQLSessionInfo &session_info,
                                                 ObRawExprFactory &expr_factory,
                                                 int64_t &prepare_param_count,
                                                 ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  int64_t same_idx = OB_INVALID_INDEX;
  if (param_infos.by_name_) {
    for (int64_t i = 0;
        OB_SUCC(ret) && OB_INVALID_INDEX == same_idx && i < param_infos.count();
        ++i) {
      ObRawExpr *original_expr = param_infos.at(i).element<0>();
      if (OB_ISNULL(original_expr)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (original_expr->same_as(*expr)) {
        same_idx = i;
      } else { /*do nothing*/ }
    }
  }
#define SET_RESULT_TYPE(encode_num)  \
  do {   \
    if (OB_FAIL(ObRawExprUtils::create_param_expr(expr_factory, encode_num, expr))) {   \
      LOG_WARN("create param expr failed", K(ret));   \
    } else if (OB_ISNULL(expr)) {   \
      ret = OB_ERR_UNEXPECTED;  \
      LOG_WARN("access idxs is empty", K(ret));  \
    } else {  \
      sql::ObRawExprResType result_type = expr->get_result_type();  \
      if (result_type.get_length() == -1) {   \
        if (result_type.is_varchar()) {  \
          result_type.set_length(OB_MAX_EXTENDED_VARCHAR_LENGTH);   \
        } else if (result_type.is_char()) {  \
          result_type.set_length(OB_MAX_EXTENDED_CHAR_LENGTH_BYTE);   \
        }  \
      }  \
      if (LS_INVALIED == result_type.get_length_semantics() && ob_is_string_tc(result_type.get_type())) {  \
        const ObLengthSemantics default_length_semantics =  LS_INVALIED != session_info.get_actual_length_semantics() \
                                                             ? session_info.get_actual_length_semantics()  \
                                                             : LS_BYTE;  \
        result_type.set_length_semantics(default_length_semantics);  \
      }  \
      expr->set_result_type(result_type); \
      param_expr = static_cast<ObConstRawExpr*>(expr); \
    }  \
  } while (0)

  if (OB_SUCC(ret)) {
    ObRawExpr *original_ref = expr;
    ObConstRawExpr *param_expr = nullptr;
    if (OB_INVALID_INDEX != same_idx) {
      if (param_infos.at(same_idx).element<2>() > 0) {
        expr = param_infos.at(same_idx).element<1>();
        param_infos.at(same_idx).element<2>()++;
      } else {
        ret = OB_ERR_UNEXPECTED;
      }
    } else {
      int64_t available_idx = OB_INVALID_INDEX;
      for (int64_t i = 0;
          OB_SUCC(ret) && OB_INVALID_INDEX == available_idx && i < param_infos.count();
          ++i) {
        if (0 == param_infos.at(i).element<2>()) {
          available_idx = i;
        }
      }
      if (OB_INVALID_INDEX != available_idx) {
        int64_t encode_num = param_infos.at(available_idx).element<1>()->get_value().get_unknown();
        SET_RESULT_TYPE(encode_num);
        if (OB_SUCC(ret)) {
          param_infos.at(available_idx) = ExternalParamInfo(original_ref, param_expr, 1);
        }
      } else {
        /*
        * Replace the content in Stmt with QuestionMark so that it will be printed as ? when reconstruct_sql is called, numbered according to prepare_param_count_
        * If it was already a QuestionMark, it also needs to regenerate a QuestionMark numbered from 0 according to prepare_param_count_,
        * to ensure that the order of parameters passed to PL is consistent with the numbering in the parameterized statement prepared
        */
        SET_RESULT_TYPE(prepare_param_count++);
        if (OB_SUCC(ret)) {
          ExternalParamInfo param_info(original_ref, param_expr, 1);
          if (OB_FAIL(param_infos.push_back(param_info))) {
          }
        }
      }
    }
  }
#undef SET_RESULT_TYPE
  return ret;
}

int ObResolverUtils::uv_check_basic(ObSelectStmt &stmt, const bool is_insert)
{
  int ret = OB_SUCCESS;
  if (stmt.get_table_items().count() == 0) {
    // create view as select 1 a;
    ret = is_insert ? OB_ERR_NON_INSERTABLE_TABLE : OB_ERR_NON_UPDATABLE_TABLE;
  } else {
    if (stmt.has_group_by() || stmt.has_having() || stmt.get_aggr_item_size() > 0 || stmt.has_window_function()
        || stmt.is_distinct()
        || stmt.is_set_stmt()
        || stmt.has_limit()) {
      ret = is_insert ? OB_ERR_NON_INSERTABLE_TABLE : OB_ERR_NON_UPDATABLE_TABLE;
    }
  }
  return ret;
}

int ObResolverUtils::check_select_item_subquery(ObSelectStmt &stmt,
    bool &has_subquery, bool &has_dependent_subquery,
    const uint64_t base_tid, bool &ref_update_table)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObQueryRefRawExpr *, 1> query_exprs;
  FOREACH_CNT_X(item, stmt.get_select_items(), OB_SUCC(ret)) {
    if (OB_ISNULL(item->expr_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ObTransformUtils::extract_query_ref_expr(item->expr_, query_exprs))) {
    }
  }

  if (OB_SUCC(ret) && query_exprs.count() > 0) {
    has_subquery = true;
    FOREACH_CNT_X(expr, query_exprs, OB_SUCC(ret) && !has_dependent_subquery) {
      if (OB_ISNULL(*expr)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        ObSelectStmt *ref_stmt = (*expr)->get_ref_stmt();
        if (NULL != ref_stmt) {
          FOREACH_CNT_X(item, ref_stmt->get_table_items(), OB_SUCC(ret) && !ref_update_table) {
            if (OB_ISNULL(*item)) {
              ret = OB_ERR_UNEXPECTED;
            } else if ((*item)->ref_id_ == base_tid) {
              ref_update_table = true;
            }
          }
          if (OB_SUCC(ret)) {
            has_dependent_subquery = (*expr)->has_exec_param();
          }
        }
      }
    }
  }
  return ret;
}

int ObResolverUtils::uv_check_select_item_subquery(const TableItem &table_item,
    bool &has_subquery, bool &has_dependent_subquery, bool &ref_update_table)
{
  int ret = OB_SUCCESS;
  const TableItem *item = &table_item;
  const uint64_t base_tid = table_item.get_base_table_item().ref_id_;
  while (OB_SUCC(ret) && NULL != item && item->is_generated_table() && !has_dependent_subquery) {
    if (OB_ISNULL(item->ref_query_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(check_select_item_subquery(*item->ref_query_,
        has_subquery, has_dependent_subquery, base_tid, ref_update_table))) {
    } else {
      item = item->view_base_item_;
    }
  }
  return ret;
}

int ObResolverUtils::check_table_referred(ObSelectStmt &stmt, const uint64_t base_tid, bool &referred)
{
  int ret = OB_SUCCESS;
  OZ(check_stack_overflow());
  FOREACH_CNT_X(t, stmt.get_table_items(), OB_SUCC(ret) && !referred) {
    if (OB_ISNULL(*t)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      if ((*t)->ref_id_ == base_tid) {
        referred = true;
      } else if ((*t)->is_generated_table() && NULL != (*t)->ref_query_) {
        if (OB_FAIL(check_table_referred(*(*t)->ref_query_, base_tid, referred))) {
        }
      }
    }
  }

  FOREACH_CNT_X(expr, stmt.get_subquery_exprs(), OB_SUCC(ret) && !referred) {
    if (OB_ISNULL(*expr)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (NULL != (*expr)->get_ref_stmt()) {
      if (OB_FAIL(check_table_referred(*(*expr)->get_ref_stmt(), base_tid, referred))) {
      }
    }
  }
  return ret;
}

int ObResolverUtils::uv_check_where_subquery(const TableItem &table_item, bool &ref_update_table)
{
  int ret = OB_SUCCESS;
  const TableItem *item = &table_item;
  uint64_t update_tid = table_item.get_base_table_item().ref_id_;
  ObSEArray<ObQueryRefRawExpr *, 1> query_exprs;
  while (OB_SUCC(ret) && NULL != item && item->is_generated_table()) {
    if (OB_ISNULL(item->ref_query_)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      FOREACH_CNT_X(expr, item->ref_query_->get_condition_exprs(), OB_SUCC(ret)) {
        if (OB_ISNULL(*expr)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(ObTransformUtils::extract_query_ref_expr(*expr, query_exprs))) {
        }
      }
    }
    item = item->view_base_item_;
  }

  FOREACH_CNT_X(expr, query_exprs, OB_SUCC(ret) && !ref_update_table) {
    if (OB_ISNULL(*expr)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (NULL != (*expr)->get_ref_stmt()) {
      if (OB_FAIL(check_table_referred(*(*expr)->get_ref_stmt(), update_tid, ref_update_table))) {
      }
    }
  }
  return ret;
}

int ObResolverUtils::check_has_non_inner_join(ObSelectStmt &stmt, bool &has_non_inner_join)
{
  int ret = OB_SUCCESS;
  FOREACH_CNT_X(join, stmt.get_joined_tables(), !has_non_inner_join) {
    if (OB_ISNULL(*join)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!(*join)->is_inner_join()) {
      has_non_inner_join = true;
    }
  }
  return ret;
}

int ObResolverUtils::uv_check_has_non_inner_join(const TableItem &table_item, bool &has_non_inner_join)
{
  int ret = OB_SUCCESS;
  const TableItem *item = &table_item;
  while (OB_SUCC(ret) && NULL != item && item->is_generated_table() && !has_non_inner_join) {
    if (OB_ISNULL(item->ref_query_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(check_has_non_inner_join(*item->ref_query_, has_non_inner_join))) {
    } else {
      item = item->view_base_item_;
    }
  }
  return ret;
}

int ObResolverUtils::uv_check_dup_base_col(const TableItem &table_item,
    bool &has_dup, bool &has_non_col_ref)
{
  int ret = OB_SUCCESS;
  has_dup = false;
  has_non_col_ref = false;
  if (table_item.is_generated_table() && NULL != table_item.ref_query_) {
    const uint64_t base_tid = table_item.get_base_table_item().ref_id_;
    const ObIArray<SelectItem> &select_items = table_item.ref_query_->get_select_items();
    ObSEArray<int64_t, 32> cids;
    FOREACH_CNT_X(si, select_items, OB_SUCC(ret) && !has_dup) {
      if (si->implicit_filled_) {
        continue;
      }
      ObRawExpr *expr = si->expr_;
      if (T_REF_ALIAS_COLUMN == expr->get_expr_type()) {
        expr = static_cast<ObAliasRefRawExpr*>(expr)->get_ref_expr();
      }
      if (T_REF_COLUMN != expr->get_expr_type()) {
        has_non_col_ref = true;
      } else {
        ColumnItem *col_item = table_item.ref_query_->get_column_item_by_id(
            static_cast<ObColumnRefRawExpr *>(expr)->get_table_id(),
            static_cast<ObColumnRefRawExpr *>(expr)->get_column_id());
        if (OB_ISNULL(col_item)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (base_tid == col_item->base_tid_) {
          FOREACH_X(c, cids, !has_dup) {
            if (*c == col_item->base_cid_) {
              has_dup = true;
            }
          }
          if (OB_FAIL(cids.push_back(col_item->base_cid_))) {
          }
        }
      }
    }
  }
  return ret;
}

// mysql insertable view:
// 1. must be inner join
// 2. all join components:
//    - must be view
//    - can not reference the update table
//    - pass uv_check_basic
int ObResolverUtils::uv_mysql_insertable_join(const TableItem &table_item, const uint64_t base_tid, bool &insertable)
{
  int ret = OB_SUCCESS;
  if (table_item.is_generated_table() && NULL != table_item.ref_query_) {
    OZ(check_stack_overflow());
    FOREACH_CNT_X(join, table_item.ref_query_->get_joined_tables(), OB_SUCC(ret) && insertable) {
      if (OB_ISNULL(*join)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (!(*join)->is_inner_join()) {
        insertable = false;
      }
    }

    FOREACH_CNT_X(it, table_item.ref_query_->get_table_items(), OB_SUCC(ret) && insertable) {
      const TableItem *item = *it;
      if (OB_ISNULL(item)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (item->is_basic_table()) {
        if (table_item.view_base_item_ != item && item->ref_id_ == base_tid) {
          insertable = false;
        }
      } else if (item->is_generated_table()) {
        if (OB_ISNULL(item->ref_query_)) {
          ret = OB_ERR_UNEXPECTED;
        }

        if (OB_SUCC(ret) && insertable) {
          if (!item->is_view_table_) {
            insertable = false;
          }
        }

        if (OB_SUCC(ret) && insertable && item != table_item.view_base_item_) {
          bool ref = false;
          if (OB_FAIL(check_table_referred(*item->ref_query_, base_tid, ref))) {
          } else if (ref) {
            insertable = false;
          }
        }

        if (OB_SUCC(ret) && insertable) {
          const bool is_insert = true;
          int tmp_ret = uv_check_basic(*item->ref_query_, is_insert);
          if (OB_SUCCESS != tmp_ret) {
            if (tmp_ret == OB_ERR_NON_INSERTABLE_TABLE) {
              insertable = false;
            } else {
              ret = tmp_ret;
            }
          }
        }

        if (OB_SUCC(ret) && insertable) {
          if (OB_FAIL(uv_mysql_insertable_join(*item, base_tid, insertable))) {
          }
        }
      }
    } // end FOREACH
  }
  return ret;
}


// 1. need to be updatable view in mysql mode.
// 2. no subquery in conditions.
// 3. only one basic table.
int ObResolverUtils::view_with_check_option_allowed(const ObSelectStmt *stmt,
                                                    bool &with_check_option)
{
  int ret = OB_SUCCESS;
  const ObSelectStmt *select_stmt = stmt;
  const TableItem *table_item = NULL;
  if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (with_check_option || VIEW_CHECK_OPTION_NONE != select_stmt->get_check_option()) {
    with_check_option = true;
    if (OB_FAIL(ObResolverUtils::uv_check_basic(const_cast<ObSelectStmt &>(*select_stmt), false))) {
      ret = OB_ERR_CHECK_OPTION_ON_NONUPDATABLE_VIEW;
    } else if (OB_UNLIKELY(select_stmt->get_table_items().count() > 1)) {
      ret = OB_OP_NOT_ALLOW;
      LOG_USER_ERROR(OB_OP_NOT_ALLOW, "join view with check option");
    } else {
      FOREACH_CNT_X(expr, select_stmt->get_condition_exprs(), OB_SUCC(ret)) {
        if (OB_ISNULL(*expr)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_UNLIKELY((*expr)->has_flag(CNT_SUB_QUERY))) {
          ret = OB_OP_NOT_ALLOW;
          LOG_USER_ERROR(OB_OP_NOT_ALLOW, "view with subquery in condition with check option");
        }
      }
    }
  }
  if (OB_SUCC(ret)) {
    if (select_stmt->is_set_stmt()) {
      const bool tmp_with_check_option = with_check_option;
      FOREACH_CNT_X(set_query, select_stmt->get_set_query(), OB_SUCC(ret)) {
        bool sub_with_check_option = tmp_with_check_option;
        if (OB_ISNULL(*set_query)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(view_with_check_option_allowed(*set_query, sub_with_check_option))) {
        } else {
          with_check_option |= sub_with_check_option;
        }
      }
    } else {
      const bool tmp_with_check_option = with_check_option;
      FOREACH_CNT_X(table_item, select_stmt->get_table_items(), OB_SUCC(ret)) {
        bool sub_with_check_option = tmp_with_check_option;
        if (OB_ISNULL(*table_item)) {
          ret = OB_ERR_UNEXPECTED;
        } else if ((*table_item)->is_generated_table()) {
          if (OB_FAIL(view_with_check_option_allowed((*table_item)->ref_query_, sub_with_check_option))) {
          } else {
            with_check_option |= sub_with_check_option;
          }
        }
      }
    }
  }
  return ret;
}

ObString ObResolverUtils::get_stmt_type_string(stmt::StmtType stmt_type)
{
  return ((stmt::T_NONE <= stmt_type && stmt_type <= stmt::T_MAX) ?
          stmt_type_string[stmt::get_stmt_type_idx(stmt_type)] : ObString::make_empty_string());
}

int ObResolverUtils::check_duplicated_column(ObSelectStmt &select_stmt,
                                             bool can_skip/*default false*/)
{
  int ret = OB_SUCCESS;
  /*
   * Generated tables in sel/upd/del statements may contain duplicate columns
   * when the outer query does not reference those duplicate columns. Column
   * checking detects whether outer references are duplicate; when duplicate
   * columns are skipped here, relevant plan cache constraints still need to be
   * added.
   */
  if (!can_skip) {
    for (int64_t i = 1; OB_SUCC(ret) && i < select_stmt.get_select_item_size(); i++) {
      for (int64_t j = 0; OB_SUCC(ret) && j < i; ++j) {
        if (ObCharset::case_insensitive_equal(select_stmt.get_select_item(i).alias_name_,
                                              select_stmt.get_select_item(j).alias_name_)) {
          ret = OB_ERR_COLUMN_DUPLICATE;
          LOG_USER_ERROR(OB_ERR_COLUMN_DUPLICATE,
                          select_stmt.get_select_item(i).alias_name_.length(),
                          select_stmt.get_select_item(i).alias_name_.ptr());
          break;
        }
      }
    }
  }

  // mark all need_check_dup_name_ if neccessary
  for (int64_t i = 0; OB_SUCC(ret) && i < select_stmt.get_select_item_size(); i++) {
    if (select_stmt.get_select_item(i).is_real_alias_
        || 0 == select_stmt.get_select_item(i).paramed_alias_name_.length()
        || select_stmt.get_select_item(i).need_check_dup_name_) {
      // do nothing
    } else {
      for (int64_t j = i + 1; OB_SUCC(ret) && j < select_stmt.get_select_item_size(); j++) {
        if (select_stmt.get_select_item(i).is_real_alias_
            || 0 == select_stmt.get_select_item(i).paramed_alias_name_.length()
            || select_stmt.get_select_item(j).need_check_dup_name_) {
          // do nothing
        } else if (ObCharset::case_insensitive_equal(
                                              select_stmt.get_select_item(i).paramed_alias_name_,
                                              select_stmt.get_select_item(j).paramed_alias_name_)) {
          select_stmt.get_select_item(i).need_check_dup_name_ = true;
          select_stmt.get_select_item(j).need_check_dup_name_ = true;
        }
      }
    }
  }
  return ret;
}


// Submit a product behavior change request before modifying the whitelist.
static const char * const server_secure_path_allowlist[] = {
  "log/alert"
};

int ObResolverUtils::check_secure_path(const common::ObString &secure_file_priv, const common::ObString &full_path)
{
  int ret = OB_SUCCESS;

  const char *access_denied_notice_message =
    "Access denied, please set suitable variable 'secure-file-priv' first, such as: SET GLOBAL secure_file_priv = '/'";

  if (secure_file_priv.empty() || 0 == secure_file_priv.case_compare(N_NULL)) {
    ret = OB_ERR_NO_PRIVILEGE;
  } else if (OB_UNLIKELY(secure_file_priv.length() >= DEFAULT_BUF_LENGTH)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    char buf[DEFAULT_BUF_LENGTH] = { 0 };
    MEMCPY(buf, secure_file_priv.ptr(), secure_file_priv.length());

    bool is_directory = false;
    if (OB_SUCCESS != path_operations::is_directory(buf, is_directory) || !is_directory) {
      ret = OB_ERR_NO_PRIVILEGE;
    } else {
      MEMSET(buf, 0, sizeof(buf));
      const char *real_secure_file = buf;
      ObCStringHelper helper;
      if (OB_SUCCESS != path_operations::resolve_path(helper.convert(secure_file_priv), buf, sizeof(buf))) {
        ret = OB_ERR_NO_PRIVILEGE;
      } else {
        ObString secure_file_priv_tmp(real_secure_file);
        const int64_t pos = secure_file_priv_tmp.length();
#ifdef _WIN32
        // Windows: _fullpath() normalizes to drive-rooted paths using '\' as
        // the separator (e.g. "C:\", "C:\obdata"). The filesystem is also
        // case-insensitive by default, so use a case-insensitive prefix match
        // and accept either '\' or '/' as the boundary separator.
        const bool is_fs_root =
            (secure_file_priv_tmp.length() == 3
             && secure_file_priv_tmp.ptr()[1] == ':'
             && (secure_file_priv_tmp.ptr()[2] == '\\'
                 || secure_file_priv_tmp.ptr()[2] == '/'));
        const bool prefix_ok = full_path.prefix_match_ci(secure_file_priv_tmp);
        const bool boundary_ok =
            (full_path.length() > secure_file_priv_tmp.length()
             && (full_path[pos] == '\\' || full_path[pos] == '/'));
#else
        const bool is_fs_root = (secure_file_priv_tmp == "/");
        const bool prefix_ok = full_path.prefix_match(secure_file_priv_tmp);
        const bool boundary_ok =
            (full_path.length() > secure_file_priv_tmp.length()
             && full_path[pos] == '/');
#endif
        if (full_path.length() < secure_file_priv_tmp.length()) {
          ret = OB_ERR_NO_PRIVILEGE;
        } else if (!prefix_ok) {
          ret = OB_ERR_NO_PRIVILEGE;
        } else if (full_path.length() > secure_file_priv_tmp.length()
                   && !is_fs_root && !boundary_ok) {
          ret = OB_ERR_NO_PRIVILEGE;
        }
      }
    }
  }
  if (OB_ERR_NO_PRIVILEGE == ret) {
    char buf[DEFAULT_BUF_LENGTH] = { 0 };
    const int list_size = ARRAYSIZEOF(server_secure_path_allowlist);
    for (int i = 0; OB_ERR_NO_PRIVILEGE == ret && i < list_size; i++) {
      const char * const secure_file_path = server_secure_path_allowlist[i];
      bool is_directory = false;
      if (OB_SUCCESS != path_operations::is_directory(secure_file_path, is_directory) || !is_directory) {
        // continue
      } else {
        MEMSET(buf, 0, sizeof(buf));
        const char *real_secure_file = buf;
        if (OB_SUCCESS != path_operations::resolve_path(secure_file_path, buf, sizeof(buf))) {
          // continue
        } else {
          ObString secure_file_path_tmp(real_secure_file);
          const int64_t pos = secure_file_path_tmp.length();
#ifdef _WIN32
          // See the symmetric comment in the secure_file_priv branch above.
          const bool is_fs_root =
              (secure_file_path_tmp.length() == 3
               && secure_file_path_tmp.ptr()[1] == ':'
               && (secure_file_path_tmp.ptr()[2] == '\\'
                   || secure_file_path_tmp.ptr()[2] == '/'));
          const bool prefix_ok = full_path.prefix_match_ci(secure_file_path_tmp);
          const bool boundary_ok =
              (full_path.length() > secure_file_path_tmp.length()
               && (full_path[pos] == '\\' || full_path[pos] == '/'));
#else
          const bool is_fs_root = (secure_file_path_tmp == "/");
          const bool prefix_ok = full_path.prefix_match(secure_file_path_tmp);
          const bool boundary_ok =
              (full_path.length() > secure_file_path_tmp.length()
               && full_path[pos] == '/');
#endif
          if (full_path.length() < secure_file_path_tmp.length()) {
            // continue
          } else if (!prefix_ok) {
            // continue
          } else if (full_path.length() > secure_file_path_tmp.length()
                    && !is_fs_root && !boundary_ok) {
            // continue
          } else {
            ret = OB_SUCCESS;
            LOG_INFO("server secure-path allowlist matched", K(ret), K(secure_file_path), K(full_path));
          }
        }
      }
    }
  }
  if (OB_ERR_NO_PRIVILEGE == ret) {
    FORWARD_USER_ERROR_MSG(ret, "%s", access_denied_notice_message);
  }

  return ret;
}

int ObResolverUtils::check_whether_assigned(const ObDMLStmt *stmt,
                                            const common::ObIArray<ObAssignment> &assigns,
                                            uint64_t table_id,
                                            uint64_t base_column_id,
                                            bool &exist)
{
  int ret = OB_SUCCESS;
  int64_t N = assigns.count();
  exist = false;
  for (int64_t i = 0; OB_SUCC(ret) && !exist && i < N; ++i) {
    const ObAssignment &as = assigns.at(i);
    const ColumnItem *column_item = nullptr;
    if (OB_ISNULL(as.column_expr_) ||
        OB_ISNULL(column_item = stmt->get_column_item_by_id(as.column_expr_->get_table_id(),
                                                            as.column_expr_->get_column_id()))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (column_item->base_cid_ == base_column_id
        && as.column_expr_->get_table_id() == table_id) {
      exist = true;
    }
  }
  return ret;
}

// relevant issue :
int ObResolverUtils::prune_check_constraints(const ObIArray<ObAssignment> &assignments,
                                             ObIArray<ObRawExpr*> &check_exprs)
{
  int ret = OB_SUCCESS;
  if (check_exprs.empty()) {
    /*do nothing*/
  } else {
    ObSEArray<ObRawExpr*, 16> tmp_check_exprs;
    if (OB_FAIL(tmp_check_exprs.assign(check_exprs))) {
    } else {
      check_exprs.reset();
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < tmp_check_exprs.count(); ++i) {
      ObRawExpr *&check_expr = tmp_check_exprs.at(i);
      ObSEArray<ObRawExpr*, 16> column_exprs;
      if (OB_ISNULL(check_expr)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(ObRawExprUtils::extract_column_exprs(check_expr, column_exprs))) {
      } else {
        bool need_add_cst_to_stmt = false;
        for (int64_t i = 0; !need_add_cst_to_stmt && i < assignments.count(); ++i) {
          need_add_cst_to_stmt = has_exist_in_array(column_exprs,
                                 static_cast<ObRawExpr *>(assignments.at(i).column_expr_));
        }
        if (need_add_cst_to_stmt &&
            OB_FAIL(check_exprs.push_back(check_expr))) {
        }
      }
    }
  }
  return ret;
}


ColumnItem *ObResolverUtils::find_col_by_base_col_id(ObDMLStmt &stmt,
    const TableItem &table_item, const uint64_t base_column_id, const uint64_t base_table_id)
{
  ColumnItem *item = NULL;
  UNUSED(base_table_id);
  FOREACH_CNT_X(col, stmt.get_column_items(), NULL == item) {
    if (col->table_id_ == table_item.table_id_
        && col->base_cid_ == base_column_id
        && in_updatable_view_path(table_item, *col->expr_)) {
      item = &(*col);
    }
  }
  return item;
}

const ColumnItem *ObResolverUtils::find_col_by_base_col_id(const ObDMLStmt &stmt,
    const uint64_t table_id, const uint64_t base_column_id, const uint64_t base_table_id,
    bool ignore_updatable_check)
{
  const ColumnItem *c = NULL;
  const TableItem *t = stmt.get_table_item_by_id(table_id);
  if (OB_ISNULL(t)) {
    LOG_WARN_RET(OB_ERR_UNEXPECTED, "get table item failed", K(table_id));
  } else {
    c = find_col_by_base_col_id(stmt, *t, base_column_id, base_table_id, ignore_updatable_check);
  }
  return c;
}

const ColumnItem *ObResolverUtils::find_col_by_base_col_id(const ObDMLStmt &stmt,
    const TableItem &table_item, const uint64_t base_column_id, const uint64_t base_table_id,
    bool ignore_updatable_check)
{
  const ColumnItem *item = NULL;
  UNUSED(base_table_id);
  FOREACH_CNT_X(col, stmt.get_column_items(), NULL == item) {
    if (col->table_id_ == table_item.table_id_
        && col->base_cid_ == base_column_id
        && (ignore_updatable_check || in_updatable_view_path(table_item, *col->expr_))) {
      item = &(*col);
    }
  }
  return item;
}

bool ObResolverUtils::in_updatable_view_path(const TableItem &table_item,
                                             const ObColumnRefRawExpr &col)
{
  bool in_path = false;
  if (table_item.table_id_ == col.get_table_id()) {
    if (table_item.is_generated_table() || table_item.is_temp_table()) {
      const int64_t cid = col.get_column_id() - OB_APP_MIN_COLUMN_ID;
      if (NULL != table_item.ref_query_ && NULL != table_item.view_base_item_
          && cid >= 0 && cid < table_item.ref_query_->get_select_item_size()) {
        auto expr = table_item.ref_query_->get_select_item(cid).expr_;
        if (expr->is_column_ref_expr()) {
          in_path = in_updatable_view_path(*table_item.view_base_item_,
              *static_cast<const ObColumnRefRawExpr *>(expr));
        }
      }
    } else {
      in_path = true;
    }
  }
  return in_path;
}

int ObResolverUtils::create_values_table_query(ObSQLSessionInfo *session_info,
                                               ObIAllocator *allocator,
                                               ObRawExprFactory *expr_factory,
                                               ObQueryCtx *query_ctx,
                                               ObSelectStmt *select_stmt,
                                               ObValuesTableDef *table_def,
                                               const ObString &assigned_name)
{
  int ret = OB_SUCCESS;
  TableItem *table_item = NULL;
  ObString alias_name = assigned_name;
  if (OB_ISNULL(session_info) || OB_ISNULL(allocator) || OB_ISNULL(expr_factory) ||
      OB_ISNULL(query_ctx)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(table_item = select_stmt->create_table_item(*allocator))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    LOG_ERROR("create table item failed");
  } else if (alias_name.empty() && OB_FAIL(select_stmt->generate_values_table_name(*allocator, alias_name))) {
  } else {
    table_item->table_id_ = query_ctx->available_tb_id_--;
    table_item->table_name_ = alias_name;
    table_item->alias_name_ = alias_name;
    table_item->type_ = TableItem::VALUES_TABLE;
    table_item->is_view_table_ = false;
    table_item->values_table_def_ = table_def;
    if (OB_FAIL(select_stmt->add_table_item(session_info, table_item))) {
    } else if (OB_FAIL(select_stmt->add_from_item(table_item->table_id_))) {
    }
  }
  if (OB_SUCC(ret)) {
    int64_t column_cnt = table_def->column_cnt_;
    ObIArray<SelectItem> &select_items = select_stmt->get_select_items();
    bool has_select_item = !select_items.empty();
    if (OB_UNLIKELY(table_def->column_types_.count() != column_cnt) ||
        OB_UNLIKELY(has_select_item && select_items.count() != column_cnt)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < column_cnt; ++i) {
        ObColumnRefRawExpr *column_expr = NULL;
        ObString column_name;
        if (OB_FAIL(expr_factory->create_raw_expr(T_REF_COLUMN, column_expr))) {
        } else if (OB_ISNULL(column_expr)) {
          ret = OB_ERR_UNEXPECTED;
          LOG_WARN(("value desc is null"), K(ret));
        } else if (OB_FAIL(column_expr->add_flag(IS_COLUMN))) {
        } else if (OB_FAIL(ob_write_string(*allocator, syntax_text(binding::values_column_name(i)), column_name))) {
        } else {
          column_expr->set_result_type(table_def->column_types_.at(i));
          column_expr->set_ref_id(table_item->table_id_, i + OB_APP_MIN_COLUMN_ID);
          column_expr->set_column_attr(table_item->table_name_, column_name);
          ColumnItem column_item;
          column_item.expr_ = column_expr;
          column_item.table_id_ = column_expr->get_table_id();
          column_item.column_id_ = column_expr->get_column_id();
          column_item.column_name_ = column_expr->get_column_name();
          if (OB_FAIL(select_stmt->add_column_item(column_item))) {
          } else if (has_select_item) {
            SelectItem &select_item = select_items.at(i);
            select_item.expr_ = column_expr;
          } else {
            SelectItem select_item;
            select_item.alias_name_ = column_expr->get_column_name();
            select_item.expr_name_ = column_expr->get_column_name();
            select_item.is_real_alias_ = false;
            select_item.expr_ = column_expr;
            if (OB_FAIL(select_stmt->add_select_item(select_item))) {
            }
          }
        }
      }
    }
  }
  return ret;
}

int64_t ObResolverUtils::get_mysql_max_partition_num()
{
  int64_t max_partition_num = OB_MAX_PARTITION_NUM_MYSQL;

  max_partition_num = config::max_partition_num();

  return max_partition_num;
}

int ObResolverUtils::append_escaped_identifier(ObSqlString &sql, const ObString &name)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(sql.append("`"))) {
  } else if (NULL == memchr(name.ptr(), '`', name.length())) {
    ret = sql.append(name.ptr(), name.length());
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < name.length(); i++) {
      if (name.ptr()[i] == '`') {
        ret = sql.append("``");
      } else {
        ret = sql.append(name.ptr() + i, 1);
      }
    }
  }
  if (OB_SUCC(ret)) {
    ret = sql.append("`");
  }
  if (OB_FAIL(ret)) {
  }
  return ret;
}

int ObResolverUtils::append_qualified_identifier(ObSqlString &sql,
                                                 const ObString &db_name,
                                                 const ObString &object_name)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(append_escaped_identifier(sql, db_name))) {
  } else if (OB_FAIL(sql.append("."))) {
  } else if (OB_FAIL(append_escaped_identifier(sql, object_name))) {
  }
  return ret;
}

}  // namespace sql
}  // namespace oceanbase
