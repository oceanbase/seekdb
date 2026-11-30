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

#include "share/geo/ob_geo_func_register.h"
#include "sql/engine/expr/ob_geo_expr_utils.h"
#include "ob_expr_st_overlaps.h"

using namespace oceanbase::common;
using namespace oceanbase::sql;

namespace oceanbase
{
namespace sql
{

ObExprSTOverlaps::ObExprSTOverlaps(ObIAllocator &alloc)
    : ObFuncExprOperator(alloc, T_FUN_SYS_ST_OVERLAPS, N_ST_OVERLAPS, 2,
        VALID_FOR_GENERATED_COL, NOT_ROW_DIMENSION)
{}

ObExprSTOverlaps::~ObExprSTOverlaps()
{}

int ObExprSTOverlaps::calc_result_type2(ObExprResType &type, ObExprResType &type1,
    ObExprResType &type2, common::ObExprTypeCtx &type_ctx) const
{
  UNUSED(type_ctx);
  return ObGeoExprUtils::calc_binary_predicate_result_type(type, type1, type2, common::ObIntType);
}

int ObExprSTOverlaps::eval_st_overlaps(const ObExpr &expr, ObEvalCtx &ctx, ObDatum &res)
{
  return ObGeoExprUtils::eval_nullable_geometry_relation(expr, ctx, res, N_ST_OVERLAPS,
      ObGeoFunc<ObGeoFuncType::Overlaps>::geo_func::eval);
}

int ObExprSTOverlaps::cg_expr(
    ObExprCGCtx &expr_cg_ctx, const ObRawExpr &raw_expr, ObExpr &rt_expr) const
{
  UNUSED(expr_cg_ctx);
  UNUSED(raw_expr);
  rt_expr.eval_func_ = eval_st_overlaps;
  return OB_SUCCESS;
}

}  // namespace sql
}  // namespace oceanbase
