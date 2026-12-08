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

#pragma once

#include "share/schema/ob_column_schema.h"
#include "common/sql_mode/ob_sql_mode.h"

namespace oceanbase {
namespace common {
struct ObObjCastParams;
class ObISrsProvider;
class ObILobReadService;
}
namespace share {
class ObLocalSessionVar;
namespace schema { class ObTableSchema; }
}
namespace sql {
class ObSQLSessionInfo;
class ObSchemaChecker;
class ObRawExpr;
class ObRawExprFactory;
namespace command {
enum class IndexKeyDiagnostic : uint8_t;
enum class IndexNameStatus : uint8_t;
}

class DdlSchemaUtils
{
public:
  static int check_text_length(common::ObCharsetType cs_type, common::ObCollationType co_type,
                               const char *name, common::ObObjType &type,
                               int32_t &length,
                               bool need_rewrite_length,
                               const bool is_byte_length = false);
  static int rewrite_text_length_mysql(common::ObObjType &type, int32_t &length);
  static int check_text_column_length_and_promote(share::schema::ObColumnSchemaV2 &column,
                                                  int64_t table_id,
                                                  const bool is_byte_length = false);
  enum INDEX_KEYNAME {
    NORMAL_KEY = 0,
    UNIQUE_KEY = 1,
    SPATIAL_KEY = 2,
    FTS_KEY = 3,
    MULTI_KEY = 4,
    MULTI_UNIQUE_KEY = 5,
    VEC_KEY = 6,
  };
  static int report_index_key_error(command::IndexKeyDiagnostic diagnostic, const common::ObString &name);
  static int report_index_name_error(command::IndexNameStatus status, const common::ObString &name);
  static int check_and_fill_column_charset_info(
      share::schema::ObColumnSchemaV2 &column,
      const common::ObCharsetType table_charset_type,
      const common::ObCollationType table_collation_type);
  static int check_string_column_length(
      const share::schema::ObColumnSchemaV2 &column,
      const bool is_prepare_stage=false);
  static int check_default_value_length(
      const share::schema::ObColumnSchemaV2 &column,
      common::ObObj &default_value);
  static int cast_default_value(
      ObSQLSessionInfo *session_info,
      common::ObObj &default_value,
      const common::ObTimeZoneInfo *tz_info,
      common::ObIAllocator &allocator,
      share::schema::ObColumnSchemaV2 &column_schema,
      const ObSQLMode sql_mode);
  static int print_expr_to_default_value(ObRawExpr &expr,
                                         share::schema::ObColumnSchemaV2 &column,
                                         ObSchemaChecker *schema_checker,
                                         const common::ObTimeZoneInfo *tz_info);
  static int init_empty_session(const common::ObTimeZoneInfoWrap &tz_info_wrap,
                                const share::ObLocalSessionVar *local_session_var,
                                common::ObIAllocator &allocator,
                                share::schema::ObTableSchema &table_schema,
                                const ObSQLMode sql_mode,
                                ObSchemaChecker *schema_checker,
                                ObSQLSessionInfo &session_info);
  static int resolve_generated_column_expr(
      common::ObString &expr_str,
      common::ObIAllocator &allocator,
      share::schema::ObTableSchema &table_schema,
      common::ObIArray<share::schema::ObColumnSchemaV2 *> &resolved_cols,
      share::schema::ObColumnSchemaV2 &column,
      ObSQLSessionInfo *session_info,
      ObSchemaChecker *schema_checker,
      ObRawExpr *&expr,
      ObRawExprFactory &expr_factory,
      bool coltype_not_defined = false);
  static int check_default_value(
      common::ObObj &default_value,
      const common::ObTimeZoneInfoWrap &tz_info_wrap,
      const share::ObLocalSessionVar *local_session_var,
      common::ObIAllocator &allocator,
      share::schema::ObTableSchema &table_schema,
      share::schema::ObColumnSchemaV2 &column_schema,
      common::ObIArray<common::ObString> &gen_col_expr_arr,
      const ObSQLMode sql_mode,
      ObSchemaChecker *schema_checker,
      common::ObISrsProvider *srs_provider,
      common::ObILobReadService *lob_read_service,
      share::schema::ObColumnSchemaV2 *hidden_col = NULL);
  static int check_default_value(
      common::ObObj &default_value,
      const common::ObTimeZoneInfoWrap &tz_info_wrap,
      const share::ObLocalSessionVar *local_session_var,
      common::ObIAllocator &allocator,
      share::schema::ObTableSchema &table_schema,
      common::ObIArray<share::schema::ObColumnSchemaV2> &resolved_cols,
      share::schema::ObColumnSchemaV2 &column_schema,
      common::ObIArray<common::ObString> &gen_col_expr_arr,
      const ObSQLMode sql_mode,
      ObSQLSessionInfo *session_info,
      ObSchemaChecker *schema_checker,
      common::ObISrsProvider *srs_provider,
      common::ObILobReadService *lob_read_service,
      bool coltype_not_defined = false);
  static int check_default_value(
      common::ObObj &default_value,
      const common::ObTimeZoneInfoWrap &tz_info_wrap,
      common::ObIAllocator &allocator,
      share::schema::ObTableSchema &table_schema,
      common::ObIArray<share::schema::ObColumnSchemaV2 *> &resolved_cols,
      share::schema::ObColumnSchemaV2 &column_schema,
      common::ObIArray<common::ObString> &gen_col_expr_arr,
      const ObSQLMode sql_mode,
      ObSQLSessionInfo *session_info,
      ObSchemaChecker *schema_checker,
      common::ObISrsProvider *srs_provider,
      common::ObILobReadService *lob_read_service,
      bool coltype_not_defined = false);
  static int calc_default_value(
      share::schema::ObColumnSchemaV2 &column_schema,
      common::ObObj &default_value,
      const common::ObTimeZoneInfoWrap &tz_info_wrap,
      common::ObIAllocator &allocator);
  static int adjust_string_column_length_within_max(
      share::schema::ObColumnSchemaV2 &column);
  static int cast_enum_or_set_default_value(
      const share::schema::ObColumnSchemaV2 &column,
      common::ObObjCastParams &params, common::ObObj &def_val);
};
} // namespace sql
} // namespace oceanbase
