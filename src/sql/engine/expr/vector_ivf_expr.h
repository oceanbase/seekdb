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

#include "sql/engine/expr/variadic_generated_column_expr.h"

namespace oceanbase
{
namespace sql
{

class VectorIvfBinaryIdExpr : public VariadicGeneratedColumnExpr
{
public:
  int calc_result_typeN(ObExprResType &type, ObExprResType *, int64_t,
                        common::ObExprTypeCtx &) const override
  {
    type.set_varbinary();
    return common::OB_SUCCESS;
  }

  int cg_expr(ObExprCGCtx &, const ObRawExpr &, ObExpr &rt_expr) const override
  {
    return set_checked_eval_func(rt_expr, eval_id);
  }

protected:
  using VariadicGeneratedColumnExpr::VariadicGeneratedColumnExpr;

private:
  static int eval_id(const ObExpr &expr, ObEvalCtx &, common::ObDatum &result)
  {
    return expr.set_null_result_for_one_arg(result);
  }
};

class VectorIvfFloatExpr : public VariadicGeneratedColumnExpr
{
public:
  int calc_result_typeN(ObExprResType &type, ObExprResType *, int64_t,
                        common::ObExprTypeCtx &type_ctx) const override;

protected:
  using VariadicGeneratedColumnExpr::VariadicGeneratedColumnExpr;
};

}  // namespace sql
}  // namespace oceanbase
