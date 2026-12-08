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
#include "sql/ddl_schema_utils.h"

#include "share/schema/legacy_ddl.h"
#include "data_plane/blocksstable/ob_index_block_util.h"
#include "share/rc/ob_server_runtime.h"
#include "share/schema/ob_table_schema.h"
#include "sql/engine/expr/ob_expr_lob_utils.h"
#include "sql/engine/expr/ob_obj_cast_runtime.h"
#include "sql/resolver/ob_resolver_utils.h"
#include "sql/resolver/ob_schema_checker.h"
#include "sql/rewrite/ob_transform_pre_process.h"
#include "sql/session/ob_local_session_var.h"
#include "sql/sql_text.h"

namespace oceanbase {
using namespace common;
using namespace share;
using namespace share::schema;
namespace sql {

namespace
{
command::LiteralDefaultTarget literal_default_target(const ObColumnSchemaV2 &column)
{
  using Target = command::LiteralDefaultTarget;
  if (column.get_data_type() == ObDecimalIntType) {
    return Target::DecimalInt;
  }
  switch (column.get_data_type_class()) {
    case ObEnumSetTC:
      return Target::EnumOrSet;
    case ObDateTimeTC:
      return Target::DateTime;
    case ObMySQLDateTimeTC:
      return Target::MySqlDateTime;
    case ObTimeTC:
      return Target::Time;
    case ObNumberTC:
      return Target::Number;
    case ObFloatTC:
    case ObDoubleTC:
      return column.get_data_precision() != PRECISION_UNKNOWN_YET && column.get_data_scale() != SCALE_UNKNOWN_YET
          ? Target::SizedReal : Target::Other;
    default:
      return Target::Other;
  }
}
} // namespace

int DdlSchemaUtils::check_text_length(ObCharsetType cs_type,
                                     ObCollationType co_type,
                                     const char *name,
                                     ObObjType &type,
                                     int32_t &length,
                                     bool need_rewrite_length,
                                     const bool is_byte_length/* = false */)
{
  int ret = OB_SUCCESS;
  int64_t mbmaxlen = 0;
  int32_t default_length = ObAccuracy::DDL_DEFAULT_ACCURACY[type].get_length();
  if (!(ob_is_text_tc(type) || ob_is_json_tc(type) || ob_is_geometry_tc(type))
     || CHARSET_INVALID == cs_type || CS_TYPE_INVALID == co_type) {
    ret = OB_ERR_UNEXPECTED;
    SQL_RESV_LOG(ERROR,"column infomation is error", K(cs_type), K(co_type), K(ret));
  } else if (!is_byte_length &&
             OB_FAIL(ObCharset::get_mbmaxlen_by_coll(co_type, mbmaxlen))) {
    ret = OB_ERR_UNEXPECTED;
    SQL_RESV_LOG(WARN, "fail to get mbmaxlen", K(ret), K(co_type));
  } else if (is_byte_length && OB_FALSE_IT(mbmaxlen = 1)) {
  } else if (0 == mbmaxlen) {
    ret = OB_ERR_UNEXPECTED;
    SQL_RESV_LOG(ERROR, "mbmaxlen can not be 0", K(ret), K(co_type), K(mbmaxlen));
  } else if (0 == length) {
    length = default_length;
  } else if (0 > length) {
    ret = OB_ERR_TOO_LONG_COLUMN_LENGTH;
    LOG_USER_ERROR(OB_ERR_TOO_LONG_COLUMN_LENGTH, name,
                   static_cast<int>(ObAccuracy::DDL_DEFAULT_ACCURACY[ObLongTextType].get_length() / mbmaxlen));
    SQL_RESV_LOG(WARN, "fail to check column data length",
                 K(ret), K(length), K(ObAccuracy::DDL_DEFAULT_ACCURACY[ObLongTextType].get_length()), K(mbmaxlen));
  } else {
    // eg. text(128) will be tinytext in mysql, and text(65537) will be mediumtext
    if (ObTextType == type) {
      if (length * mbmaxlen > ObAccuracy::DDL_DEFAULT_ACCURACY[ObLongTextType].get_length()) {
        ret = OB_ERR_TOO_LONG_COLUMN_LENGTH;
        LOG_USER_ERROR(OB_ERR_TOO_LONG_COLUMN_LENGTH, name, static_cast<int>(ObAccuracy::DDL_DEFAULT_ACCURACY[ObLongTextType].get_length() / mbmaxlen));
      } else {
        for (int64_t i = ObTinyTextType; i <= ObLongTextType; ++i) {
          default_length = ObAccuracy::DDL_DEFAULT_ACCURACY[i].get_length();
          if (length * mbmaxlen <= default_length) {
            type = static_cast<ObObjType>(i);
            length = default_length;
            break;
          }
        }
      }//int -> tinytext
    } else if (CS_TYPE_BINARY == co_type && length * mbmaxlen > default_length) {
      ret = OB_ERR_TOO_LONG_COLUMN_LENGTH;
      LOG_USER_ERROR(OB_ERR_TOO_LONG_COLUMN_LENGTH, name, static_cast<int>(default_length / mbmaxlen));
      SQL_RESV_LOG(WARN, "fail to check column data length",
                   K(ret), K(default_length), K(length), K(mbmaxlen));
    } else {
      length = default_length;
    }
  }

  if (OB_SUCC(ret) && need_rewrite_length) {
    if (OB_FAIL(rewrite_text_length_mysql(type, length))) {
    }
  }
  return ret;
}

int DdlSchemaUtils::rewrite_text_length_mysql(ObObjType &type, int32_t &length)
{
  int ret = OB_SUCCESS;
  int32_t max_length = ObAccuracy::MAX_ACCURACY[type].get_length();
  if (length < 0 || length > max_length) {
    ret = OB_ERR_UNEXPECTED;
  } else if (ob_is_text_tc(type) && max_length == length) {
    length = length - 1;
  }
  return ret;
}

int DdlSchemaUtils::check_text_column_length_and_promote(ObColumnSchemaV2 &column,
                                                        int64_t table_id,
                                                        const bool is_byte_length/* = false */)
{
  int ret = OB_SUCCESS;
  bool need_check_length = true;
  ObObjType type = column.get_data_type();
  int32_t length = column.get_data_length();
  if (OB_INVALID_ID != table_id && is_inner_table(table_id)) {
    // inner table don't need to rewrite
    // if table_id == OB_INVALID_ID, this is not inner_table
    need_check_length = false;
  }
  if (OB_FAIL(check_text_length(column.get_charset_type(),
                                column.get_collation_type(),
                                column.get_column_name(),
                                type,
                                length,
                                need_check_length,
                                is_byte_length))) {
  } else {
    column.set_data_type(type);
    column.set_data_length(length);
  }
  return ret;
}

int DdlSchemaUtils::cast_default_value(ObSQLSessionInfo *session_info,
                                      ObObj &default_value,
                                      const ObTimeZoneInfo *tz_info,
                                      ObIAllocator &allocator,
                                      ObColumnSchemaV2 &column_schema,
                                      const ObSQLMode sql_mode)
{
  int ret = OB_SUCCESS;
  const int64_t CUR_TIME = 0;
  using Conversion = command::LiteralDefaultConversion;
  const auto target = literal_default_target(column_schema);
  const auto conversion = command::literal_default_conversion({
      target,
      default_value.is_null(),
      column_schema.get_data_type() == default_value.get_type(),
      column_schema.is_string_type() && default_value.is_string_type()
          && column_schema.get_collation_type() != default_value.get_collation_type(),
      IS_DEFAULT_NOW_OBJ(default_value),
  });

  if (conversion != Conversion::Skip) {
    ObAccuracy res_accuracy;
    const ObDataTypeCastParams dtc_params(tz_info, CS_TYPE_INVALID, CS_TYPE_INVALID, CS_TYPE_UTF8MB4_GENERAL_CI);
    ObCastMode cast_mode = CM_COLUMN_CONVERT;
    if (is_allow_invalid_dates(sql_mode)) {
      cast_mode |= CM_ALLOW_INVALID_DATES;
    }
    if (is_no_zero_date(sql_mode)) {
      cast_mode |= CM_NO_ZERO_DATE;
    }
    if (column_schema.get_meta_type().is_decimal_int()) {
      res_accuracy = column_schema.get_accuracy();
    }
    ObCastCtx cast_ctx(&allocator, &dtc_params, CUR_TIME,
                       cast_mode,
                       column_schema.get_collation_type(), NULL, &res_accuracy);
    ObSqlObjCastRuntime cast_runtime(session_info->get_cur_exec_ctx());
    cast_ctx.runtime_ = &cast_runtime;
    if (conversion == Conversion::EnumOrSet) {
      ret = cast_enum_or_set_default_value(column_schema, cast_ctx, default_value);
    } else if (conversion == Conversion::KeepCurrentTimestamp) {
      ret = column_schema.set_cur_default_value(default_value, column_schema.is_default_expr_v2_column());
    } else if (conversion == Conversion::RejectCurrentTimestamp) {
      ret = OB_INVALID_DEFAULT;
      LOG_USER_ERROR(OB_INVALID_DEFAULT, column_schema.get_column_name_str().length(),
                     column_schema.get_column_name_str().ptr());
    } else {
      const auto obj_type = conversion == Conversion::DecimalInt ? ObNumberType : column_schema.get_data_type();
      if (OB_FAIL(ObObjCaster::to_type(obj_type, cast_ctx, default_value, default_value))) {
      } else if (conversion == Conversion::Number || conversion == Conversion::DecimalInt) {
        number::ObNumber nmb;
        nmb = default_value.get_number();
        if (OB_FAIL(nmb.check_and_round(column_schema.get_data_precision(),
                                        column_schema.get_data_scale()))) {
        }
        if (OB_SUCC(ret)) {
          if (conversion == Conversion::Number) {
            default_value.set_number(column_schema.get_data_type(), nmb);
          } else {
            ObDecimalInt *decint = nullptr;
            int32_t int_bytes = 0;
            const ObScale scale = column_schema.get_data_scale();
            if (OB_ISNULL(cast_ctx.allocator_v2_)) {
              ret = OB_ERR_UNEXPECTED;
            } else if (OB_FAIL(wide::from_number(nmb, *cast_ctx.allocator_v2_, scale, decint, int_bytes))) {
            } else {
              default_value.set_decimal_int(int_bytes, scale, decint);
            }
          }
        }
      } else if (conversion == Conversion::CheckRealAccuracy) {
        const ObObj *res_obj = &default_value;
        const common::ObAccuracy &accuracy = column_schema.get_accuracy();
        if (OB_FAIL(common::obj_accuracy_check(cast_ctx, accuracy,
                            column_schema.get_collation_type(),
                            *res_obj, default_value, res_obj))) {
        }
      }
      if (OB_FAIL(ret)) {
        ret = OB_INVALID_DEFAULT;
        LOG_USER_ERROR(OB_INVALID_DEFAULT, column_schema.get_column_name_str().length(),
                       column_schema.get_column_name_str().ptr());
      }
    }
  }
  if (OB_SUCC(ret) && command::rounds_temporal_default(
          default_value.get_type() == column_schema.get_data_type(), target)) {
    int64_t value = default_value.get_time();
    ObTimeConverter::round_datetime(column_schema.get_data_scale(), value);
    default_value.set_time_value(value);
  }
  return ret;
}

int DdlSchemaUtils::check_default_value_length(const ObColumnSchemaV2 &column,
                                              ObObj &default_value)
{
  int ret = OB_SUCCESS;
  const auto collation = column.get_collation_type();
  bool exceeds_length = false;
  if (column.get_data_type_class() == ObStringTC) {
    ObString text;
    int64_t length = 0;
    if (collation == CS_TYPE_INVALID) {
      ret = OB_ERR_UNEXPECTED;
      SQL_RESV_LOG(ERROR, "invalid default collation", K(ret));
    } else if (!default_value.is_null()) {
      if (OB_FAIL(default_value.get_varchar(text))) {
      } else {
        if (column.get_meta_type().is_char()) {
          const auto padding = ObCharsetUtils::get_const_str(collation, ' ');
          const auto trimmed = command::trimmed_char_default_length(
              {reinterpret_cast<const uint8_t *>(text.ptr()), static_cast<size_t>(text.length())},
              {reinterpret_cast<const uint8_t *>(padding.ptr()), static_cast<size_t>(padding.length())});
          default_value.set_varchar(text.ptr(), static_cast<int32_t>(trimmed));
          text.assign_ptr(text.ptr(), static_cast<int32_t>(trimmed));
        }
        if (text.empty()) {
          default_value.set_varchar("");
        } else {
          length = ObCharset::strlen_char(collation, text.ptr(), text.length());
        }
      }
    }
    if (OB_SUCC(ret) && !command::text_literal_default_fits(length, column.get_data_length())) {
      exceeds_length = true;
      SQL_RESV_LOG(WARN, "Invalid default value: length is larger than data length",
                   "default_value", text, K(length), "data_length", column.get_data_length());
    }
  } else if (column.get_data_type_class() == ObBitTC && !default_value.is_null()
             && !command::bit_literal_default_fits(default_value.get_bit(), column.get_data_precision())) {
    exceeds_length = true;
    SQL_RESV_LOG(WARN, "default value length is larger than column length",
                 K(default_value), K(column.get_data_precision()));
  }
  if (exceeds_length) {
    ret = OB_INVALID_DEFAULT;
    LOG_USER_ERROR(OB_INVALID_DEFAULT, column.get_column_name_str().length(), column.get_column_name_str().ptr());
  }
  return ret;
}

int DdlSchemaUtils::report_index_key_error(command::IndexKeyDiagnostic diagnostic, const ObString &name)
{
  using Diagnostic = command::IndexKeyDiagnostic;
  switch (diagnostic) {
    case Diagnostic::Allowed:
      return OB_SUCCESS;
    case Diagnostic::PrefixType:
      return OB_WRONG_SUB_KEY;
    case Diagnostic::PrefixLength:
      LOG_USER_ERROR(OB_WRONG_SUB_KEY);
      return OB_WRONG_SUB_KEY;
    case Diagnostic::GeneratedPrefix:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "prefix index on generated column");
      return OB_NOT_SUPPORTED;
    case Diagnostic::Collection:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "vector column index but not vector index is");
      return OB_NOT_SUPPORTED;
    case Diagnostic::TooLong:
      LOG_USER_ERROR(OB_ERR_TOO_LONG_KEY_LENGTH, OB_MAX_USER_ROW_KEY_LENGTH);
      return OB_ERR_TOO_LONG_KEY_LENGTH;
    case Diagnostic::WrongColumn:
      LOG_USER_ERROR(OB_ERR_WRONG_KEY_COLUMN, name.length(), name.ptr());
      return OB_ERR_WRONG_KEY_COLUMN;
    case Diagnostic::MissingColumn:
      LOG_USER_ERROR(OB_ERR_KEY_COLUMN_DOES_NOT_EXITS, name.length(), name.ptr());
      return OB_ERR_KEY_COLUMN_DOES_NOT_EXITS;
    case Diagnostic::InvalidColumnId:
      LOG_USER_ERROR(OB_ERR_INVALID_COLUMN_ID, name.length(), name.ptr());
      return OB_ERR_INVALID_COLUMN_ID;
    case Diagnostic::FunctionalLob:
      return OB_ERR_FUNCTIONAL_INDEX_ON_LOB;
    case Diagnostic::FunctionalJson:
      return OB_ERR_FUNCTIONAL_INDEX_ON_JSON_OR_GEOMETRY_FUNCTION;
    case Diagnostic::Json:
      LOG_USER_ERROR(OB_ERR_JSON_USED_AS_KEY, name.length(), name.ptr());
      return OB_ERR_JSON_USED_AS_KEY;
  }
  return OB_ERR_UNEXPECTED;
}

