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

#define USING_LOG_PREFIX STORAGE_FTS

#include "sql/engine/expr/ob_expr_word_count.h"

namespace oceanbase
{
using namespace common;
namespace sql
{
ObExprWordCount::ObExprWordCount(ObIAllocator &allocator)
  : ObFuncExprOperator(allocator, T_FUN_SYS_WORD_COUNT, N_WORD_COUNT, MORE_THAN_ZERO, VALID_FOR_GENERATED_COL, NOT_ROW_DIMENSION)
{
  need_charset_convert_ = false;
}

int ObExprWordCount::calc_result_typeN(ObExprResType &type,
                                       ObExprResType *types,
                                       int64_t param_num,
                                       ObExprTypeCtx &type_ctx) const
{
  UNUSED(type_ctx);
  return calc_unsigned_count_result_type(type, types, param_num);
}

int ObExprWordCount::calc_resultN(ObObj &result,
                                  const ObObj *objs_array,
                                  int64_t param_num,
                                  ObExprCtx &expr_ctx) const
{
  return OB_NOT_SUPPORTED;
}

int ObExprWordCount::cg_expr(
    ObExprCGCtx &expr_cg_ctx,
    const ObRawExpr &raw_expr,
    ObExpr &rt_expr) const
{
  int ret = OB_SUCCESS;
  UNUSED(raw_expr);
  UNUSED(expr_cg_ctx);
  {
    OB_ASSERT(rt_expr.arg_cnt_ >= 1 && rt_expr.args_ != nullptr);
    rt_expr.eval_func_ = generate_word_count;
  }
  return ret;
}

/*static*/ int ObExprWordCount::generate_word_count(
    const ObExpr &raw_ctx,
    ObEvalCtx &eval_ctx,
    ObDatum &expr_datum)
{
  int ret = OB_SUCCESS;
  UNUSEDx(raw_ctx, eval_ctx);
  expr_datum.set_null();
  return ret;
}
}  // namespace sql
}  // namespace oceanbase

