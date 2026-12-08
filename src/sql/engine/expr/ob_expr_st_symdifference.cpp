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
#include "ob_expr_st_symdifference.h"
#include "sql/engine/expr/ob_geo_expr_utils.h"
#include "share/geo/ob_geo_elevation_visitor.h"
#include "share/geo/ob_geo_func_utils.h"

using namespace oceanbase::common;
using namespace oceanbase::sql;
namespace oceanbase
{
namespace sql
{
ObExprSTSymDifference::ObExprSTSymDifference(ObIAllocator &alloc)
    : ObFuncExprOperator(alloc, T_FUN_SYS_ST_SYMDIFFERENCE, N_ST_SYMDIFFERENCE, 2,
          VALID_FOR_GENERATED_COL, NOT_ROW_DIMENSION)
{}
ObExprSTSymDifference::~ObExprSTSymDifference()
{}
int ObExprSTSymDifference::calc_result_type2(ObExprResType &type, ObExprResType &type1,
    ObExprResType &type2, common::ObExprTypeCtx &type_ctx) const
{
  UNUSED(type_ctx);
  return ObGeoExprUtils::calc_binary_geometry_result_type(type, type1, type2);
}
int ObExprSTSymDifference::eval_st_symdifference(const ObExpr &expr, ObEvalCtx &ctx, ObDatum &res)
{
  int ret = OB_SUCCESS;
  bool is_geo1_empty = false;
  bool is_geo2_empty = false;
  ObGeometry *geo1_3d = nullptr;
  ObGeometry *geo2_3d = nullptr;
  bool is_null_res = false;
  common::ObSrsCacheGuard srs_guard;
  const ObSrsItem *srs = nullptr;
  ObEvalCtx::TempAllocGuard tmp_alloc_g(ctx);
  
  MultimodeAlloctor temp_allocator(tmp_alloc_g.get_allocator());
  ObGeometry *diff_res = nullptr;
  if (OB_FAIL(
          ObGeoExprUtils::prepare_binary_geometry_inputs(
              N_ST_SYMDIFFERENCE, srs_guard, expr, ctx, temp_allocator, geo1_3d, geo2_3d, is_null_res, srs))) {
  }
  ObGeoBoostAllocGuard guard{};
  lib::MemoryContext *mem_ctx = nullptr;
  if (OB_SUCC(ret) && !is_null_res) {
    ObGeometry *geo1 = nullptr;
    ObGeometry *geo2 = nullptr;
    bool is_3d_geo1 = ObGeoTypeUtil::is_3d_geo_type(geo1_3d->type());
    bool is_3d_geo2 = ObGeoTypeUtil::is_3d_geo_type(geo2_3d->type());
    if ((is_3d_geo1 && !is_3d_geo2) || (!is_3d_geo1 && is_3d_geo2)) {
      ret = OB_ERR_GIS_INVALID_DATA;
    } else if (is_3d_geo1) {
      if (OB_FAIL(ObGeoTypeUtil::convert_geometry_3D_to_2D(
              srs, temp_allocator, geo1_3d, ObGeoBuildFlag::GEO_DEFAULT, geo1))) {
      }
    } else {
      geo1 = geo1_3d;
    }
    if (OB_FAIL(ret)) {
    } else if (is_3d_geo2) {
      if (OB_FAIL(ObGeoTypeUtil::convert_geometry_3D_to_2D(
              srs, temp_allocator, geo2_3d, ObGeoBuildFlag::GEO_DEFAULT, geo2))) {
      }
    } else {
      geo2 = geo2_3d;
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(guard.init())) {
    } else if (OB_ISNULL(mem_ctx = guard.get_memory_ctx())) {
      ret = OB_ERR_NULL_VALUE;
    } 
    if (OB_SUCC(ret)) {
      ObGeoEvalCtx gis_context(*mem_ctx, srs);
      bool is_empty_res = false;
      if (OB_FAIL(gis_context.append_geo_arg(geo1)) || OB_FAIL(gis_context.append_geo_arg(geo2))) {
      } else if (OB_FAIL(ObGeoFunc<ObGeoFuncType::SymDifference>::geo_func::eval(
                     gis_context, diff_res))) {
        ObGeoExprUtils::geo_func_error_handle(ret, N_ST_SYMDIFFERENCE);
      } else if (OB_FAIL(ObGeoExprUtils::check_empty(diff_res, is_empty_res))) {
      } else if (is_empty_res) {
        // 2D return GEOMETRYCOLLECTION EMPTY, 3D return GEOMETRYCOLLECTION Z EMPTY
        if (OB_FAIL(ObGeoExprUtils::create_3D_empty_collection(temp_allocator, geo1->get_srid(), is_3d_geo1, 
                      geo1->crs() == ObGeoCRS::Geographic, diff_res))) {
        }
      } else if (OB_FAIL(ObGeoTypeUtil::remove_duplicate_geo(diff_res, *mem_ctx, srs))) {
      } else if (is_3d_geo1 && is_3d_geo2) {
        // populate Z coordinates
        ObGeoElevationVisitor visitor(*mem_ctx, srs);
        ObGeometry *diff_res_bin = nullptr;
        if (OB_FAIL(visitor.init(*geo1_3d, *geo2_3d))) {
        } else if (OB_FAIL(
                       ObGeoTypeUtil::tree_to_bin(temp_allocator, diff_res, diff_res_bin, srs))) {
        } else if (OB_FAIL(diff_res_bin->do_visit(visitor))) {
        } else if (OB_FAIL(visitor.get_geometry_3D(diff_res))) {
        }
      }
    }
  }
  if (OB_FAIL(ret)) {
  } else if (is_null_res) {
    res.set_null();
  } else {
    ObString res_wkb;
    if (OB_FAIL(ObGeoExprUtils::geo_to_wkb(*diff_res, expr, ctx, srs, res_wkb))) {
    } else {
      res.set_string(res_wkb);
    }
  }
  return ret;
}
int ObExprSTSymDifference::cg_expr(
    ObExprCGCtx &expr_cg_ctx, const ObRawExpr &raw_expr, ObExpr &rt_expr) const
{
  UNUSED(expr_cg_ctx);
  UNUSED(raw_expr);
  rt_expr.eval_func_ = eval_st_symdifference;
  return OB_SUCCESS;
}
}  // namespace sql
}  // namespace oceanbase
