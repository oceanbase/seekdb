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

#include "ob_sql_expression.h"
#include "query/engine/expr/ob_item_type_str.h"
#include "sql/engine/ob_exec_context.h"
#include "sql/engine/ob_physical_plan.h"

namespace oceanbase
{
using namespace common;
namespace sql
{
ObSqlExpression::ObSqlExpression(common::ObIAllocator &allocator, int64_t item_count)
    : infix_expr_(allocator, item_count),
      is_pl_mock_default_expr_(false),
      expr_(NULL)
{
}

ObSqlExpression::~ObSqlExpression()
{
  reset();
}

int ObSqlExpression::set_item_count(int64_t count)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(infix_expr_.set_item_count(count))) {
  }
  return ret;
}

int ObSqlExpression::assign(const ObSqlExpression &other)
{
  int ret = OB_SUCCESS;
  if (&other != this) {
    ret = infix_expr_.assign(other.infix_expr_);
  }
  return ret;
}

int ObSqlExpression::add_expr_item(const ObPostExprItem &item, const ObRawExpr *)
{
  int ret = OB_SUCCESS;
  ObInfixExprItem infix_item;
  *static_cast<ObPostExprItem *>(&infix_item) = item;
  if (OB_FAIL(infix_expr_.add_expr_item(infix_item))) {
  } else if (IS_EXPR_OP(item.get_item_type())) {
    int64_t last_expr_idx = infix_expr_.get_exprs().count() - 1;
    infix_expr_.get_exprs().at(last_expr_idx).set_param_idx(static_cast<const ObInfixExprItem *>
                                                              (&item)->get_param_idx());
    infix_expr_.get_exprs().at(last_expr_idx).set_param_num(static_cast<const ObInfixExprItem *>
                                                              (&item)->get_param_num());
  }
  return ret;
}

int ObSqlExpression::generate_idx_for_regexp_ops(int16_t &cur_regexp_op_count)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(infix_expr_.generate_idx_for_regexp_ops(cur_regexp_op_count))) {
  }
  return ret;
}

} // namespace sql
} // namespace oceanbase
