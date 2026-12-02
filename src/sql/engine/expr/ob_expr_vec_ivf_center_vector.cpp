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

#define USING_LOG_PREFIX COMMON

#include "sql/engine/expr/ob_expr_vec_ivf_center_vector.h"
#include "sql/engine/expr/ob_array_expr_utils.h"
#include "sql/session/ob_sql_session_info.h"
#include "sql/engine/ob_exec_context.h"

namespace oceanbase
{
using namespace common;
namespace sql
{
ObExprVecIVFCenterVector::ObExprVecIVFCenterVector(ObIAllocator &allocator)
  : VectorIvfFloatExpr(allocator, T_FUN_SYS_VEC_IVF_CENTER_VECTOR, N_VEC_IVF_CENTER_VECTOR)
{
}

int VectorIvfFloatExpr::calc_result_typeN(ObExprResType &type,
                                         ObExprResType *,
                                         int64_t,
                                         ObExprTypeCtx &type_ctx) const
{
  return ObArrayExprUtils::calc_float_vector_result_type(type, type_ctx);
}

int ObExprVecIVFCenterVector::cg_expr(
    ObExprCGCtx &expr_cg_ctx,
    const ObRawExpr &raw_expr,
    ObExpr &rt_expr) const
{
  return set_checked_eval_func(rt_expr, ObArrayExprUtils::eval_ivf_vector_arg);
}

}  // namespace sql
}  // namespace oceanbase

