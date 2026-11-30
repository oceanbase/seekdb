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

#include "sql/optimizer/ob_log_function_table.h"

using namespace oceanbase::common;

namespace oceanbase
{
namespace sql
{

int ObLogFunctionTable::generate_access_exprs()
{
  return append_explicit_table_columns(table_id_, access_exprs_);
}

int ObLogFunctionTable::get_op_exprs(ObIArray<ObRawExpr*> &all_exprs)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(generate_access_exprs())) {
  } else if (OB_FAIL(append(all_exprs, access_exprs_))) {
  } else if (NULL != value_expr_ && OB_FAIL(all_exprs.push_back(value_expr_))) {
  } else if (OB_FAIL(ObLogicalOperator::get_op_exprs(all_exprs))) {
  } else { /*do nothing*/ }

  return ret;
}

int ObLogFunctionTable::allocate_expr_post(ObAllocExprContext &ctx)
{
  return allocate_table_access_exprs_post(access_exprs_, ctx);
}

int ObLogFunctionTable::get_plan_item_info(PlanText &plan_text, 
                                           ObSqlPlanItem &plan_item)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObLogicalOperator::get_plan_item_info(plan_text, plan_item))) {
  } else if (OB_ISNULL(get_value_expr())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    BEGIN_BUF_PRINT;
    const ObRawExpr* value = get_value_expr();
    EXPLAIN_PRINT_EXPR(value, type);
    END_BUF_PRINT(plan_item.special_predicates_,
                  plan_item.special_predicates_len_);
  }
  if (OB_SUCC(ret)) {
    const ObString &name = get_table_name();
    BUF_PRINT_OB_STR(name.ptr(), 
                     name.length(), 
                     plan_item.object_alias_, 
                     plan_item.object_alias_len_);
    BUF_PRINT_STR("FUNCTION TABLE",
                  plan_item.object_type_,
                  plan_item.object_type_len_);
  }
  return ret;
}

uint64_t ObLogFunctionTable::hash(uint64_t seed) const
{
  seed = do_hash(table_name_, seed);
  seed = ObLogicalOperator::hash(seed);
  return seed;
}

int ObLogFunctionTable::is_my_fixed_expr(const ObRawExpr *expr, bool &is_fixed)
{
  is_fixed = ObOptimizerUtil::find_item(access_exprs_, expr);
  return OB_SUCCESS;
}

} // namespace sql
}// namespace oceanbase
