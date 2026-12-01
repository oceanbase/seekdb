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

class VariadicGeneratedColumnExpr : public ObFuncExprOperator
{
public:
  int calc_resultN(common::ObObj &, const common::ObObj *, int64_t,
                   common::ObExprCtx &) const override
  {
    return common::OB_NOT_SUPPORTED;
  }

  common::ObCastMode get_cast_mode() const override { return CM_NULL_ON_WARN; }

protected:
  VariadicGeneratedColumnExpr(common::ObIAllocator &allocator, ObExprOperatorType type, const char *name)
    : ObFuncExprOperator(allocator, type, name, MORE_THAN_ZERO, VALID_FOR_GENERATED_COL, NOT_ROW_DIMENSION)
  {
    need_charset_convert_ = false;
  }

  static int set_checked_eval_func(ObExpr &rt_expr, ObExpr::EvalFunc eval_func)
  {
    OB_ASSERT(rt_expr.arg_cnt_ >= 1 && rt_expr.args_ != nullptr);
    rt_expr.eval_func_ = eval_func;
    return common::OB_SUCCESS;
  }
};

class NullGeneratedColumnExpr : public VariadicGeneratedColumnExpr
{
public:
  int cg_expr(ObExprCGCtx &, const ObRawExpr &, ObExpr &rt_expr) const override
  {
    return set_checked_eval_func(rt_expr, ObExpr::eval_null);
  }

protected:
  using VariadicGeneratedColumnExpr::VariadicGeneratedColumnExpr;
};

class UnsignedCountGeneratedColumnExpr : public NullGeneratedColumnExpr
{
public:
  int calc_result_typeN(ObExprResType &type, ObExprResType *types, int64_t param_num,
                        common::ObExprTypeCtx &) const override
  {
    return calc_unsigned_count_result_type(type, types, param_num);
  }

protected:
  using NullGeneratedColumnExpr::NullGeneratedColumnExpr;
};

}  // namespace sql
}  // namespace oceanbase
