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
#include "sql/resolver/dml/ob_insert_resolver.h"
#include "sql/resolver/dml/ob_select_resolver.h"
#include "sql/resolver/dml/sql_binding_adapter.h"
#include "sql/rewrite/ob_transform_utils.h"
#include "ob_default_value_utils.h"

namespace oceanbase
{
using namespace common;
using namespace share;
using namespace share::schema;
namespace sql
{
ObInsertResolver::ObInsertResolver(ObResolverParams &params)
: ObDelUpdResolver(params),
    row_count_(0),
    sub_select_resolver_(NULL),
    autoinc_col_added_(false),
    row_alias_source_(nullptr)
{
  params.contain_dml_ = true;
}

ObInsertResolver::~ObInsertResolver()
{
  if (NULL != sub_select_resolver_) {
    sub_select_resolver_->~ObSelectResolver();
  }
}

int ObInsertResolver::resolve(const peg::Node &query)
{
  int ret = OB_SUCCESS;
  ObInsertStmt *insert_stmt = NULL;
  if (query.kind() != peg::NodeKind::Insert || OB_ISNULL(session_info_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(insert_stmt = create_stmt<ObInsertStmt>())) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    insert_stmt->set_replace(peg::insert_replace(query));
    session_info_->set_ignore_stmt(peg::query_ignore(query));
    insert_stmt->set_ignore(peg::query_ignore(query));
  }

  // resolve outline data hints first
  if (OB_SUCC(ret)) {
    if (OB_FAIL(resolve_outline_data_hints())) {
    } else if (OB_FAIL(resolve_hints(peg::query_hints(query)))) {
    }
  }

  if (OB_SUCC(ret)) {
    NG_TRACE(resolve_ins_tbl_begin);
    if (OB_FAIL(resolve_insert_clause(query))) {
    }
    NG_TRACE(resolve_ins_tbl_end);
  }

  if (OB_SUCC(ret)) {
    if (insert_stmt->is_ignore() && insert_stmt->has_global_index()) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "ignore with global index");
    } else { /*do nothing*/ }
  }

  if (OB_SUCC(ret)) {
    if (OB_FAIL(insert_stmt->formalize_stmt(session_info_))) {
    } else {
      LOG_DEBUG("check insert table info", K(insert_stmt->get_insert_table_info()));
    }
  }

  if (OB_SUCC(ret)) {
    if (OB_FAIL(check_view_insertable())) {
    }
  }

  return ret;
}