int DdlSchemaUtils::check_string_column_length(const ObColumnSchemaV2 &column, const bool is_prepare_stage)
{
  int ret = OB_SUCCESS;
  if(ObStringTC != column.get_data_type_class()
     || CHARSET_INVALID == column.get_charset_type()
     || CS_TYPE_INVALID == column.get_collation_type()) {
    ret = OB_ERR_UNEXPECTED;
    SQL_RESV_LOG(ERROR,"column infomation is error", K(column), K(ret));
  } else if (ObCharType == column.get_data_type()) {
  /* Compatible with mysql
   * In mysql, char and binary have a maximum length of 255 characters, varchar and varbinary have a maximum length of 65536 bytes
   * varchar(N)&varbinary(N): N represents the number of characters, the upper limit of N depends on the specific character set
   * char(N)&binary(N): N represents the number of characters, the upper limit is 255 characters
   */
    const int64_t max_char_length = OB_MAX_CHAR_LENGTH;
    const int64_t data_len = column.get_data_length();
    if (data_len < 0 || data_len > max_char_length) {
      ret = OB_ERR_TOO_LONG_COLUMN_LENGTH;
      LOG_USER_ERROR(OB_ERR_TOO_LONG_COLUMN_LENGTH, column.get_column_name(), static_cast<int>(max_char_length));
    }
  } else if (ObVarcharType == column.get_data_type()) {
    int64_t mbmaxlen = 0;
    if (OB_FAIL(ObCharset::get_mbmaxlen_by_coll(column.get_collation_type(), mbmaxlen))) {
      ret = OB_ERR_UNEXPECTED;
      SQL_RESV_LOG(WARN, "fail to get mbmaxlen", K(ret), K(column.get_collation_type()));
    } else {
      const int64_t data_len = column.get_data_length();
      if (0 == mbmaxlen){
        ret = OB_ERR_UNEXPECTED;
        SQL_RESV_LOG(ERROR, "mbmaxlen can not be 0", K(ret));
      } else if ((!is_prepare_stage && data_len < 0) ||
          data_len * mbmaxlen > OB_MAX_VARCHAR_LENGTH) {
        ret = OB_ERR_TOO_LONG_COLUMN_LENGTH;
        const uint64_t real_data_length = static_cast<uint64_t>(data_len);
        LOG_USER_ERROR(OB_ERR_TOO_LONG_COLUMN_LENGTH, column.get_column_name(),
            static_cast<int>(OB_MAX_VARCHAR_LENGTH/mbmaxlen));
      }
    }
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int DdlSchemaUtils::check_and_fill_column_charset_info(ObColumnSchemaV2 &column,
                                                      const ObCharsetType table_charset_type,
                                                      const ObCollationType table_collation_type) {
  int ret = OB_SUCCESS;
  ObCharsetType charset_type = CHARSET_INVALID;
  ObCollationType collation_type = CS_TYPE_INVALID;
  if (CHARSET_INVALID == table_charset_type || CS_TYPE_INVALID == table_collation_type) {
    ret = OB_ERR_UNEXPECTED;
    SQL_RESV_LOG(WARN, "invalid column charset info!", K(ret));
  } else {
    charset_type = column.get_charset_type();
    collation_type = column.get_collation_type();
  }
  if (OB_FAIL(ret)) {
    //empty
  } else if (column.is_binary_collation() && CS_TYPE_INVALID == collation_type) {
    if (CHARSET_INVALID == charset_type) {
      column.set_charset_type(table_charset_type);
      column.set_collation_type(ObCharset::get_bin_collation(table_charset_type));
    } else {
      column.set_charset_type(charset_type);
      column.set_collation_type(ObCharset::get_bin_collation(charset_type));
    }
  } else if (CHARSET_INVALID == charset_type && CS_TYPE_INVALID == collation_type) {
    column.set_charset_type(table_charset_type);
    column.set_collation_type(table_collation_type);
  } else if (OB_FAIL(ObCharset::check_and_fill_info(charset_type, collation_type))) {
  } else {
    column.set_charset_type(charset_type);
    column.set_collation_type(collation_type);
  }
  return ret;
}

int DdlSchemaUtils::cast_enum_or_set_default_value(const ObColumnSchemaV2 &column, ObCastCtx &cast_ctx, ObObj &def_val)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!def_val.is_string_type())) {
    ret = OB_INVALID_DEFAULT;
    LOG_USER_ERROR(OB_INVALID_DEFAULT, column.get_column_name_str().length(),
                   column.get_column_name_str().ptr());
  } else if (OB_UNLIKELY(!ob_is_enumset_tc(column.get_data_type()))) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObExpectType expect_type;
    expect_type.set_type(column.get_data_type());
    expect_type.set_collation_type(column.get_collation_type());
    expect_type.set_type_infos(&column.get_extended_type_info());
    if (OB_FAIL(ObObjCaster::to_type(expect_type, cast_ctx, def_val, def_val))) {
      ret = OB_INVALID_DEFAULT;
      LOG_USER_ERROR(OB_INVALID_DEFAULT, column.get_column_name_str().length(),
                     column.get_column_name_str().ptr());
    }
  }

  return ret;
}

