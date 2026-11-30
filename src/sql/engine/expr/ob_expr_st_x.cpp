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
#include "sql/engine/expr/ob_expr_st_x.h"
#include "sql/engine/expr/ob_geo_expr_utils.h"

using namespace oceanbase::common;
using namespace oceanbase::sql;

namespace oceanbase
{
namespace sql
{

int ObExprSTCoordinate::calc_result_typeN(ObExprResType& type,
                                          ObExprResType* types_stack,
                                          int64_t param_num,
                                          ObExprTypeCtx& type_ctx) const
{
  UNUSED(type_ctx); 
  int ret = OB_SUCCESS;
  ObObjType geo_type = types_stack[0].get_type();
  if (ob_is_null(geo_type)) {
    // do nothing
  } else if (ob_is_numeric_type(geo_type)) {
    types_stack[0].set_calc_type(ObLongTextType);
  } else if (!ob_is_geometry(geo_type) && !ob_is_string_type(geo_type)) {
    ret = OB_ERR_GIS_INVALID_DATA;
    LOG_USER_ERROR(OB_ERR_GIS_INVALID_DATA, get_name());
  }
  if (OB_SUCC(ret) && param_num == 2) {
    if (ob_is_null(types_stack[1].get_type()) || ob_is_double_type(types_stack[1].get_type())) {
      // do nothing
    } else {
      types_stack[1].set_calc_type(ObDoubleType);
      type_ctx.set_cast_mode(type_ctx.get_cast_mode() | CM_WARN_ON_FAIL);
    }
  }

  if (OB_SUCC(ret)) {
    if (param_num == 1) {
      type.set_double();
    } else if (param_num == 2) {
      type.set_geometry();
      type.set_length((ObAccuracy::DDL_DEFAULT_ACCURACY[ObGeometryType]).get_length());
    }
  }
  return ret;
}

static int check_geographic_coordinate(double radians, const ObSrsItem &srs,
                                       double value, const char *func_name, bool longitude)
{
  int ret = OB_SUCCESS;
  const double limit = longitude ? M_PI : M_PI_2;
  const bool below_min = longitude ? radians <= -limit : radians < -limit;
  if (below_min || radians > limit) {
    double min_value = 0.0;
    double max_value = 0.0;
    const auto convert = longitude ? &ObSrsItem::longtitude_convert_from_radians
                                   : &ObSrsItem::latitude_convert_from_radians;
    if (OB_FAIL((srs.*convert)(-limit, min_value))) {
    } else if (OB_FAIL((srs.*convert)(limit, max_value))) {
    } else if (longitude) {
      ret = OB_ERR_LONGITUDE_OUT_OF_RANGE;
      LOG_USER_ERROR(OB_ERR_LONGITUDE_OUT_OF_RANGE, value, func_name, min_value, max_value);
    } else {
      ret = OB_ERR_LATITUDE_OUT_OF_RANGE;
      LOG_USER_ERROR(OB_ERR_LATITUDE_OUT_OF_RANGE, value, func_name, min_value, max_value);
    }
  }
  return ret;
}

int ObExprSTCoordinate::eval_common(const ObExpr &expr,
                                    ObEvalCtx &ctx,
                                    ObDatum &res,
                                    bool is_first_d,
                                    bool only_geog,
                                    const char *func_name)
{
  int ret = OB_SUCCESS;
  int num_args = expr.arg_cnt_;
  ObDatum *datum = NULL;
  ObEvalCtx::TempAllocGuard tmp_alloc_g(ctx);
  
  MultimodeAlloctor temp_allocator(tmp_alloc_g.get_allocator());
  ObIWkbPoint *point = NULL;
  common::ObSrsCacheGuard srs_guard;
  const ObSrsItem *srs = NULL;
  uint32_t srid = 0;
  ObGeometry *geo = NULL;
  bool is_geog = false;
  bool is_lat_long = false;
  bool is_null_result = false;
  bool is_long_res = is_first_d; // get or change long value ?
  ObObjType datum_type = ObMaxType;

  // get wkb
  if (OB_FAIL(temp_allocator.eval_arg(expr.args_[0], ctx, datum))) {
  } else if (datum->is_null()) {
    is_null_result = true;
  } else {
    ObString wkb = datum->get_string();
    if (OB_FAIL(ObTextStringHelper::read_real_string_data_with_copy(ctx.exec_ctx_, temp_allocator, *datum,
              expr.args_[0]->datum_meta_, expr.args_[0]->obj_meta_.has_lob_header(), wkb))) {
    } else if (OB_FAIL(ObGeoExprUtils::get_srs_item(ctx, srs_guard, wkb, srs, true, func_name))) {
    } else if (OB_FAIL(ObGeoExprUtils::build_geometry(temp_allocator, wkb,
        geo, srs, func_name, ObGeoBuildFlag::GEO_CORRECT | ObGeoBuildFlag::GEO_CHECK_RANGE | GEO_NOT_COPY_WKB))) {
    } else if (ObGeoType::POINT != geo->type()) {
      ret = OB_ERR_UNEXPECTED_GEOMETRY_TYPE;
      LOG_USER_ERROR(OB_ERR_UNEXPECTED_GEOMETRY_TYPE, "POINT",
                      ObGeoTypeUtil::get_geo_name_by_type(geo->type()), func_name); 
    } else if (FALSE_IT(point = dynamic_cast<ObIWkbPoint *>(geo))) { 
    } else if (OB_ISNULL(point)) {
      ret = OB_ERR_UNEXPECTED;
    } else if ((srid = geo->get_srid()) != 0) {
      is_geog = srs->is_geographical_srs();
      is_lat_long = srs->is_lat_long_order();
    }
  }
  if (OB_SUCC(ret) && !is_null_result) {
    if (only_geog && !is_geog) {
      ret = OB_ERR_SRS_NOT_GEOGRAPHIC;
      LOG_USER_ERROR(OB_ERR_SRS_NOT_GEOGRAPHIC, func_name, srid);
    } else if (!only_geog){
      is_long_res = is_first_d ^ is_lat_long;
    }
  }
  // set result
  if (OB_FAIL(ret)) {
  } else if (is_null_result) {
    res.set_null();
  } else if (num_args == 1) {
    double d = is_long_res ? point->x() : point->y();
    res.set_double(d);
  } else if (num_args == 2) {
    if (OB_FAIL(temp_allocator.eval_arg(expr.args_[1], ctx, datum))) {
    } else if (datum->is_null()) {
      res.set_null();
    } else {
      double new_val = datum->get_double();
      if (is_geog) {
        double new_val_radian = 0.0;
        if (OB_FAIL(srs->from_srs_unit_to_radians(new_val, new_val_radian))) {
        } else if (OB_FAIL(check_geographic_coordinate(new_val_radian, *srs, new_val, func_name, is_long_res))) {
        }
      }
      if (OB_SUCC(ret)) {
        if (OB_ISNULL(point)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          is_long_res ? point->x(new_val) : point->y(new_val);
          ObString res_wkb;
          if (OB_FAIL(ObGeoExprUtils::geo_to_wkb(*point, expr, ctx, srs, res_wkb))) {
          } else {
            res.set_string(res_wkb);
          }
        } 
      }
    }
  }

  return ret;
}

template <ObItemType Type>
static int eval_geometry_coordinate(const ObExpr &expr, ObEvalCtx &ctx, ObDatum &res)
{
  constexpr bool is_first_coordinate = Type == T_FUN_SYS_ST_X || Type == T_FUN_SYS_ST_LONGITUDE;
  constexpr bool geographic_only = Type == T_FUN_SYS_ST_LATITUDE || Type == T_FUN_SYS_ST_LONGITUDE;
  constexpr const char *func_name = Type == T_FUN_SYS_ST_X ? N_ST_X
      : Type == T_FUN_SYS_ST_Y ? N_ST_Y
      : Type == T_FUN_SYS_ST_LATITUDE ? N_ST_LATITUDE : N_ST_LONGITUDE;
  return ObExprSTCoordinate::eval_common(expr, ctx, res, is_first_coordinate, geographic_only, func_name);
}

int ObExprSTCoordinate::cg_expr(ObExprCGCtx &expr_cg_ctx, const ObRawExpr &raw_expr, ObExpr &rt_expr) const
{
  switch (get_type()) {
    case T_FUN_SYS_ST_X:
      rt_expr.eval_func_ = eval_geometry_coordinate<T_FUN_SYS_ST_X>;
      break;
    case T_FUN_SYS_ST_Y:
      rt_expr.eval_func_ = eval_geometry_coordinate<T_FUN_SYS_ST_Y>;
      break;
    case T_FUN_SYS_ST_LATITUDE:
      rt_expr.eval_func_ = eval_geometry_coordinate<T_FUN_SYS_ST_LATITUDE>;
      break;
    case T_FUN_SYS_ST_LONGITUDE:
      rt_expr.eval_func_ = eval_geometry_coordinate<T_FUN_SYS_ST_LONGITUDE>;
      break;
    default:
      return ObExprOperator::cg_expr(expr_cg_ctx, raw_expr, rt_expr);
  }
  return OB_SUCCESS;
}

} // namespace sql
} // namespace oceanbase