int ObInsertResolver::resolve_insert_clause(const peg::Node &query)
{
  int ret = OB_SUCCESS;
  //resolve insert table reference
  //the target table must be resolved first,
  //insert_stmt appoint that the first table in table_items_ is the target table
  TableItem* table_item = NULL;
  ObInsertStmt *insert_stmt = get_insert_stmt();
  ObSEArray<const ObTableSchema *, 1> schemas;
  const bool allow_views = session_info_ != nullptr && !session_info_->is_table_name_hidden();
  binding::CatalogReader catalog(params_, schemas, true, allow_views);
  binding::StatementBinding bound;
  binding::InsertSelectUpdate source_update{catalog, nullptr, {}, {}};
  if (OB_ISNULL(session_info_) || OB_ISNULL(insert_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(resolve_insert_field(query, catalog, bound, table_item))) {
  } else if (OB_FAIL(resolve_source(query, table_item, bound, catalog, source_update))) {
  } else {
    if (!insert_stmt->get_table_items().empty() &&
        NULL != insert_stmt->get_table_item(0) &&
        (insert_stmt->get_table_item(0)->is_generated_table() ||
         insert_stmt->get_table_item(0)->is_temp_table())) {
      if (OB_FAIL(add_all_column_to_updatable_view(*insert_stmt, *insert_stmt->get_table_item(0)))) {
      } else if (OB_FAIL(view_pullup_special_column_exprs())) {
      } else if (OB_FAIL(view_pullup_part_exprs())) {
      } else { /*do nothing*/ }
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(generate_insert_table_info(*table_item, insert_stmt->get_insert_table_info()))) {
    } else { /*do nothing*/ }
  }

  rust::Slice<const binding::DecimalTarget> decimal_targets;
  if (!bound.insert_source.empty() && bound.insert_source[0].kind == binding::InsertSourceKind::Rows) {
    const auto &targets = bound.insert_source[0].decimal_targets;
    decimal_targets = {targets.data(), targets.size()};
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(generate_autoinc_params(insert_stmt->get_insert_table_info()))) {
  } else if (OB_FAIL(generate_column_conv_function(insert_stmt->get_insert_table_info(), decimal_targets,
                                  table_item->is_view_table_ ? OB_APP_MIN_COLUMN_ID : 0))) {
  } else if (OB_FAIL(replace_gen_col_dependent_col(insert_stmt->get_insert_table_info()))) {
  }

  if (OB_SUCC(ret)) {
    if (!peg::insert_on_duplicate(query).empty() && // resolve assignments
               OB_FAIL(resolve_insert_update_assignment(peg::insert_on_duplicate(query),
                   insert_stmt->get_insert_table_info(), bound, catalog, source_update))) {
    }
  }

  if (OB_SUCC(ret)) {
    if (OB_FAIL(resolve_insert_constraint())) {
    } else { /*do nothing*/ }
  }

  return ret;
}

int ObInsertResolver::add_column_conv_for_diagnosis(ObInsertStmt *insert_stmt,
                                                    ObSelectStmt *select_stmt,
                                                    TableItem* table_item)
{
  int ret = OB_SUCCESS;
  bool is_diagnosis = false;

  if (OB_ISNULL(session_info_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    is_diagnosis = session_info_->is_diagnosis_enabled();
  }

  if (OB_SUCC(ret)) {
    if (is_diagnosis) {
      if (OB_ISNULL(select_stmt)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        ObIArray<SelectItem> &select_items = select_stmt->get_select_items();
        uint64_t table_id = insert_stmt->get_insert_table_info().table_id_;

        if (insert_stmt->get_values_desc().count() != select_items.count()) {
          ret = OB_ERR_UNEXPECTED;
        }
        for (int64_t i = 0; i < insert_stmt->get_values_desc().count() && OB_SUCC(ret); ++i) {
          ColumnItem *column_item = NULL;
          uint64_t column_id = OB_INVALID_ID;
          const ObColumnRefRawExpr *tbl_col = NULL;
          if (OB_ISNULL(tbl_col = insert_stmt->get_values_desc().at(i))) {
            ret = OB_ERR_UNEXPECTED;
          } else if (FALSE_IT(column_id = tbl_col->get_column_id())) {
          } else if (OB_ISNULL(column_item = get_del_upd_stmt()->get_column_item_by_id(table_id,
                                                                                      column_id))) {
            ret = OB_ERR_UNEXPECTED;
          }

          if (OB_SUCC(ret)) {
            if (OB_FAIL(add_additional_function_according_to_type(
                                              column_item, select_items.at(i).expr_, T_INSERT_SCOPE,
                                              ObObjMeta::is_binary(tbl_col->get_data_type(),
                                                                  tbl_col->get_collation_type())))) {
            }
          }
        }
      }
    } else {
      // do nothing
    }
  }
  return ret;
}
// This function is used to implement values(c1) functionality;
//insert into test values(1,2) on duplicate key update c2 = values(c1);
// Replace values(c1) expression with the result of column_conv()
int ObInsertResolver::process_values_function(ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  ObInsertStmt *insert_stmt = get_insert_stmt();
  if (OB_ISNULL(expr)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(!expr->has_flag(IS_VALUES))
             || OB_UNLIKELY(expr->get_param_count() != 1)) {
    LOG_WARN("invalid expr", K(expr), K(expr->get_param_count()));
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(expr->get_param_expr(0)->get_expr_type() != T_REF_COLUMN)) {
    LOG_WARN("invalid param expr", "type", expr->get_param_expr(0)->get_expr_type());
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(insert_stmt)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("invalid insert stmt", K(ret), K(insert_stmt));
  } else {
    const ObIArray<ObColumnRefRawExpr*>& insert_columns = insert_stmt->get_insert_table_info().column_exprs_;
    ObColumnRefRawExpr *b_expr = static_cast<ObColumnRefRawExpr *>(expr->get_param_expr(0));
    if (OB_ISNULL(b_expr)) {
      LOG_WARN("invalid expr or insert_columns", K(b_expr));
      ret = OB_INVALID_ARGUMENT;
    } else {
      int64_t table_id = insert_stmt->get_insert_table_info().table_id_;
      uint64_t column_id = b_expr->get_column_id();
      ColumnItem *column_item = NULL;
      if (OB_ISNULL(column_item = insert_stmt->get_column_item_by_id(table_id, column_id))) {
        ret = OB_ERR_BAD_FIELD_ERROR;
        ObString scope_name = ObString::make_string(get_scope_name(current_scope_));
        LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, b_expr->get_column_name().length(), b_expr->get_column_name().ptr(),
                       scope_name.length(), scope_name.ptr());
      } else {
        const int64_t N = insert_columns.count();
        int64_t index = OB_INVALID_INDEX;
        ret = OB_ENTRY_NOT_EXIST;
        for (int64_t i = 0; i < N && OB_ENTRY_NOT_EXIST == ret; i++) {
          if (OB_ISNULL(insert_columns.at(i))) {
            ret = OB_ERR_UNEXPECTED;
            LOG_ERROR("invalid insert columns", K(i), K(insert_columns.at(i)));
          } else if (insert_columns.at(i)->get_column_id() == column_id) {
            index = i;
            ret = OB_SUCCESS;
          }
        }
        if (OB_FAIL(ret)) {
          //do nothing
        } else if (OB_UNLIKELY(index == OB_INVALID_INDEX)) {
          ret = OB_ERR_UNEXPECTED;
          LOG_WARN("fail to find column position", K(column_id));
        } else {
          ObRawExpr *value_expr = get_insert_stmt()->get_column_conv_exprs().at(index);
          if (OB_FAIL(add_additional_function_according_to_type(column_item,
                                                                value_expr,
                                                                T_INSERT_SCOPE,
                                                                true))) {
          } else if (value_expr->is_const_expr() &&
                     !ob_is_enum_or_set_type(value_expr->get_data_type())) {
            ObRawExpr* remove_const_expr = NULL;
            if (OB_FAIL(ObRawExprUtils::build_remove_const_expr(*params_.expr_factory_,
                                                                *params_.session_info_,
                                                                value_expr, remove_const_expr))) {
            } else {
              value_expr = remove_const_expr;
            }
          }
          if (OB_FAIL(ret)) {
            //do nothing
          } else if (OB_FAIL(ObRawExprUtils::replace_ref_column(expr, b_expr, value_expr))) {
          } else {
          }
        }
      }
    }
  }
  return ret;
}

//insert into test values(1, c1 + 2);
// This function is used to solve the value acquisition process of c1. First, find the expr 1 corresponding to C1, then convert expr 1 to column_conv(1);
// Convert c1+2 ==> column_conv(1) + 2;
int ObInsertResolver::replace_column_ref(ObArray<ObRawExpr *> &value_row, ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  ObInsertStmt *insert_stmt = get_insert_stmt();
  if (OB_ISNULL(expr) || OB_ISNULL(insert_stmt) || OB_ISNULL(params_.expr_factory_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(allocator_)) {
    ret = OB_ERR_UNEXPECTED;
    OB_LOG(ERROR, "fail to get allocator", K(ret), K_(allocator));
  } else if (expr->get_param_count() > 0) {
    for (int i = 0; OB_SUCC(ret) && i < expr->get_param_count(); i++) {
      if (OB_FAIL(SMART_CALL(replace_column_ref(value_row, expr->get_param_expr(i))))) {
      }
    }
  }
  if (OB_SUCC(ret) && expr->is_column_ref_expr()) {
    int64_t value_index = -1;
    ObIArray<ObColumnRefRawExpr*> &value_desc = insert_stmt->get_values_desc();
    if (value_desc.count() < value_row.count()) {
      ret = OB_ERR_UNEXPECTED;
      LOG_WARN("invalid array size", K(value_row.count()), K(value_desc.count()));
    } else {
      ObColumnRefRawExpr *b_expr = static_cast<ObColumnRefRawExpr*>(expr);
      uint64_t column_id = b_expr->get_column_id();
      ret = OB_ENTRY_NOT_EXIST;
      for(int64_t i = 0; OB_ENTRY_NOT_EXIST == ret && i < value_row.count(); i++) {
        if (value_desc.at(i)->get_column_id() == column_id) {
          value_index = i;
          ret = OB_SUCCESS;
        }
      }
      ColumnItem * column_item = NULL;
      if (OB_ENTRY_NOT_EXIST == ret) {
        if (OB_FAIL(replace_column_to_default(expr))) {
        } else {
        }
      } else if (OB_ISNULL(column_item = insert_stmt->get_column_item_by_id(
                  get_insert_stmt()->get_insert_table_info().table_id_, column_id))) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        ObRawExpr *&value_expr = value_row.at(value_index);
        if (OB_ISNULL(value_expr)) {
          ret = OB_ERR_UNEXPECTED;
          LOG_WARN("fail to get value expr", K(value_index), K(value_expr), K(value_row));
        } else if (OB_FAIL(add_additional_function_according_to_type(column_item,
                                                                     value_expr,
                                                                     T_INSERT_SCOPE,
                                                                     true,
                                                                     true/*in_insert_value_list*/))) {
        }
        if (OB_SUCC(ret)) {
          expr = insert_stmt->get_values_desc().at(value_index);
          if (OB_FAIL(ObRawExprUtils::build_column_conv_expr(*params_.expr_factory_,
                                                             *params_.allocator_,
                                                             *column_item->get_expr(),
                                                             expr,
                                                             session_info_))) {
          } else {
            insert_stmt->set_is_all_const_values(false);
          }
        }
      }
    }
  }
  return ret;
}

int ObInsertResolver::resolve_insert_field(const peg::Node &query, binding::CatalogReader &catalog,
                                            binding::StatementBinding &bound, TableItem *&table_item)
{
  int ret = OB_SUCCESS;
  ObInsertStmt *insert_stmt = get_insert_stmt();
  table_item = NULL;
  CK(OB_NOT_NULL(insert_stmt));
  bool bound_in_rust = false;
  if (OB_SUCC(ret) && binding::is_candidate(query, params_)) {
    OZ(binding::bind(query, params_, false, catalog, bound));
    if (OB_SUCC(ret) && bound.diagnostic.status == binding::BindStatus::Bound) {
      bound_in_rust = true;
      OZ(binding::lower_write_relation(bound, catalog, generate_table_id(),
                                      *insert_stmt, params_, *this, table_item));
    } else if (OB_SUCC(ret) && bound.diagnostic.status != binding::BindStatus::Unsupported) {
      ret = binding::report_error(bound.diagnostic);
    }
  }
  if (OB_SUCC(ret) && !bound_in_rust) {
    const bool old_flag = session_info_->is_table_name_hidden();
    session_info_->set_table_name_hidden(session_info_->get_ddl_info().is_ddl()
                                        && session_info_->get_ddl_info().is_dest_table_hidden());
    OZ(resolve_basic_table(peg::insert_target(query), table_item));
    session_info_->set_table_name_hidden(old_flag);
  }
  OZ(column_namespace_checker_.add_reference_table(table_item));
  if (OB_SUCC(ret)) {
    current_scope_ = T_INSERT_SCOPE;
    OZ (check_need_fired_trigger(table_item));
  }

  if (OB_SUCC(ret)) {
    if (OB_FAIL(generate_insert_table_info(*table_item,
                                           insert_stmt->get_insert_table_info(),
                                           false))) {
    } else { /*do nothing*/ }
  }

  if (OB_SUCC(ret) && bound_in_rust) {
    const bool view = table_item->is_view_table_;
    const ObTableSchema *schema = catalog.table(0);
    CK(view || OB_NOT_NULL(schema));
    for (uint64_t id : bound.write_columns) {
      if (OB_FAIL(ret)) { break; }
      ObRawExpr *expr = nullptr;
      if (view) {
        OZ(lower_derived_column(*table_item, id, expr));
      } else {
        OZ(binding::lower_column(id, *schema, *table_item, *insert_stmt, params_, expr, this));
      }
      OZ(mock_values_column_ref(static_cast<ObColumnRefRawExpr *>(expr)));
    }
    if (view && peg::insert_source(query) != peg::InsertSource::Assignments) {
      OZ(set_insert_view_base(*table_item, insert_stmt->get_insert_table_info(),
                              binding::view_definition(bound, 0)));
    }
  } else if (OB_SUCC(ret) && peg::insert_source(query) != peg::InsertSource::Assignments) {
    OZ(resolve_insert_columns(peg::insert_columns(query), insert_stmt->get_insert_table_info()));
  }

  if (OB_SUCC(ret)) {
    const ObTableSchema *table_schema = NULL;
    OZ(schema_checker_->get_table_schema(
                                         table_item->get_base_table_item().ref_id_,
                                         table_schema));
  }

  OZ(remove_dup_dep_cols_for_heap_table(insert_stmt->get_insert_table_info().part_generated_col_dep_cols_,
                                        insert_stmt->get_values_desc()));

  return ret;
}

int ObInsertResolver::prepare_insert_rows(int64_t row_count, ObInsertTableInfo &table_info)
{
  int ret = OB_SUCCESS;
  auto *stmt = get_insert_stmt();
  CK(OB_NOT_NULL(stmt), OB_NOT_NULL(session_info_), OB_NOT_NULL(stmt->get_query_ctx()));
  OZ(table_info.values_vector_.reserve(row_count * table_info.values_desc_.count()));
  OZ(check_need_match_all_params(table_info.values_desc_, stmt->get_query_ctx()->need_match_all_params_));
  CK(OB_NOT_NULL(stmt->get_table_item_by_id(table_info.table_id_)));
  return ret;
}

int ObInsertResolver::resolve_insert_values(rust::Slice<const peg::Node> rows, bool columns_explicit,
                                            ObInsertTableInfo &table_info)
{
  int ret = OB_SUCCESS;
  ObArray<ObRawExpr *> row;
  ObSEArray<int64_t, 8> column_order;
  int64_t first_width = 0;
  OZ(prepare_insert_rows(rows.size(), table_info));
  OZ(adjust_values_desc_position(table_info, column_order));
  const int64_t width = table_info.values_desc_.count();
  for (size_t i = 0; OB_SUCC(ret) && i < rows.size(); ++i) {
    const auto values = peg::row_elements(rows[i]);
    if (!values.empty() && values.size() != static_cast<size_t>(width)) {
      ret = OB_ERR_COULUMN_VALUE_NOT_MATCH;
      LOG_USER_ERROR(OB_ERR_COULUMN_VALUE_NOT_MATCH, static_cast<int64_t>(i + 1));
    }
    OZ(row.reserve(values.size()));
    for (size_t j = 0; OB_SUCC(ret) && j < values.size(); ++j) {
      const auto &value = values[column_order.at(j)];
      if (value.kind() == peg::NodeKind::Missing) {
        continue;
      }
      const ObColumnRefRawExpr *column = table_info.values_desc_.at(j);
      CK(OB_NOT_NULL(column));
      ObRawExpr *expr = nullptr;
      OZ(resolve_sql_expr(value, expr));
      CK(OB_NOT_NULL(expr));
      bool generated = false;
      if (OB_SUCC(ret) && expr->get_expr_type() != T_DEFAULT) {
        OZ(check_basic_column_generated(column, get_insert_stmt(), generated));
        if (OB_SUCC(ret) && generated) {
          ret = OB_NON_DEFAULT_VALUE_FOR_GENERATED_COLUMN;
          const auto *item = get_insert_stmt()->get_column_item_by_id(table_info.table_id_,
                                                                       column->get_column_id());
          if (item != nullptr && item->expr_ != nullptr) {
            const ObString &name = item->expr_->get_column_name();
            const ObString &table = item->expr_->get_table_name();
            LOG_USER_ERROR(OB_NON_DEFAULT_VALUE_FOR_GENERATED_COLUMN,
                           name.length(), name.ptr(), table.length(), table.ptr());
          }
        }
      }
      OZ(materialize_insert_value(expr, *column, table_info, row));
    }
    if (i == 0) {
      first_width = row.count();
    }
    if (OB_SUCC(ret)) {
      if (row.count() != first_width || (row.empty() ? columns_explicit : row.count() != width)) {
        ret = OB_ERR_COULUMN_VALUE_NOT_MATCH;
        LOG_USER_ERROR(OB_ERR_COULUMN_VALUE_NOT_MATCH, static_cast<int64_t>(i + 1));
      } else if (row.empty()) {
        OZ(build_row_for_empty_brackets(row, table_info));
      }
    }
    OZ(append(table_info.values_vector_, row));
    row.reset();
  }
  return ret;
}

int ObInsertResolver::materialize_insert_value(ObRawExpr *expr, const ObColumnRefRawExpr &column,
                                               ObInsertTableInfo &table_info, ObArray<ObRawExpr *> &row)
{
  int ret = OB_SUCCESS;
  auto *stmt = get_insert_stmt();
  ObDefaultValueUtils defaults(stmt, &params_, this);
  if (expr->get_expr_type() == T_DEFAULT) {
    auto *item = stmt->get_column_item_by_id(table_info.table_id_, column.get_column_id());
    CK(OB_NOT_NULL(item));
    if (OB_SUCC(ret) && column.is_generated_column()) {
      OZ(copy_schema_expr(*params_.expr_factory_, item->expr_->get_dependant_expr(), expr));
    } else {
      OZ(defaults.resolve_default_expr(*item, expr, T_INSERT_SCOPE));
    }
  }
  OZ(resolve_generated_partition_defaults(table_info));
  if (OB_SUCC(ret) && expr->has_flag(CNT_COLUMN)) {
    OZ(replace_column_ref(row, expr));
  }
  OZ(expr->formalize(session_info_));
  OZ(row.push_back(expr));
  return ret;
}

int ObInsertResolver::resolve_generated_partition_defaults(ObInsertTableInfo &table_info)
{
  int ret = OB_SUCCESS;
  auto *stmt = get_insert_stmt();
  ObDefaultValueUtils defaults(stmt, &params_, this);
  for (const ObColumnRefRawExpr *dependency : table_info.part_generated_col_dep_cols_) {
    if (OB_FAIL(ret)) { break; }
    CK(OB_NOT_NULL(dependency));
    ColumnItem *item = nullptr;
    OX(item = stmt->get_column_item_by_id(dependency->get_table_id(), dependency->get_column_id()));
    CK(OB_NOT_NULL(item));
    if (OB_SUCC(ret) && item->default_value_expr_ == nullptr) {
      OZ(defaults.resolve_default_expr(*item, item->default_value_expr_, T_INSERT_SCOPE));
    }
  }
  return ret;
}

int ObInsertResolver::build_row_for_empty_brackets(ObArray<ObRawExpr*> &value_row,
                                                   ObInsertTableInfo& table_info)
{
  int ret = OB_SUCCESS;
  ObDelUpdStmt *del_upd_stmt = get_del_upd_stmt();
  if (OB_ISNULL(del_upd_stmt)){
    ret = OB_ERR_UNEXPECTED;
  } else {
    ColumnItem *item = NULL;
    ObDefaultValueUtils utils(del_upd_stmt, &params_, static_cast<ObDMLResolver*>(this));
    for (int64_t i = 0; i < table_info.values_desc_.count() && OB_SUCCESS == ret; ++i) {
      ObRawExpr *expr = NULL;
      int64_t column_id = table_info.values_desc_.at(i)->get_column_id();
      if (OB_ISNULL(item = del_upd_stmt->get_column_item_by_id(table_info.table_id_, column_id))) {
        ret = OB_ERR_UNEXPECTED;
        LOG_WARN("fail to get column item", K(column_id));
      } else if (OB_UNLIKELY(item->expr_->is_generated_column())) {
        if (OB_FAIL(copy_schema_expr(*params_.expr_factory_,
                                     item->expr_->get_dependant_expr(),
                                     expr))) {
        } else if (expr->has_flag(CNT_COLUMN)) {
          if (OB_FAIL(replace_column_ref(value_row, expr))) {
          }
        }
        if (OB_SUCC(ret) && OB_FAIL(value_row.push_back(expr))) {
        }
      } else if (item->is_auto_increment()) {
        // insert into t (..) values (); In this scenario, the nextval expression should not be automatically generated, and null should be generated instead
        // Otherwise there will be a problem:
        if (OB_FAIL(ObRawExprUtils::build_null_expr(*params_.expr_factory_, expr))) {
        } else if (OB_FAIL(value_row.push_back(expr))) {
        }
      } else {
        if (OB_FAIL(utils.generate_insert_value(item, expr))) {
        } else if (OB_FAIL(value_row.push_back(expr))) {
        }
      }
    }
  }
  return ret;
}

int ObInsertResolver::resolve_insert_assign(rust::Slice<const peg::Node> assignments,
                                            const binding::StatementBinding &bound,
                                            const binding::CatalogReader &catalog)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObTableAssignment, 2> tables_assign;
  ObInsertStmt *insert_stmt = get_insert_stmt();
  if (OB_ISNULL(insert_stmt)) {
    return OB_ERR_UNEXPECTED;
  } else if (bound.insert_source.empty()
             || bound.insert_source[0].kind != binding::InsertSourceKind::Assignments) {
    OZ(resolve_assignments(assignments, tables_assign, current_scope_));
  } else {
    OZ(resolve_bound_insert_assignments(bound, bound.assignments, bound.insert_source[0].diagnostic,
                                         catalog, tables_assign, current_scope_, binding::view_definition(bound, 0)));
  }

  ObArray<ObRawExpr *> values;
  for (auto &table : tables_assign) {
    if (OB_FAIL(ret)) { break; }
    for (auto &assignment : table.assignments_) {
      if (OB_FAIL(ret)) { break; }
      CK(OB_NOT_NULL(assignment.column_expr_));
      if (OB_SUCC(ret) && assignment.is_duplicated_) {
        ret = OB_ERR_FIELD_SPECIFIED_TWICE;
        ObCStringHelper helper;
        LOG_USER_ERROR(OB_ERR_FIELD_SPECIFIED_TWICE,
                       helper.convert(assignment.column_expr_->get_column_name()));
      }
      OZ(replace_column_to_default(assignment.expr_));
      OZ(assignment.expr_->formalize(session_info_));
      OZ(values.push_back(assignment.expr_));
    }
  }
  auto &table_info = insert_stmt->get_insert_table_info();
  OZ(append(table_info.values_vector_, values));
  OZ(check_need_match_all_params(table_info.values_desc_, insert_stmt->get_query_ctx()->need_match_all_params_));
  OZ(resolve_generated_partition_defaults(table_info));
  return ret;
}