int DdlSchemaUtils::print_expr_to_default_value(ObRawExpr &expr,
    share::schema::ObColumnSchemaV2 &column, ObSchemaChecker *schema_checker, const ObTimeZoneInfo *tz_info)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(schema_checker)) {
    ret = OB_ERR_UNEXPECTED;
  }
  HEAP_VAR(char[OB_MAX_DEFAULT_VALUE_LENGTH], expr_str_buf) {
    MEMSET(expr_str_buf, 0, sizeof(expr_str_buf));
    int64_t pos = 0;
    ObString expr_def;
    ObObj default_value;
    ObRawExprPrinter expr_printer(expr_str_buf, OB_MAX_DEFAULT_VALUE_LENGTH, &pos,
                                  schema_checker->get_schema_guard(), tz_info);
    if (OB_FAIL(expr_printer.do_print(&expr, T_NONE_SCOPE, true))) {
    } else if (FALSE_IT(expr_def.assign_ptr(expr_str_buf, static_cast<int32_t>(pos)))) {
    } else if (FALSE_IT(default_value.set_varchar(expr_def))) {
    } else if (FALSE_IT(default_value.set_collation_type(ObCharset::get_system_collation()))) {
    } else if (FALSE_IT(default_value.set_collation_level(CS_LEVEL_COERCIBLE))) {
    } else if (OB_FAIL(column.set_cur_default_value(
                default_value,
                column.is_default_expr_v2_column()))) {
    } else {
    }
  }
  return ret;
}

