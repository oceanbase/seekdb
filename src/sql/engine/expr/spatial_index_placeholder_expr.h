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

#include "sql/engine/expr/ob_expr_operator.h"

namespace oceanbase
{
namespace sql
{

class SpatialIndexPlaceholderExpr : public ObFuncExprOperator
{
public:
  int calc_result1(common::ObObj &result, const common::ObObj &, common::ObExprCtx &) const override
  {
    result.set_null();
    return common::OB_SUCCESS;
  }

  int cg_expr(ObExprCGCtx &, const ObRawExpr &, ObExpr &rt_expr) const override
  {
    rt_expr.eval_func_ = ObExpr::eval_null;
    return common::OB_SUCCESS;
  }

protected:
  SpatialIndexPlaceholderExpr(common::ObIAllocator &allocator, ObExprOperatorType type, const char *name)
    : ObFuncExprOperator(allocator, type, name, 1, NOT_VALID_FOR_GENERATED_COL, NOT_ROW_DIMENSION)
  {}
};

}  // namespace sql
}  // namespace oceanbase
