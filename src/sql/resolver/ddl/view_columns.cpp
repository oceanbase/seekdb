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
#include "sql/resolver/ddl/view_columns.h"
#include "sql/ddl_schema_utils.h"
#include "sql/resolver/dml/ob_select_stmt.h"
#include "sql/resolver/expr/ob_raw_expr_util.h"
#include "sql/engine/ob_exec_context.h"
#include "common/udt/ob_collection_type.h"
#include "common/enumset/ob_enum_set_meta.h"
#include "share/rc/ob_server_runtime.h"
#include "share/schema/ob_multi_version_schema_service.h"

namespace oceanbase::sql {
using namespace common;
using namespace share::schema;

static int adjust_number_decimal_column_accuracy_within_max(share::schema::ObColumnSchemaV2 &column)
{
  int ret = OB_SUCCESS;
  if (!ob_is_number_or_decimal_int_tc(column.get_data_type())) {
    // do nothing
  } else {
    int16_t ori_scale = column.get_data_scale();
    column.set_data_scale(MIN(OB_MAX_DECIMAL_SCALE, ori_scale));
    int16_t data_precision = column.get_data_precision() - (ori_scale - column.get_data_scale());
    column.set_data_precision(MIN(OB_MAX_DECIMAL_PRECISION, data_precision));
  }
  return ret;
}

int fill_column_with_subschema(const ObRawExpr &expr,
                                              sql::ObSQLSessionInfo &session_info,
                                              share::schema::ObColumnSchemaV2 &column)
{
  int ret = OB_SUCCESS;
  if (column.is_enum_or_set()) {
    const ObEnumSetMeta *enum_set_meta = nullptr;
    if (OB_FAIL(ObRawExprUtils::extract_enum_set_meta(expr.get_result_type(),
                                                      &session_info,
                                                      enum_set_meta))) {
    } else if (OB_ISNULL(enum_set_meta)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(column.set_extended_type_info(*enum_set_meta->get_str_values()))) {
    } else {
      column.set_meta_type(enum_set_meta->get_obj_meta());
      column.set_data_scale(SCALE_UNKNOWN_YET);
      OZ(column.set_extended_type_info(*enum_set_meta->get_str_values()), expr);
    }
  } else if (column.is_collection()) {
    const ObSqlCollectionInfo *coll_info = NULL;
    uint16_t subschema_id = expr.get_result_type().get_subschema_id();
    ObSubSchemaValue value;
    if (OB_FAIL(session_info.get_cur_exec_ctx()->get_sqludt_meta_by_subschema_id(subschema_id, value))) {
    } else if (OB_ISNULL(coll_info = reinterpret_cast<const ObSqlCollectionInfo *>(value.value_))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(column.add_type_info(coll_info->get_def_string()))) {
    }
  }
  return ret;
}

int resolve_default_value_and_expr_from_select_item(const SelectItem &select_item,
                                                                     ColumnItem &column_item,
                                                                     const ObSelectStmt *stmt)
{
  int ret = OB_SUCCESS;
  ObColumnRefRawExpr *column_expr = NULL;
  ColumnItem *tmp_column_item = NULL;
  if (OB_ISNULL(select_item.expr_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (select_item.expr_->is_column_ref_expr()) {
    if (NULL == (column_expr = static_cast<ObColumnRefRawExpr *>(select_item.expr_))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (NULL == (tmp_column_item = stmt->get_column_item_by_id(column_expr->get_table_id(), column_expr->get_column_id()))) {
      ret = OB_ERR_BAD_FIELD_ERROR;
    } else {
      column_item.set_default_value(tmp_column_item->default_value_);
      column_item.set_default_value_expr(tmp_column_item->default_value_expr_);
    }
  } else if (select_item.expr_->is_win_func_expr()) {
    const ObWinFunRawExpr *win_expr = reinterpret_cast<const ObWinFunRawExpr*>(select_item.expr_);
    if (T_WIN_FUN_RANK == win_expr->get_func_type() ||
        T_WIN_FUN_DENSE_RANK == win_expr->get_func_type() ||
        T_WIN_FUN_ROW_NUMBER == win_expr->get_func_type()) {
      ObObj temp_default;
      temp_default.set_uint64(0);
      column_item.set_default_value(temp_default);
    } else if (T_WIN_FUN_CUME_DIST == win_expr->get_func_type() ||
               T_WIN_FUN_PERCENT_RANK == win_expr->get_func_type()) {
      ObObj temp_default;
      temp_default.set_double(0);
      column_item.set_default_value(temp_default);
    } else {
      //do nothing
    }
  } else {
    //do nothing
  }
  return ret;
}

static int resolve_column_default_value(const sql::ObSelectStmt *select_stmt,
                                                       const sql::SelectItem &select_item,
                                                       ObColumnSchemaV2 &column_schema,
                                                       ObIAllocator &alloc,
                                                       ObSQLSessionInfo &session_info)
{
  int ret = OB_SUCCESS;
  ObObj casted_cell;
  ObObj &res_obj = column_schema.get_cur_default_value();
  res_obj.reset();
  UNUSED(session_info);
  const ObObj *res_cell = NULL;
  ColumnItem column_item;
  if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(resolve_default_value_and_expr_from_select_item(select_item, column_item, select_stmt))) {
  } else if (OB_FAIL(ob_write_obj(alloc, column_item.default_value_, res_obj))) {
  } else if (OB_ISNULL(select_item.expr_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (ob_is_enum_or_set_type(column_item.default_value_.get_type())
             || ob_is_collection_sql_type(column_item.default_value_.get_type())) {
    if (OB_FAIL(fill_column_with_subschema(*select_item.expr_, session_info, column_schema))) {
    }
  }
  return ret;
}

static int fill_column_meta_infos(const ObRawExpr &expr,
                                                 const ObCharsetType charset_type,
                                                 const uint64_t table_id,
                                                 sql::ObSQLSessionInfo &session_info,
                                                 ObColumnSchemaV2 &column)
{
  int ret = OB_SUCCESS;
  ObObjMeta column_meta = expr.get_result_type().get_obj_meta();
  column.set_meta_type(column_meta);
  column.set_charset_type(charset_type);
  column.set_collation_type(expr.get_collation_type());
  column.set_accuracy(expr.get_accuracy());
  column.set_zero_fill(expr.get_result_type().has_result_flag(ZEROFILL_FLAG));
  column.set_nullable(expr.get_result_type().is_not_null_for_read() ? false : true);
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(fill_column_with_subschema(expr, session_info, column))) {
  } else if (OB_FAIL(adjust_number_decimal_column_accuracy_within_max(column))) {
  } else if ((column.is_string_type() || column.is_json())
              && (column.get_meta_type().is_lob() || column.get_meta_type().is_json())
              && OB_FAIL(DdlSchemaUtils::check_text_column_length_and_promote(column, table_id, true))) {
  }
  return ret;
}

int add_view_column_infos(ObSelectStmt &select_stmt,
                                           ObTableSchema &table_schema,
                                           ObIAllocator &alloc,
                                           ObSQLSessionInfo &session_info,
                                           const ObIArray<ObString> &column_list,
                                           const ObIArray<ObString> &comment_list)
{
  int ret = OB_SUCCESS;
  ObIArray<SelectItem> &select_items = select_stmt.get_select_items();
  ObColumnSchemaV2 column;
  int64_t cur_column_id = OB_APP_MIN_COLUMN_ID;
  share::schema::ObSchemaGetterGuard schema_guard;
  if (OB_FAIL(GCTX.schema_service_->get_runtime_schema_guard(schema_guard))) {
  } else {
    if ((!column_list.empty() && OB_UNLIKELY(column_list.count() != select_items.count()))
        || (!comment_list.empty() && OB_UNLIKELY(comment_list.count() != select_items.count()))) {
      ret = OB_ERR_VIEW_INVALID;
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < select_items.count(); ++i) {
      const SelectItem &select_item = select_items.at(i);
      const ObRawExpr *expr = select_item.expr_;
      column.reset();
      column.set_column_id(cur_column_id++);
      if (!column_list.empty()) {
        OZ(column.set_column_name(column_list.at(i)));
      } else if (!select_item.alias_name_.empty()) {
        OZ(column.set_column_name(select_item.alias_name_));
      } else {
        OZ(column.set_column_name(select_item.expr_name_));
      }
      if (OB_SUCC(ret) && !comment_list.empty()) {
        OZ(column.set_comment(comment_list.at(i)));
      }

      if (OB_FAIL(ret)) {
      } else if (OB_UNLIKELY(NULL == expr)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(fill_column_meta_infos(*expr,
                                                table_schema.get_charset_type(), 
                                                table_schema.get_table_id(),
                                                session_info,
                                                column))) {
      } else if (OB_FAIL(resolve_column_default_value(&select_stmt, select_item, column, alloc, session_info))) {
      } else if (OB_FAIL(table_schema.add_column(column))) {
      } else {
      }
    }
  }
  return ret;
}
} // namespace oceanbase::sql