int DdlSchemaUtils::init_empty_session(const common::ObTimeZoneInfoWrap &tz_info_wrap,
                                      const ObLocalSessionVar *local_session_var,
                                      ObIAllocator &allocator,
                                      ObTableSchema &table_schema,
                                      const ObSQLMode sql_mode,
                                      ObSchemaChecker *schema_checker,
                                      ObSQLSessionInfo &empty_session)
{
  int ret = OB_SUCCESS;
  const ObServerRuntimeSchema *runtime_schema = NULL;
  const ObDatabaseSchema *db_schema = NULL;
  if (OB_ISNULL(schema_checker)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(empty_session.test_init(0, 0, &allocator))) {
  } else if (OB_FAIL(schema_checker->get_schema_guard()->get_server_runtime_info(runtime_schema))) {
  } else if (OB_FAIL(empty_session.init_runtime(runtime_schema->get_runtime_name_str()))) {
  } else if (OB_FAIL(empty_session.load_all_sys_vars(*(schema_checker->get_schema_guard())))) {
  } else if (OB_FAIL(empty_session.load_default_configs_in_pc())) {
  } else if (OB_FAIL(empty_session.set_tz_info_wrap(tz_info_wrap))) {
  } else if (OB_FAIL(schema_checker->get_database_schema(table_schema.get_database_id(), db_schema))) {
  } else if (OB_ISNULL(db_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObSessionDDLInfo ddl_info;
    ddl_info.set_ddl_check_default_value(true);
    empty_session.set_ddl_info(ddl_info);
    empty_session.set_sql_mode(sql_mode);
    empty_session.set_default_database(db_schema->get_database_name_str());
    empty_session.set_database_id(table_schema.get_database_id());
  }
  if (OB_SUCC(ret) && NULL != local_session_var) {
    if (OB_FAIL(ObLocalSessionVarHelper::update_session_vars_with_local(*local_session_var, empty_session))) {
    }
  }
  return ret;
}

int DdlSchemaUtils::resolve_generated_column_expr(ObString &expr_str,
                                       ObIAllocator &allocator,
                                       ObTableSchema &table_schema,
                                       ObIArray<ObColumnSchemaV2 *> &resolved_cols,
                                       ObColumnSchemaV2 &column,
                                       ObSQLSessionInfo *session_info,
                                       ObSchemaChecker *schema_checker,
                                       ObRawExpr *&expr,
                                       ObRawExprFactory &expr_factory,
                                       bool coltype_not_defined)
{
  int ret = OB_SUCCESS;
  ObResolverParams params;
  params.expr_factory_ = &expr_factory;
  params.allocator_ = &allocator;
  params.session_info_ = session_info;
  params.schema_checker_ = schema_checker;
  if (OB_FAIL(ObSQLUtils::convert_sql_text_from_schema_for_resolve(allocator,
                                          session_info->get_dtc_params(), expr_str))) {
  } else if (OB_FAIL(ObResolverUtils::resolve_generated_column_expr(params,
                                                                    expr_str,
                                                                    table_schema,
                                                                    resolved_cols,
                                                                    column,
                                                                    expr,
                                                ObResolverUtils::CHECK_FOR_GENERATED_COLUMN,
                                                                    coltype_not_defined))) {
  }
  return ret;
}

int DdlSchemaUtils::check_default_value(ObObj &default_value,
                                       const common::ObTimeZoneInfoWrap &tz_info_wrap,
                                       const ObLocalSessionVar *local_session_var,
                                       ObIAllocator &allocator,
                                       ObTableSchema &table_schema,
                                       ObColumnSchemaV2 &column,
                                       ObIArray<ObString> &gen_col_expr_arr,
                                       const ObSQLMode sql_mode,
                                       ObSchemaChecker *schema_checker,
                                       common::ObISrsProvider *srs_provider,
                                       common::ObILobReadService *lob_read_service,
                                       share::schema::ObColumnSchemaV2 *hidden_col)
{
  int ret = OB_SUCCESS;
  ObArray<ObColumnSchemaV2 *> dummy_array;
  SMART_VARS_3((sql::ObSQLSessionInfo, empty_session), (ObExecContext, exec_ctx, allocator),
               (ObPhysicalPlanCtx, phy_plan_ctx, allocator)) {
    LinkExecCtxGuard link_guard(empty_session, exec_ctx);
    if (OB_FAIL(init_empty_session(tz_info_wrap,
                                   local_session_var,
                                   allocator,
                                   table_schema,
                                   sql_mode,
                                   schema_checker,
                                   empty_session))) {
    } else if (FALSE_IT(empty_session.set_stmt_type(stmt::T_CREATE_TABLE))) { // set a fake ddl stmt type to specifiy ddl stmt type
    } else if (FALSE_IT(exec_ctx.set_physical_plan_ctx(&phy_plan_ctx))) {
    } else if (FALSE_IT(exec_ctx.set_my_session(&empty_session))) {
    } else if (OB_FAIL(check_default_value(default_value, tz_info_wrap, allocator,
                                          table_schema, dummy_array,column, gen_col_expr_arr, sql_mode,
                                          &empty_session, schema_checker,
                                          srs_provider, lob_read_service))) {
    }
    exec_ctx.set_physical_plan_ctx(NULL);
  }
  return ret;
}

namespace command
{
struct StoredDefaultEvaluator
{
  ObResolverParams &params;
  ObColumnSchemaV2 &column;
  const ObObj &source;
  ObObj &value;
  const ObDataTypeCastParams &cast_parameters;
  ObCastCtx &cast_context;
  const ObTimeZoneInfo *time_zone;
  ObExecContext *execution = nullptr;
  ObRawExpr *expression = nullptr;
  ObObj cast_value;
  const ObObj *checked_value = nullptr;
  ObAccuracy result_accuracy = column.get_accuracy();
};

int32_t bind_stored_default_source(StoredDefaultEvaluator &evaluator, bool convert_schema_text) noexcept
{
  int ret = OB_SUCCESS;
  ObString text;
  if (OB_FAIL(evaluator.source.get_string(text))) {
  } else if (convert_schema_text && OB_FAIL(ObSQLUtils::convert_sql_text_from_schema_for_resolve(
                 *evaluator.params.allocator_, evaluator.cast_parameters, text))) {
  } else {
    ret = ObResolverUtils::resolve_default_expr_v2_column_expr(
        evaluator.params, text, evaluator.column, evaluator.expression);
  }
  return ret;
}

int32_t transform_stored_default(StoredDefaultEvaluator &evaluator) noexcept
{
  bool transformed = false;
  return ObTransformPreProcess::transform_expr(*evaluator.params.expr_factory_,
      *evaluator.params.session_info_, evaluator.expression, transformed);
}

int32_t evaluate_stored_default_value(StoredDefaultEvaluator &evaluator) noexcept
{
  return ObSQLUtils::calc_simple_expr_without_row(evaluator.params.session_info_, evaluator.expression,
      evaluator.value, evaluator.params.param_list_, *evaluator.params.allocator_);
}

int32_t cast_stored_default_value(
    StoredDefaultEvaluator &evaluator, StoredDefaultCast target, bool validate) noexcept
{
  int ret = OB_SUCCESS;
  if (validate || target == StoredDefaultCast::Scalar) {
    evaluator.cast_context.res_accuracy_ = &evaluator.result_accuracy;
  }
  switch (target) {
    case StoredDefaultCast::EnumOrSet:
      if (OB_FAIL(DdlSchemaUtils::cast_enum_or_set_default_value(
              evaluator.column, evaluator.cast_context, evaluator.value))) {
      } else if (validate) {
        evaluator.checked_value = &evaluator.value;
      } else {
        evaluator.cast_value = evaluator.value;
      }
      break;
    case StoredDefaultCast::Scalar:
      // Validation can inspect a borrowed result. Materialization needs its own ObObj.
      if (validate) {
        ret = ObObjCaster::to_type(evaluator.column.get_data_type(), evaluator.cast_context,
            evaluator.value, evaluator.cast_value, evaluator.checked_value);
      } else {
        ret = ObObjCaster::to_type(evaluator.column.get_data_type(), evaluator.cast_context,
            evaluator.value, evaluator.cast_value);
      }
      break;
    default:
      ret = OB_ERR_UNEXPECTED;
      break;
  }
  return ret;
}

int32_t validate_stored_default_assignment(StoredDefaultEvaluator &evaluator) noexcept
{
  int ret = OB_SUCCESS;
  const auto collation = evaluator.column.get_collation_type();
  if (OB_ISNULL(evaluator.checked_value)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(obj_collation_check(evaluator.cast_context, true, collation,
                 *const_cast<ObObj *>(evaluator.checked_value)))) {
  } else {
    ret = obj_accuracy_check(evaluator.cast_context, evaluator.column.get_accuracy(), collation,
        *evaluator.checked_value, evaluator.cast_value, evaluator.checked_value);
  }
  return ret;
}

bool stored_default_source_is_empty(const StoredDefaultEvaluator &evaluator) noexcept
{
  return 0 == evaluator.source.get_string().compare("''");
}

int32_t store_stored_default_expression(StoredDefaultEvaluator &evaluator, bool empty_literal) noexcept
{
  if (empty_literal) {
    ObObj literal;
    literal.set_varchar(evaluator.source.get_string());
    literal.set_collation_type(ObCharset::get_system_collation());
    return evaluator.column.set_cur_default_value(literal, evaluator.column.is_default_expr_v2_column());
  }
  return DdlSchemaUtils::print_expr_to_default_value(
      *evaluator.expression, evaluator.column, evaluator.params.schema_checker_, evaluator.time_zone);
}

int32_t publish_stored_default_value(StoredDefaultEvaluator &evaluator) noexcept
{
  int ret = OB_SUCCESS;
  if (evaluator.cast_value.has_lob_header()) {
    ObString contents;
    if (OB_FAIL(ObTextStringHelper::read_real_string_data(
            *evaluator.execution, evaluator.params.allocator_, evaluator.cast_value, contents))) {
    } else {
      evaluator.cast_value.set_string(evaluator.cast_value.get_type(), contents);
      evaluator.cast_value.set_inrow();
    }
  }
  evaluator.cast_value.set_scale(evaluator.column.get_data_scale());
  evaluator.value = evaluator.cast_value;
  return ret;
}
} // namespace command

int DdlSchemaUtils::check_default_value(ObObj &default_value,
                                       const common::ObTimeZoneInfoWrap &tz_info_wrap,
                                       ObIAllocator &allocator,
                                       ObTableSchema &table_schema,
                                       ObIArray<ObColumnSchemaV2 *> &resolved_cols,
                                       ObColumnSchemaV2 &column,
                                       ObIArray<ObString> &gen_col_expr_arr,
                                       const ObSQLMode sql_mode,
                                       ObSQLSessionInfo *session_info,
                                       ObSchemaChecker *schema_checker,
                                       common::ObISrsProvider *srs_provider,
                                       common::ObILobReadService *lob_read_service,
                                       bool coltype_not_defined)
{
  int ret = OB_SUCCESS;
  const ObObj input_default_value = default_value;
  if (OB_ISNULL(session_info)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (column.is_generated_column()) {
    ObString expr_str;
    ObRawExpr *expr = NULL;
    ObRawExprFactory expr_factory(allocator);
    if (OB_FAIL(input_default_value.get_string(expr_str))) {
    } else if (OB_FAIL(resolve_generated_column_expr(expr_str, allocator, table_schema, resolved_cols,
            column, session_info, schema_checker, expr, expr_factory, coltype_not_defined))) {
    } else {
      const auto inference = command::generated_result_type(
          !column.get_meta_type().is_null(), expr->get_result_type().is_null());
      switch (inference) {
        case command::GeneratedResultType::KeepDeclared:
          break;
        case command::GeneratedResultType::EmptyVarchar: {
          ObAccuracy accuracy(0);
          accuracy.length_semantics_ = session_info->get_actual_length_semantics();
          column.set_data_type(ObVarcharType);
          column.set_collation_type(session_info->get_local_collation_connection());
          column.set_accuracy(accuracy);
          OZ(adjust_string_column_length_within_max(column));
          break;
        }
        case command::GeneratedResultType::Expression:
          column.set_data_type(expr->get_data_type());
          column.set_collation_type(expr->get_collation_type());
          column.set_accuracy(expr->get_accuracy());
          OZ(adjust_string_column_length_within_max(column));
          break;
      }
    }
  } else if (column.is_default_expr_v2_column()) {
    ObResolverParams params;
    ObRawExprFactory expr_factory(allocator);
    ParamStore empty_param_list((ObWrapperAllocator(allocator)));
    params.expr_factory_ = &expr_factory;
    params.allocator_ = &allocator;
    params.session_info_ = session_info;
    params.param_list_ = &empty_param_list;
    params.schema_checker_ = schema_checker;
    params.srs_provider_ = srs_provider;
    params.lob_read_service_ = lob_read_service;
    ObObj value;
    const auto cast_parameters = session_info->get_dtc_params();
    ObCastCtx cast_context(&allocator, &cast_parameters, CM_NONE, column.get_collation_type());
    session_info->configure_obj_cast(cast_context, srs_provider, lob_read_service);
    command::StoredDefaultEvaluator evaluator{params, column, input_default_value, value,
        cast_parameters, cast_context, tz_info_wrap.get_time_zone_info()};
    ret = command::evaluate_stored_default(evaluator, ob_is_enumset_tc(column.get_data_type()), true);
  } else {
    if (OB_FAIL(cast_default_value(session_info, default_value, tz_info_wrap.get_time_zone_info(),
                                   allocator, column, sql_mode))) {
    } else if (OB_FAIL(check_default_value_length(column, default_value))) {
    } else {
      default_value.set_collation_type(column.get_collation_type());
      LOG_DEBUG("succ to set default value", K(input_default_value), K(default_value), K(column), K(ret), K(lbt()));
    }
  }
  return ret;
}

int DdlSchemaUtils::check_default_value(ObObj &default_value,
                                       const common::ObTimeZoneInfoWrap &tz_info_wrap,
                                       const ObLocalSessionVar *local_session_var,
                                       ObIAllocator &allocator,
                                       ObTableSchema &table_schema,
                                       ObIArray<ObColumnSchemaV2> &resolved_cols,
                                       ObColumnSchemaV2 &column,
                                       ObIArray<ObString> &gen_col_expr_arr,
                                       const ObSQLMode sql_mode,
                                       ObSQLSessionInfo *session_info,
                                       ObSchemaChecker *schema_checker,
                                       common::ObISrsProvider *srs_provider,
                                       common::ObILobReadService *lob_read_service,
                                       bool coltype_not_defined)
{
  int ret = OB_SUCCESS;
  ObArray<ObColumnSchemaV2 *> resolved_col_ptrs;
  for (int64_t i = 0; OB_SUCC(ret) && i < resolved_cols.count(); ++i) {
    OZ (resolved_col_ptrs.push_back(&resolved_cols.at(i)));
  }
  OZ (check_default_value(default_value, tz_info_wrap, allocator, table_schema,
                          resolved_col_ptrs, column, gen_col_expr_arr, sql_mode,
                          session_info, schema_checker, srs_provider,
                          lob_read_service, coltype_not_defined));
  return ret;
}

int DdlSchemaUtils::calc_default_value(share::schema::ObColumnSchemaV2 &column,
                                      common::ObObj &default_value,
                                      const common::ObTimeZoneInfoWrap &tz_info_wrap,
                                      common::ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  if (IS_DEFAULT_NOW_OBJ(default_value)) {
    int64_t cur_time = ObTimeUtility::current_time();
    ObTimeConverter::round_datetime(column.get_data_scale(), cur_time);
    switch (column.get_data_type()) {
      case ObDateTimeType: {
        int64_t dt_value = 0;
        if (OB_FAIL(ObTimeConverter::timestamp_to_datetime(cur_time, tz_info_wrap.get_time_zone_info(), dt_value))) {
        } else {
          ObTimeConverter::round_datetime(column.get_data_scale(), dt_value);
          default_value.set_datetime(dt_value);
        }
        break;
      }
      case ObMySQLDateTimeType: {
        ObMySQLDateTime mdt_value = 0;
        if (OB_FAIL(ObTimeConverter::timestamp_to_mdatetime(cur_time, tz_info_wrap.get_time_zone_info(), mdt_value))) {
        } else {
          ObTimeConverter::round_mdatetime(column.get_data_scale(), mdt_value);
          default_value.set_mysql_datetime(mdt_value);
        }
        break;
      }
      case ObTimestampType: {
        ObTimeConverter::round_datetime(column.get_data_scale(), cur_time);
        default_value.set_timestamp(cur_time);
        break;
      }
      default: {
        ret = OB_ERR_UNEXPECTED;
        break;
      }
    }
  } else if (column.is_default_expr_v2_column()) {
    ObResolverParams params;
    ObRawExprFactory expr_factory(allocator);
    SMART_VARS_3((sql::ObSQLSessionInfo, empty_session), (ObExecContext, exec_ctx, allocator),
                 (ObPhysicalPlanCtx, phy_plan_ctx, allocator)) {
      LinkExecCtxGuard link_guard(empty_session, exec_ctx);
      const ObServerRuntimeSchema *runtime_schema = NULL;
      ObSchemaGetterGuard guard;
      ObSessionDDLInfo ddl_info;
      common::ObILobReadService *lob_read_service = nullptr;
      ddl_info.set_ddl_check_default_value(true);
      ParamStore empty_param_list( (ObWrapperAllocator(allocator)) );
      params.expr_factory_ = &expr_factory;
      params.allocator_ = &allocator;
      params.session_info_ = &empty_session;
      params.param_list_ = &empty_param_list;
      exec_ctx.set_physical_plan_ctx(&phy_plan_ctx);
      if (OB_FAIL(empty_session.test_init(0, 0, &allocator))) {
      } else if (false) {
        ret = OB_NOT_INIT;
      } else if (OB_ISNULL(lob_read_service = ::oceanbase::share::server_service<::oceanbase::common::ObILobReadService>())) {
        ret = OB_NOT_INIT;
      } else if (FALSE_IT(exec_ctx.set_my_session(&empty_session))) {
      } else if (FALSE_IT(exec_ctx.set_lob_read_service(lob_read_service))) {
      } else if (OB_FAIL(GCTX.schema_service_->get_runtime_schema_guard(guard))) {
      } else if (OB_FAIL(guard.get_server_runtime_info(runtime_schema))) {
      } else if (OB_FAIL(empty_session.init_runtime(runtime_schema->get_runtime_name_str()))) {
      } else if (OB_FAIL(empty_session.load_all_sys_vars(guard))) {
      } else if (OB_FAIL(empty_session.load_default_configs_in_pc())) {
      } else if (OB_FAIL(empty_session.set_tz_info_wrap(tz_info_wrap))) {
      } else if (FALSE_IT(empty_session.set_sql_mode(DEFAULT_MYSQL_MODE))) {
      } else if (FALSE_IT(empty_session.set_ddl_info(ddl_info))) {
      } else {
        const auto *time_zone = tz_info_wrap.get_time_zone_info();
        const ObDataTypeCastParams cast_parameters(
            time_zone, CS_TYPE_INVALID, CS_TYPE_INVALID, CS_TYPE_UTF8MB4_GENERAL_CI);
        ObCastCtx cast_context(&allocator, &cast_parameters, CM_NONE, column.get_collation_type());
        command::StoredDefaultEvaluator evaluator{
            params, column, default_value, default_value, cast_parameters, cast_context, time_zone, &exec_ctx};
        ret = command::evaluate_stored_default(evaluator, ob_is_enumset_tc(column.get_data_type()), false);
      }
      exec_ctx.set_physical_plan_ctx(NULL);
    }
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;

}

int DdlSchemaUtils::adjust_string_column_length_within_max(share::schema::ObColumnSchemaV2 &column)
{
  int ret = OB_SUCCESS;
  // false is always false in seekdb, so this function is a no-op
  return ret;
}

int DdlSchemaUtils::report_index_name_error(command::IndexNameStatus status, const ObString &name)
{
  using Status = command::IndexNameStatus;
  switch (status) {
    case Status::Ok:
      return OB_SUCCESS;
    case Status::Invalid:
      LOG_USER_ERROR(OB_WRONG_NAME_FOR_INDEX, name.length(), name.ptr());
      return OB_WRONG_NAME_FOR_INDEX;
    case Status::TooLong:
      LOG_USER_ERROR(OB_ERR_TOO_LONG_IDENT, name.length(), name.ptr());
      return OB_ERR_TOO_LONG_IDENT;
    case Status::Duplicate:
      LOG_USER_ERROR(OB_ERR_KEY_NAME_DUPLICATE, name.length(), name.ptr());
      return OB_ERR_KEY_NAME_DUPLICATE;
    case Status::Exhausted:
      return OB_SIZE_OVERFLOW;
  }
  return OB_ERR_UNEXPECTED;
}
namespace command
{
uint64_t creation_column_name_hash(rust::Slice<const uint8_t> name) noexcept
{
  return ObColumnNameHashWrapper(syntax_text(name)).hash();
}

bool creation_column_names_equal(rust::Slice<const uint8_t> left, rust::Slice<const uint8_t> right) noexcept
{
  return ObCharset::case_insensitive_equal(syntax_text(left), syntax_text(right));
}

struct SkipIndexColumns
{
  const share::schema::ObTableSchema &schema;
};

SkipIndexColumnFacts read_skip_index_column(const SkipIndexColumns &columns, size_t slot) noexcept
{
  const auto *column = columns.schema.column_begin()[slot];
  SkipIndexColumnFacts facts{};
  if (column != nullptr) {
    const auto attr = column->get_skip_index_attr();
    facts.available = true;
    facts.indexed = attr.has_skip_index();
    if (facts.indexed) {
      const auto type = column->get_meta_type().get_type();
      facts.virtual_generated = column->is_virtual_generated_column();
      facts.forbidden = blocksstable::is_skip_index_black_list_type(type);
      facts.sum = attr.has_sum();
      facts.sum_supported = blocksstable::can_agg_sum(type);
    }
  }
  return facts;
}

SkipIndexSize read_skip_index_size(const SkipIndexColumns &columns, size_t slot) noexcept
{
  const auto &column = *columns.schema.column_begin()[slot];
  int64_t bytes = 0;
  const int ret = blocksstable::ObSkipIndexColMeta::calc_skip_index_maximum_size(
      column.get_skip_index_attr(), column.get_meta_type().get_type(),
      column.get_accuracy().get_precision(), bytes);
  return {ret, static_cast<uint64_t>(bytes)};
}

int validate_table_skip_indexes(const share::schema::ObTableSchema &schema)
{
  const auto check = check_table_skip_indexes(SkipIndexColumns{schema},
      schema.get_column_count(), blocksstable::ObSkipIndexColMeta::SKIP_INDEX_ROW_SIZE_LIMIT);
  switch (check.diagnostic) {
    case SkipIndexDiagnostic::None:
      return check.code;
    case SkipIndexDiagnostic::MissingColumn:
      return OB_ERR_UNEXPECTED;
    case SkipIndexDiagnostic::VirtualColumn:
      LOG_USER_ERROR(OB_ERR_UNEXPECTED, "skip index on virtual generated column");
      return OB_ERR_UNEXPECTED;
    case SkipIndexDiagnostic::InvalidType:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "build skip index on invalid type");
      return OB_NOT_SUPPORTED;
    case SkipIndexDiagnostic::SizeLimit:
      LOG_USER_ERROR(OB_NOT_SUPPORTED,
          "current version of oceanbase has a limitation for skip index size in a single table, too many skip index columns");
      return OB_NOT_SUPPORTED;
    default:
      return OB_ERR_UNEXPECTED;
  }
}
} // namespace command
} // namespace sql
} // namespace oceanbase