int ObInsertResolver::resolve_bound_insert_assignments(const binding::StatementBinding &bound,
    const rust::Vec<binding::AssignmentBinding> &assignments, const binding::Diagnostic &diagnostic,
    const binding::CatalogReader &catalog, ObIArray<ObTableAssignment> &tables_assign, ObStmtScope scope,
    const binding::StatementBinding *bound_view, const ObIArray<ObRawExpr *> *source_columns)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObColumnRefRawExpr *, 8> columns;
  ObSEArray<ObRawExpr *, 8> values;
  auto *stmt = get_insert_stmt();
  CK(OB_NOT_NULL(stmt));
  OZ(binding::lower_assignments(bound, assignments, catalog, *stmt, params_, *this, columns, values, source_columns));
  for (int64_t i = 0; OB_SUCC(ret) && i < columns.count(); ++i) {
    OZ(prepare_assignment_parameter(*columns.at(i), *values.at(i)));
  }
  if (OB_SUCC(ret) && diagnostic.status != binding::BindStatus::Bound) {
    ret = binding::report_error(diagnostic);
  }
  OZ(apply_assignments(columns, values, tables_assign, scope, &assignments, bound_view));
  return ret;
}

int ObInsertResolver::resolve_source(const peg::Node &query, TableItem *table_item,
                                      const binding::StatementBinding &bound,
                                      const binding::CatalogReader &catalog,
                                      binding::InsertSelectUpdate &update)
{
  int ret = OB_SUCCESS;
  ObInsertStmt *insert_stmt = get_insert_stmt();
  void *select_buffer = nullptr;
  if (OB_ISNULL(insert_stmt) || OB_ISNULL(allocator_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (peg::insert_source(query) == peg::InsertSource::Rows) {
    if (bound.insert_source.empty() || bound.insert_source[0].kind != binding::InsertSourceKind::Rows) {
      OZ(resolve_insert_values(peg::insert_rows(query), !peg::insert_columns(query).empty(),
                               insert_stmt->get_insert_table_info()));
    } else {
      OZ(lower_bound_insert_rows(bound, catalog));
    }
  } else if (peg::insert_source(query) == peg::InsertSource::Assignments) {
    OZ(resolve_insert_assign(peg::insert_assignments(query), bound, catalog));
  } else if (OB_ISNULL(select_buffer = allocator_->alloc(sizeof(ObSelectResolver)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    ObSelectStmt *select_stmt = nullptr;
    sub_select_resolver_ = new(select_buffer) ObSelectResolver(params_);
    sub_select_resolver_->set_current_level(current_level_);
    sub_select_resolver_->set_current_view_level(current_view_level_);
    sub_select_resolver_->set_parent_namespace_resolver(nullptr);
    sub_select_resolver_->set_upper_insert_resolver(this);
    TableItem *sub_select_table = nullptr;
    ObString view_name;
    ObSEArray<ColumnItem, 4> column_items;
    if (peg::insert_source(query) == peg::InsertSource::AliasedRows) {
      const auto &alias_table = peg::insert_row_alias_table(query);
      row_alias_source_ = &peg::table_source(alias_table);
      const auto name = peg::table_alias(alias_table).text();
      OZ(ob_write_string(*allocator_, syntax_text(name), view_name));
    }
    if (bound.diagnostic.status == binding::BindStatus::Bound && !bound.relations.empty()
        && peg::insert_source(query) == peg::InsertSource::Query
        && !peg::insert_on_duplicate(query).empty()
        && (bound.insert_source.empty() || bound.insert_source[0].duplicate_update.empty())) {
      update.syntax = &query;
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(sub_select_resolver_->resolve(
                   peg::insert_query(query), update.syntax == nullptr ? nullptr : &update))) {
    } else if (OB_ISNULL(select_stmt = sub_select_resolver_->get_select_stmt())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!session_info_->get_ddl_info().is_ddl() &&
               !session_info_->get_ddl_info().is_dummy_ddl_for_inner_visibility() &&
               OB_FAIL(check_insert_select_field(*insert_stmt, *select_stmt))) {
    } else if (OB_FAIL(add_column_conv_for_diagnosis(insert_stmt, select_stmt, table_item))) {
    }
    if (OB_SUCC(ret) && has_row_alias()) {
      ObNameCaseMode mode = OB_NAME_CASE_INVALID;
      OZ(session_info_->get_name_case_mode(mode));
      if (OB_SUCC(ret) && (mode == OB_ORIGIN_AND_SENSITIVE
          ? table_item->table_name_ == view_name : table_item->table_name_.case_compare(view_name) == 0)) {
        ret = OB_ERR_NONUNIQ_TABLE;
        LOG_USER_ERROR(OB_ERR_NONUNIQ_TABLE, table_item->table_name_.length(), table_item->table_name_.ptr());
      }
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(resolve_generate_table_item(select_stmt, view_name, sub_select_table))) {
    } else if (OB_FAIL(resolve_all_generated_table_columns(*sub_select_table, column_items))) {
    } else {
      insert_stmt->add_from_item(sub_select_table->table_id_);
    }
  }
  return ret;
}

int ObInsertResolver::check_insert_select_field(ObInsertStmt &insert_stmt,
                                                ObSelectStmt &select_stmt)
{
  int ret = OB_SUCCESS;
  bool is_generated_column = false;
  const ObIArray<ObColumnRefRawExpr*> &values_desc = insert_stmt.get_values_desc();
  TableItem *insert_table = NULL;
  if (OB_ISNULL(insert_table = insert_stmt.get_table_item_by_id(insert_stmt.get_insert_table_info().table_id_))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(session_info_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (values_desc.count() != select_stmt.get_select_item_size()) {
    ret = OB_ERR_COULUMN_VALUE_NOT_MATCH;
    LOG_WARN("column count mismatch", K(values_desc.count()), K(select_stmt.get_select_item_size()));
    LOG_USER_ERROR(OB_ERR_COULUMN_VALUE_NOT_MATCH, 1l);
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < values_desc.count(); ++i) {
    const ObColumnRefRawExpr *value_desc = values_desc.at(i);
    if (OB_ISNULL(value_desc)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ObDMLResolver::check_basic_column_generated(value_desc,
                                                                   &insert_stmt,
                                                                   is_generated_column))) {
    } else if (is_generated_column) {
      if (select_stmt.get_table_size() == 1 &&
          select_stmt.get_table_item(0) != NULL &&
          select_stmt.get_table_item(0)->is_values_table()) {
        //do nothing, already checked in advance.
      } else {
        ret = OB_NON_DEFAULT_VALUE_FOR_GENERATED_COLUMN;
        ColumnItem *orig_col_item = NULL;
        if (NULL != (orig_col_item = insert_stmt.get_column_item_by_id(
            insert_stmt.get_insert_table_info().table_id_, value_desc->get_column_id()))
            && orig_col_item->expr_ != NULL) {
          const ObString &column_name = orig_col_item->expr_->get_column_name();
          const ObString &table_name = orig_col_item->expr_->get_table_name();
          LOG_USER_ERROR(OB_NON_DEFAULT_VALUE_FOR_GENERATED_COLUMN,
                        column_name.length(), column_name.ptr(),
                        table_name.length(), table_name.ptr());
        }
      }
    }

  }
  return ret;
}

int ObInsertResolver::mock_values_column_ref(const ObColumnRefRawExpr *column_ref)
{
  int ret = OB_SUCCESS;
  ObInsertStmt *stmt = get_insert_stmt();
  ObColumnRefRawExpr *value_desc = NULL;
  ObColumnRefRawExpr *base_column_ref = const_cast<ObColumnRefRawExpr*>(column_ref);
  if (OB_ISNULL(column_ref) || OB_ISNULL(stmt) || OB_ISNULL(params_.expr_factory_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    bool found_column = false;
    for (int64_t i = 0; OB_SUCC(ret) && i < stmt->get_values_desc().count(); ++i) {
      if (OB_ISNULL(value_desc = stmt->get_values_desc().at(i))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (column_ref->get_column_id() == value_desc->get_column_id()) {
        found_column = true;
        break;
      }
    }
    if (found_column) {
      //ignore generating new column
    } else if (OB_FAIL(params_.expr_factory_->create_raw_expr(T_REF_COLUMN, value_desc))) {
    } else if (OB_ISNULL(value_desc)) {
      ret = OB_ERR_UNEXPECTED;
      LOG_WARN(("value desc is null"));
    } else {
      if (OB_FAIL(ObTransformUtils::get_base_column(stmt, base_column_ref))) {
        // may be invalid updatable view, will be handled later.
        ret = OB_SUCCESS;
        base_column_ref = const_cast<ObColumnRefRawExpr*>(column_ref);
      }
      value_desc->set_result_type(column_ref->get_result_type());
      value_desc->set_result_flag(column_ref->get_result_flag());
      value_desc->set_column_flags(column_ref->get_column_flags());
      if (base_column_ref != column_ref) {
        if (base_column_ref->is_table_part_key_column()) {
          value_desc->set_table_part_key_column();
        }
        if (base_column_ref->is_table_part_key_org_column()) {
          value_desc->set_table_part_key_org_column();
        }
      }
      value_desc->set_dependant_expr(const_cast<ObRawExpr *>(column_ref->get_dependant_expr()));
      value_desc->set_ref_id(stmt->get_insert_table_info().table_id_, column_ref->get_column_id());
      value_desc->set_column_attr(ObString::make_string(OB_VALUES), column_ref->get_column_name());
      value_desc->set_udt_set_id(column_ref->get_udt_set_id());
      if (OB_SUCC(ret)) {
        if (OB_FAIL(value_desc->add_flag(IS_COLUMN))) {
        } else if (OB_FAIL(stmt->get_values_desc().push_back(value_desc))) {
        } else {/*do nothing*/}
      }
    }
  }
  return ret;
}


int ObInsertResolver::replace_column_to_default(ObRawExpr *&origin)
{
  int ret = OB_SUCCESS;
  ObInsertStmt *insert_stmt = get_insert_stmt();
  if (OB_ISNULL(origin)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    if (T_REF_COLUMN == origin->get_expr_type()) {
      ObColumnRefRawExpr *b_expr = static_cast<ObColumnRefRawExpr*>(origin);
      ColumnItem *column_item = NULL;
      ObDefaultValueUtils utils(insert_stmt, &params_, static_cast<ObDMLResolver*>(this));
      if (OB_ISNULL(column_item = insert_stmt->get_column_item_by_id(
                  insert_stmt->get_insert_table_info().table_id_, b_expr->get_column_id()))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(insert_stmt->get_insert_table_info().column_in_values_vector_.push_back(column_item->expr_))) {
      } else if (OB_FAIL(utils.resolve_column_ref_in_insert(column_item, origin))) {
      }
    } else {
      int64_t N = origin->get_param_count();
      for (int64_t i = 0; OB_SUCC(ret) && i < N; ++i) {
        ObRawExpr *& cur_child = origin->get_param_expr(i);
        if (OB_FAIL(replace_column_to_default(cur_child))) {
        }
      }
    }
  }
  return ret;
}

int ObInsertResolver::resolve_column_ref_expr(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr)
{
  int ret = OB_SUCCESS;
  const bool values_argument = q_name.parents_expr_info_.has_member(IS_VALUES);
  if (has_row_alias() && is_resolve_insert_update_ && !q_name.has_qualifier_
      && q_name.tbl_name_.empty() && q_name.database_name_.empty()) {
    const auto &targets = get_insert_stmt()->get_values_desc();
    bool target_match = false;
    for (int64_t i = 0; !target_match && i < targets.count(); ++i) {
      target_match = targets.at(i)->get_column_name().case_compare(q_name.col_name_) == 0;
    }
    if (values_argument && !target_match) {
      ret = OB_ERR_BAD_FIELD_ERROR;
    } else if (!values_argument && target_match) {
      const auto &source = sub_select_resolver_->get_select_stmt()->get_select_items();
      for (int64_t i = 0; OB_SUCC(ret) && i < source.count(); ++i) {
        if (source.at(i).alias_name_.case_compare(q_name.col_name_) == 0) {
          ret = OB_NON_UNIQ_ERROR;
        }
      }
    }
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(resolve_basic_column_ref(q_name, real_ref_expr))) {
    if ((OB_ERR_BAD_FIELD_ERROR == ret || OB_ERR_COLUMN_NOT_FOUND == ret) && sub_select_resolver_ != NULL
        && !(has_row_alias() && values_argument)) {
      ret = sub_select_resolver_->resolve_column_ref_expr(q_name, real_ref_expr);
      CK(OB_NOT_NULL(real_ref_expr));
      OZ(expose_insert_source_column(*real_ref_expr, real_ref_expr));
    } else {
      // don't print this log as WARN,
      // as it takes lots of CPU cycles when inserting many rows
      // related issue: 
    }
  }
  return ret;
}

int ObInsertResolver::expose_insert_source_column(ObRawExpr &source, ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  auto *select = sub_select_resolver_->get_select_stmt();
  auto *insert = get_insert_stmt();
  CK(OB_NOT_NULL(select), OB_NOT_NULL(insert), source.is_column_ref_expr());
  CK(insert->get_from_item_size() == 1);
  TableItem *view = nullptr;
  OX(view = insert->get_table_item_by_id(insert->get_from_item(0).table_id_));
  CK(OB_NOT_NULL(view));
  int64_t index = 0;
  for (; OB_SUCC(ret) && index < select->get_select_item_size(); ++index) {
    const auto *projected = select->get_select_item(index).expr_;
    CK(OB_NOT_NULL(projected));
    if (projected == &source) { break; }
  }
  if (OB_SUCC(ret) && index == select->get_select_item_size()) {
    // Preserve INSERT width validation by appending this output only during assignment lowering.
    SelectItem item;
    item.expr_ = &source;
    item.expr_name_ = static_cast<ObColumnRefRawExpr &>(source).get_column_name();
    item.alias_name_ = item.expr_name_;
    OZ(select->add_select_item(item));
  }
  ColumnItem *column = nullptr;
  OZ(resolve_generated_table_column_item(*view, ObString(), column, insert, index + OB_APP_MIN_COLUMN_ID));
  CK(OB_NOT_NULL(column));
  OX(expr = column->expr_);
  return ret;
}

int ObInsertResolver::resolve_order_item(const peg::Node &sort_node, OrderItem &order_item)
{
  UNUSED(sort_node);
  UNUSED(order_item);
  return OB_NOT_SUPPORTED;
}

int ObInsertResolver::resolve_insert_update_assignment(rust::Slice<const peg::Node> assignments,
    ObInsertTableInfo &table_info, const binding::StatementBinding &bound, const binding::CatalogReader &catalog,
    const binding::InsertSelectUpdate &source_update)
{
  int ret = OB_SUCCESS;
  ObInsertStmt *insert_stmt = get_insert_stmt();
  if (OB_ISNULL(insert_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (insert_stmt->is_replace()) {
    ret = OB_NOT_SUPPORTED;
    LOG_WARN("REPLACE statement does not support ON DUPLICATE KEY UPDATE clause");
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "REPLACE statement ON DUPLICATE KEY UPDATE clause");
  } else {
    is_resolve_insert_update_ = true;
    ObSEArray<ObTableAssignment, 2> tables_assign;
    const auto *view = binding::view_definition(bound, 0);
    if (source_update.binding.has_value()) {
      const auto &source = *source_update.binding;
      const auto &update = source.insert_source[0].duplicate_update[0];
      OZ(resolve_bound_insert_assignments(source, update.assignments, update.diagnostic,
                                           catalog, tables_assign, T_UPDATE_SCOPE, view, &source_update.columns));
    } else if (bound.insert_source.empty() || bound.insert_source[0].duplicate_update.empty()) {
      OZ(resolve_assignments(assignments, tables_assign, T_UPDATE_SCOPE));
    } else {
      const auto &update = bound.insert_source[0].duplicate_update[0];
      OZ(resolve_bound_insert_assignments(bound, update.assignments, update.diagnostic,
                                           catalog, tables_assign, T_UPDATE_SCOPE, view));
    }
    OZ(resolve_additional_assignments(tables_assign, T_INSERT_SCOPE));
    CK(tables_assign.count() == 1);
    OZ(table_info.assignments_.assign(tables_assign.at(0).assignments_));
    OZ(add_relation_columns(tables_assign));
  }
  return ret;
}

int ObInsertResolver::resolve_insert_constraint()
{
  int ret = OB_SUCCESS;
  ObInsertStmt *insert_stmt = NULL;
  TableItem *table_item = NULL;
  if (OB_ISNULL(insert_stmt = get_insert_stmt()) || OB_ISNULL(session_info_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (session_info_->get_ddl_info().is_ddl() ||
             session_info_->get_ddl_info().is_dummy_ddl_for_inner_visibility()) {
    /*do nothing*/
  } else if (OB_ISNULL(table_item = insert_stmt->get_table_item_by_id(
                       insert_stmt->get_insert_table_info().table_id_))) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObInsertTableInfo &table_info = insert_stmt->get_insert_table_info();
    if (OB_FAIL(resolve_view_check_exprs(table_item->table_id_, table_item, false, table_info.view_check_exprs_))) {
    } else if (OB_FAIL(resolve_check_constraints(table_item, table_info.check_constraint_exprs_))) {
    } else {
      // TODO @yibo remove view check exprs in log_del_upd
      for (uint64_t i = 0; OB_SUCC(ret) && i < table_info.view_check_exprs_.count(); ++i) {
        if (OB_FAIL(replace_column_ref_for_check_constraint(
                      table_info, table_info.view_check_exprs_.at(i)))) {
        }
      }
      const ObIArray<ObColumnRefRawExpr *> &table_columns = table_info.column_exprs_;
      for (uint64_t i = 0; OB_SUCC(ret) && i < table_columns.count(); ++i) {
        ObColumnRefRawExpr *table_column = table_columns.at(i);
        if (OB_ISNULL(table_column)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (table_column->is_strict_json_column() > 0) {   // 0 not json  1 relax json  4 strict json
          for (uint64_t j = 0; OB_SUCC(ret) && j < table_info.values_desc_.count(); ++j) {
            ObColumnRefRawExpr *table_column_desc = table_info.values_desc_.at(j);
            if (table_column_desc->get_column_id() == table_column->get_column_id()) {
              table_column_desc->set_strict_json_column(table_column->is_strict_json_column());
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObInsertResolver::check_view_insertable()
{
  int ret = OB_SUCCESS;
  TableItem *table = NULL;
  ObInsertStmt *stmt = NULL;
  if (OB_ISNULL(stmt = get_insert_stmt())
      || stmt->get_table_items().empty()
      || OB_ISNULL(table = stmt->get_table_item(0))) {
    ret = OB_ERR_UNEXPECTED;
  }
  // uv_check_basic already checked
  if (OB_SUCC(ret) &&
      (table->is_generated_table() || table->is_temp_table())) {
    // check duplicate base column and non column reference column.
    if (OB_SUCC(ret)) {
      bool has_dup_col = false;
      bool has_non_col_ref = false;
      if (OB_FAIL(ObResolverUtils::uv_check_dup_base_col(*table, has_dup_col, has_non_col_ref))) {
      } else {
        if (has_dup_col || has_non_col_ref) {
          ret = OB_ERR_NON_INSERTABLE_TABLE;
        }
      }
    }

    // check all column belong to the insert base table, some columns already checked in
    // resolving assignment, but some columns are missing. e.g.:
    //     create table t1 (c1 int primary key, c2 int);
    //     create table t2 (c3 int primary key, c4 int);
    //     create view v as select * from t1, t2 where c1 = c3;
    //     insert into v (c2) values (1) on duplicate update c2 = c3 + c4;
    if (OB_SUCC(ret)) {
      bool log_error = true;
      ObSEArray<ObRawExpr *, 4> col_exprs;
      ObIArray<ObAssignment>& assignments = stmt->get_insert_table_info().assignments_;
      for (int64_t i = 0; OB_SUCC(ret) && i < assignments.count(); ++i) {
        col_exprs.reuse();
        if (OB_FAIL(ObRawExprUtils::extract_column_exprs(assignments.at(i).expr_, col_exprs))) {
        } else {
          FOREACH_CNT_X(col, col_exprs, OB_SUCC(ret)) {
            auto &column = *static_cast<ObColumnRefRawExpr *>(*col);
            if (OB_FAIL(check_same_base_table(*table, column.get_column_id(), column.get_column_name(),
                                               nullptr, log_error))) {
            }
          }
        }
      }
    }

    // subquery in select list is checked in uv_check_dup_base_col

    // check subquery in where
    if (OB_SUCC(ret)) {
      bool ref_update_table = false;
      if (OB_FAIL(ObResolverUtils::uv_check_where_subquery(*table, ref_update_table))) {
      } else {
        ret = ref_update_table ? OB_ERR_NON_INSERTABLE_TABLE : OB_SUCCESS;
      }
    }

    // check join
    if (OB_SUCC(ret)) {
      bool insertable = true;
      if (OB_FAIL(ObResolverUtils::uv_mysql_insertable_join(*table,
          table->get_base_table_item().ref_id_, insertable))) {
      } else {
        ret = insertable ? ret : OB_ERR_NON_INSERTABLE_TABLE;
      }
    }

    if (ret == OB_ERR_NON_INSERTABLE_TABLE) {
      LOG_USER_ERROR(OB_ERR_NON_INSERTABLE_TABLE,
          table->get_table_name().length(), table->get_table_name().ptr());
    }
  }
  return ret;
}

/**
 *
 * Why do we do this cast?
 * The handling here is similar to that of set operations (e.g., union).
 * The main reason is to align the type of the select item in insert into select with the type of the columns in insert, mainly to be able to
 * form a PK plan for pdml. Different types cannot be used for PKEY.
 *
 */


}  // namespace sql
}  // namespace oceanbase
