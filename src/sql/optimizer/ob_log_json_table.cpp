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

#define USING_LOG_PREFIX SQL_OPT

#include "sql/optimizer/ob_log_json_table.h"

using namespace oceanbase::common;

namespace oceanbase
{
namespace sql
{


int ObLogJsonTable::generate_access_exprs()
{
  return append_explicit_table_columns(table_id_, access_exprs_);
}

int ObLogJsonTable::allocate_expr_post(ObAllocExprContext &ctx)
{
  return allocate_table_access_exprs_post(access_exprs_, ctx);
}

int ObLogJsonTable::get_op_exprs(ObIArray<ObRawExpr*> &all_exprs)
{
  int ret = OB_SUCCESS;
  const ObDMLStmt *stmt = get_stmt();
  
  if (OB_FAIL(generate_access_exprs())) {
  } else if (OB_FAIL(append(all_exprs, access_exprs_))) {
  } else {
    // add value expr into all exprs
    for (int64_t i = 0; OB_SUCC(ret) && i < value_exprs_.count(); i ++) {
      if (OB_NOT_NULL(value_exprs_.at(i)) && OB_FAIL(all_exprs.push_back(value_exprs_.at(i)))) {
      }
    }
    // add default value into all exprs
    for (int64_t i = 0; OB_SUCC(ret) && i < column_param_default_exprs_.count(); i ++) {
      if (OB_NOT_NULL(column_param_default_exprs_.at(i).default_error_expr_)
          && OB_FAIL(all_exprs.push_back(column_param_default_exprs_.at(i).default_error_expr_))) {
      } else if (OB_NOT_NULL(column_param_default_exprs_.at(i).default_empty_expr_)
          && OB_FAIL(all_exprs.push_back(column_param_default_exprs_.at(i).default_empty_expr_))) {
      }
    }
  } 
  
  if (OB_SUCC(ret) && OB_FAIL(ObLogicalOperator::get_op_exprs(all_exprs))) {
  }

  return ret;
}

int ObLogJsonTable::get_plan_item_info(PlanText &plan_text, 
                                       ObSqlPlanItem &plan_item)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObLogicalOperator::get_plan_item_info(plan_text, plan_item))) {
  } else if (get_value_expr().empty()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    BEGIN_BUF_PRINT;
    const ObIArray<ObRawExpr*> &value =  get_value_expr();
    EXPLAIN_PRINT_EXPRS(value, type);
    END_BUF_PRINT(plan_item.special_predicates_,
                  plan_item.special_predicates_len_);
  }
  if (OB_SUCC(ret)) {
    const ObString &name = get_table_name();
    BUF_PRINT_OB_STR(name.ptr(), 
                     name.length(), 
                     plan_item.object_alias_, 
                     plan_item.object_alias_len_);
    BUF_PRINT_STR("JSON_TABLE",
                  plan_item.object_type_,
                  plan_item.object_type_len_);
  }
  return ret;
}

uint64_t ObLogJsonTable::hash(uint64_t seed) const
{
  seed = do_hash(table_name_, seed);
  seed = ObLogicalOperator::hash(seed);
  return seed;
}

int ObLogJsonTable::set_namespace_arr(ObIArray<ObString> &namespace_arr)
{
  int ret = OB_SUCCESS;
  for (size_t i = 0; OB_SUCC(ret) && i < namespace_arr.count(); i++) {
    if (OB_FAIL(namespace_arr_.push_back(namespace_arr.at(i)))) {
    }
  }
  return ret;
}

int ObLogJsonTable::get_namespace_arr(ObIArray<ObString> &namespace_arr)
{
  int ret = OB_SUCCESS;
  for (size_t i = 0; OB_SUCC(ret) && i < namespace_arr_.count(); i++) {
    if (OB_FAIL(namespace_arr.push_back(namespace_arr_.at(i)))) {
    }
  }
  return ret;
}

int ObLogJsonTable::set_column_param_default_arr(ObIArray<ObColumnDefault> &column_param_default_exprs)
{
  int ret = OB_SUCCESS;
  for (size_t i = 0; OB_SUCC(ret) && i < column_param_default_exprs.count(); i++) {
    if (OB_FAIL(column_param_default_exprs_.push_back(column_param_default_exprs.at(i)))) {
    }
  }
  return ret;
}


ObColumnDefault* ObLogJsonTable::get_column_param_default_val(int64_t index)
{
  ObColumnDefault* val = NULL;
  for (size_t i = 0; i < column_param_default_exprs_.count(); i++) {
    if (index == column_param_default_exprs_.at(i).column_id_) {
      val = &column_param_default_exprs_.at(i);
    }
  }
  return val;
}

} // namespace sql
}// namespace oceanbase
