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

#include "sql/engine/expr/ob_geo_expr_utils.h"
#include "lib/ob_name_def.h"
#include "query/engine/expr/ob_expr_res_type.h"
#include "share/geo/ob_geo_func_register.h"
#include "share/geo/ob_geo_wkb_size_visitor.h"
#include "share/geo/ob_geo_wkb_visitor.h"
#include "share/geo/ob_geo_normalize_visitor.h"
#include "share/geo/ob_geo_denormalize_visitor.h"
#include "share/geo/ob_geo_check_empty_visitor.h"
#include "share/geo/ob_geo_latlong_check_visitor.h"
#include "share/geo/ob_geo_zoom_in_visitor.h"
#include "share/geo/ob_geo_3d.h"
#include "share/geo/ob_geo_reverse_coordinate_visitor.h"
#include "share/object/ob_obj_cast_util.h"
#include "share/geo/ob_geo_cache.h"

using namespace oceanbase::common;
namespace oceanbase
{
namespace sql
{
void ObGeoExprUtils::set_geometry_output_arg_types(ObExprResType *types, int64_t param_num)
{
  if (1 == param_num) {
    const ObObjType data_type = types[0].get_type();
    if (!ob_is_geometry(data_type) && !ob_is_null(data_type)) {
      types[0].set_calc_type(ObLongTextType);
      types[0].set_calc_collation_type(CS_TYPE_BINARY);
      types[0].set_calc_collation_level(CS_LEVEL_IMPLICIT);
    }
  }
  if (2 == param_num) {
    const ObObjType option_type = types[1].get_type();
    if (!ob_is_string_type(option_type) && !ob_is_null(option_type)) {
      types[1].set_calc_type(ObVarcharType);
      types[1].set_calc_collation_type(types[1].get_collation_type());
      types[1].set_calc_collation_level(types[1].get_collation_level());
    }
  }
}

int ObGeoExprUtils::read_geometry_output_arg(
    const ObExpr &expr, ObEvalCtx &ctx, MultimodeAlloctor &allocator,
    common::ObSrsCacheGuard &srs_guard, const ObSrsItem *&srs,
    ObGeometry *&geo, bool &is_null, const char *func_name)
{
  int ret = OB_SUCCESS;
  ObDatum *datum = nullptr;
  ObString wkb;
  const ObExpr *arg = expr.args_[0];
  if (OB_FAIL(allocator.eval_arg(arg, ctx, datum))) {
  } else if (datum->is_null()) {
    is_null = true;
  } else if (FALSE_IT(wkb = datum->get_string())) {
  } else if (OB_FAIL(ObTextStringHelper::read_real_string_data_with_copy(
                 ctx.exec_ctx_, allocator, *datum, arg->datum_meta_, arg->obj_meta_.has_lob_header(), wkb))) {
  } else if (OB_FAIL(construct_geometry(ctx, allocator, wkb, srs_guard, srs, geo, func_name, true, false))) {
  }
  return ret;
}

static void coerce_binary_geometry_arg(ObExprResType &arg)
{
  const ObObjType type = arg.get_type();
  if (ObNullType != type && !ob_is_geometry(type) && !ob_is_string_type(type)) {
    arg.set_calc_type(ObVarcharType);
    arg.set_calc_collation_type(CS_TYPE_BINARY);
  }
}

int ObGeoExprUtils::calc_binary_predicate_result_type(ObExprResType &type, ObExprResType &type1,
                                                     ObExprResType &type2, ObObjType result_type)
{
  INIT_SUCC(ret);
  coerce_binary_geometry_arg(type1);
  coerce_binary_geometry_arg(type2);
  if (ObInt32Type == result_type) {
    type.set_int32();
  } else {
    type.set_int();
  }
  type.set_scale(common::ObAccuracy::DDL_DEFAULT_ACCURACY[common::ObIntType].scale_);
  type.set_precision(common::ObAccuracy::DDL_DEFAULT_ACCURACY[common::ObIntType].precision_);
  return ret;
}

int ObGeoExprUtils::prepare_binary_geometry_inputs(
    const char *func_name,
    common::ObSrsCacheGuard &srs_guard,
    const ObExpr &expr,
    ObEvalCtx &ctx,
    MultimodeAlloctor &allocator,
    ObGeometry *&geo1,
    ObGeometry *&geo2,
    bool &is_null_res,
    const ObSrsItem *&srs,
    const char *integer_error_func,
    uint8_t build_flags)
{
  int ret = OB_SUCCESS;
  ObDatum *gis_datum1 = nullptr;
  ObDatum *gis_datum2 = nullptr;
  ObExpr *gis_arg1 = expr.args_[0];
  ObExpr *gis_arg2 = expr.args_[1];
  const bool invalid_integer_arg = nullptr != integer_error_func &&
      (ObIntType == gis_arg1->datum_meta_.type_ || ObIntType == gis_arg2->datum_meta_.type_);
  is_null_res = false;
  if (OB_FAIL(allocator.eval_arg(gis_arg1, ctx, gis_datum1)) || OB_FAIL(allocator.eval_arg(gis_arg2, ctx, gis_datum2))) {
  } else if (gis_datum1->is_null() || gis_datum2->is_null()) {
    is_null_res = true;
  } else if (invalid_integer_arg) {
    ret = OB_ERR_GIS_INVALID_DATA;
    LOG_USER_ERROR(OB_ERR_GIS_INVALID_DATA, integer_error_func);
  } else {
    ObGeoType type1;
    ObGeoType type2;
    uint32_t srid1;
    uint32_t srid2;
    ObString wkb1 = gis_datum1->get_string();
    ObString wkb2 = gis_datum2->get_string();
    if (OB_FAIL(ObTextStringHelper::read_real_string_data_with_copy(ctx.exec_ctx_, allocator,
            *gis_datum1,
            gis_arg1->datum_meta_,
            gis_arg1->obj_meta_.has_lob_header(),
            wkb1))) {
    } else if (OB_FAIL(ObTextStringHelper::read_real_string_data_with_copy(ctx.exec_ctx_, allocator,
                   *gis_datum2,
                   gis_arg2->datum_meta_,
                   gis_arg2->obj_meta_.has_lob_header(),
                   wkb2))) {
    } else if (OB_FAIL(ObGeoTypeUtil::get_type_srid_from_wkb(wkb1, type1, srid1))) {
      if (ret == OB_ERR_GIS_INVALID_DATA) {
        LOG_USER_ERROR(OB_ERR_GIS_INVALID_DATA, func_name);
      }
    } else if (OB_FAIL(ObGeoTypeUtil::get_type_srid_from_wkb(wkb2, type2, srid2))) {
      if (ret == OB_ERR_GIS_INVALID_DATA) {
        LOG_USER_ERROR(OB_ERR_GIS_INVALID_DATA, func_name);
      }
    } else if (srid1 != srid2) {
      ret = OB_ERR_GIS_DIFFERENT_SRIDS;
      LOG_USER_ERROR(OB_ERR_GIS_DIFFERENT_SRIDS, func_name, srid1, srid2);
    } else if (OB_FAIL(ObGeoExprUtils::get_srs_item(
                   ctx, srs_guard, wkb1, srs, true, func_name))) {
    } else if (OB_FAIL(ObGeoExprUtils::build_geometry(allocator,
                   wkb1,
                   geo1,
                   srs,
                   func_name,
                   build_flags))) {
    } else if (OB_FAIL(ObGeoExprUtils::build_geometry(allocator,
                   wkb2,
                   geo2,
                   srs,
                   func_name,
                   build_flags))) {
    }
  }
  return ret;
}

int ObGeoExprUtils::eval_cached_geometry_relation(
    const ObExpr &expr, ObEvalCtx &ctx, ObDatum &res, ObGeoPredicate predicate,
    const char *func_name, const char *invalid_data_func_name)
{
  int ret = OB_SUCCESS;
  ObDatum *gis_datum1 = NULL;
  ObDatum *gis_datum2 = NULL;
  ObExpr *gis_arg1 = expr.args_[0];
  ObExpr *gis_arg2 = expr.args_[1];

  ObEvalCtx::TempAllocGuard tmp_alloc_g(ctx);

  MultimodeAlloctor temp_allocator(tmp_alloc_g.get_allocator());
  if (OB_FAIL(temp_allocator.eval_arg(gis_arg1, ctx, gis_datum1)) || OB_FAIL(temp_allocator.eval_arg(gis_arg2, ctx, gis_datum2))) {
  } else if (gis_datum1->is_null() || gis_datum2->is_null()) {
    res.set_null();
  } else {
    ObGeoConstParamCache* const_param_cache = ObGeoExprUtils::get_geo_constParam_cache(expr.expr_ctx_id_, &ctx.exec_ctx_);
    bool is_geo1_empty = false;
    bool is_geo2_empty = false;
    ObGeometry *geo1 = NULL;
    ObGeometry *geo2 = NULL;
    ObGeoType type1;
    ObGeoType type2;
    uint32_t srid1;
    uint32_t srid2;
    ObString wkb1 = gis_datum1->get_string();
    ObString wkb2 = gis_datum2->get_string();
    common::ObSrsCacheGuard srs_guard;
    const ObSrsItem *srs = NULL;
    ObGeoBoostAllocGuard guard{};
    lib::MemoryContext *mem_ctx = nullptr;
    bool is_geo1_cached = false;
    bool is_geo2_cached = false;
    ObSQLSessionInfo *session = ctx.exec_ctx_.get_my_session();

    if (gis_arg1->is_static_const_) {
      ObGeoExprUtils::expr_get_const_param_cache(const_param_cache, geo1, srid1, is_geo1_cached, 0);
    }
    if (gis_arg2->is_static_const_) {
      ObGeoExprUtils::expr_get_const_param_cache(const_param_cache, geo2, srid2, is_geo2_cached, 1);
    }
    if (!is_geo1_cached && OB_FAIL(ObGeoExprUtils::expr_prepare_build_geometry(
            ctx.exec_ctx_, temp_allocator, *gis_datum1, *gis_arg1, wkb1, type1, srid1))) {
      if (ret == OB_ERR_GIS_INVALID_DATA) {
        LOG_USER_ERROR(OB_ERR_GIS_INVALID_DATA, invalid_data_func_name);
      }
    } else if (!is_geo2_cached && OB_FAIL(ObGeoExprUtils::expr_prepare_build_geometry(
                   ctx.exec_ctx_, temp_allocator, *gis_datum2, *gis_arg2, wkb2, type2, srid2))) {
      if (ret == OB_ERR_GIS_INVALID_DATA) {
        LOG_USER_ERROR(OB_ERR_GIS_INVALID_DATA, invalid_data_func_name);
      }
    } else if (srid1 != srid2) {
      LOG_WARN("srid not the same", K(srid1), K(srid2));
      ret = OB_ERR_GIS_DIFFERENT_SRIDS;
    } else if (OB_ISNULL(session)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!is_geo1_cached && !is_geo2_cached && OB_FAIL(ObGeoExprUtils::get_srs_item(ctx, srs_guard, srid1, srs))) {
    } else if (!is_geo1_cached && OB_FAIL(ObGeoExprUtils::build_geometry(temp_allocator, wkb1, geo1, nullptr, func_name, ObGeoBuildFlag::GEO_ALLOW_3D_CARTESIAN))) {
    } else if (!is_geo2_cached && OB_FAIL(ObGeoExprUtils::build_geometry(temp_allocator, wkb2, geo2, nullptr, func_name, ObGeoBuildFlag::GEO_ALLOW_3D_CARTESIAN))) {
    } else if ((!is_geo1_cached && OB_FAIL(ObGeoExprUtils::check_empty(geo1, is_geo1_empty)))
        || (!is_geo2_cached && OB_FAIL(ObGeoExprUtils::check_empty(geo2, is_geo2_empty)))) {
    } else if (is_geo1_empty || is_geo2_empty) {
      res.set_null();
    } else if (OB_FAIL(ObGeoExprUtils::zoom_in_geos_for_relation(srs, *geo1, *geo2, is_geo1_cached, is_geo2_cached))) {
    } else if (OB_FAIL(guard.init())) {
    } else if (OB_ISNULL(mem_ctx = guard.get_memory_ctx())) {
      ret = OB_ERR_NULL_VALUE;
    } else {
      if (OB_NOT_NULL(const_param_cache)) {
        if (gis_arg1->is_static_const_ && !is_geo1_cached &&
            OB_FAIL(const_param_cache->add_const_param_cache(0, *geo1))) {
        } else if (gis_arg2->is_static_const_ && !is_geo2_cached &&
            OB_FAIL(const_param_cache->add_const_param_cache(1, *geo2))) {
        }
      }

      if (ObGeoPredicate::INTERSECTS == predicate) {
        bool intersects = false;
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(get_intersects_res(*geo1, *geo2, gis_arg1, gis_arg2,
                                              const_param_cache, srs, mem_ctx, intersects))) {
        } else {
          res.set_bool(intersects);
        }
      } else {
        const bool contains = ObGeoPredicate::CONTAINS == predicate;
        const int64_t polygon_arg_idx = contains ? 0 : 1;
        ObGeoEvalCtx gis_context(*mem_ctx);
        ObGeometry *first_arg = contains ? geo2 : geo1;
        ObGeometry *second_arg = contains ? geo1 : geo2;
        const ObExpr *polygon_arg = contains ? gis_arg1 : gis_arg2;
        bool result = false;
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(gis_context.append_geo_arg(first_arg)) || OB_FAIL(gis_context.append_geo_arg(second_arg))) {
        } else {
          ObCachedGeom *cache_geo = NULL;
          ObGeometry *geo;
          if (OB_NOT_NULL(const_param_cache)) {
            if (polygon_arg->is_static_const_) {
              cache_geo = const_param_cache->get_cached_geo(polygon_arg_idx);
              if (cache_geo == NULL
                  && OB_FAIL(ObGeoTypeUtil::create_cached_geometry(
                      *const_param_cache->get_allocator(), temp_allocator,
                      const_param_cache->get_const_param_cache(polygon_arg_idx), srs, cache_geo))) {
              } else {
                geo = first_arg;
                const_param_cache->add_cached_geo(polygon_arg_idx, cache_geo);
              }
            }
          }

          if (OB_FAIL(ret)) {
          } else if (OB_NOT_NULL(cache_geo)) {
            if (OB_FAIL(cache_geo->contains(*geo, gis_context, result))) {
            } else {
              res.set_bool(result);
            }
          } else if (ObGeoTypeUtil::use_point_polygon_short_circuit(*geo1, *geo2, predicate)) {
            bool result = false;
            if (OB_FAIL(ObGeoTypeUtil::get_point_polygon_res(geo1, geo2, predicate, result))) {
            } else {
              res.set_bool(result);
            }
          } else if (OB_FAIL(ObGeoFunc<ObGeoFuncType::Within>::gis_func::eval(gis_context, result))) {
            ObGeoExprUtils::geo_func_error_handle(ret, func_name);
          } else {
            res.set_bool(result);
          }
        }
      }
    }
  }
  return ret;
}

int ObGeoExprUtils::eval_nullable_geometry_relation(
    const ObExpr &expr, ObEvalCtx &ctx, ObDatum &res, const char *func_name,
    int (*eval_relation)(const ObGeoEvalCtx &, ObGeoFuncResWithNull &))
{
  int ret = OB_SUCCESS;
  bool is_geo1_empty = false;
  bool is_geo2_empty = false;
  ObGeometry *geo1 = NULL;
  ObGeometry *geo2 = NULL;
  bool is_null_res = false;
  bool result = false;
  common::ObSrsCacheGuard srs_guard;
  const ObSrsItem *srs = NULL;
  ObEvalCtx::TempAllocGuard tmp_alloc_g(ctx);

  MultimodeAlloctor temp_allocator(tmp_alloc_g.get_allocator());
  if (OB_FAIL(prepare_binary_geometry_inputs(func_name, srs_guard, expr, ctx, temp_allocator,
      geo1, geo2, is_null_res, srs, N_ST_CROSSES,
      ObGeoBuildFlag::GEO_ALLOW_3D_DEFAULT | GEO_NOT_COPY_WKB))) {
  }
  ObGeoBoostAllocGuard guard{};
  lib::MemoryContext *mem_ctx = nullptr;
  if (OB_FAIL(ret) || is_null_res) {
    // do nothing
  } else if (OB_FAIL(ObGeoExprUtils::check_empty(geo1, is_geo1_empty))
             || OB_FAIL(ObGeoExprUtils::check_empty(geo2, is_geo2_empty))) {
  } else if (is_geo1_empty || is_geo2_empty) {
    is_null_res = true;
  } else if (OB_FAIL(ObGeoExprUtils::zoom_in_geos_for_relation(srs, *geo1, *geo2))) {
  } else if (OB_FAIL(guard.init())) {
  } else if (OB_ISNULL(mem_ctx = guard.get_memory_ctx())) {
    ret = OB_ERR_NULL_VALUE;
  } else {
    ObGeoFuncResWithNull geo_result;
    ObGeoEvalCtx gis_context(*mem_ctx, srs);
    if (OB_FAIL(gis_context.append_geo_arg(geo1)) || OB_FAIL(gis_context.append_geo_arg(geo2))) {
    } else if (OB_FAIL(eval_relation(
                    gis_context, geo_result))) {
      ObGeoExprUtils::geo_func_error_handle(ret, func_name);
    } else if (geo_result.is_null) {
      is_null_res = true;
    } else {
      result = geo_result.bret;
    }
  }

  if (OB_SUCC(ret)) {
    if (is_null_res) {
      res.set_null();
    } else {
      res.set_bool(result);
    }
  }
  return ret;
}

int ObGeoExprUtils::calc_binary_geometry_result_type(
    ObExprResType &type, ObExprResType &type1, ObExprResType &type2)
{
  coerce_binary_geometry_arg(type1);
  coerce_binary_geometry_arg(type2);
  type.set_geometry();
  type.set_length(ObAccuracy::DDL_DEFAULT_ACCURACY[ObGeometryType].get_length());
  return OB_SUCCESS;
}

int ObGeoExprUtils::get_srs_item(ObEvalCtx &ctx,
                                 common::ObSrsCacheGuard &srs_guard,
                                 const uint32_t srid,
                                 const ObSrsItem *&srs)
{
  int ret = OB_SUCCESS;
  common::ObISrsProvider *srs_provider = ctx.exec_ctx_.get_srs_provider();

  if (!ObGeoTypeUtil::need_get_srs(srid)) {
    // do nothing
  } else if (OB_ISNULL(srs_provider)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(srs_provider->get_tenant_srs_guard(srs_guard))) {
  } else if (OB_FAIL(srs_guard.get_srs_item(srid, srs))) {
  }

  return ret;
}

int ObGeoExprUtils::get_srs_item(ObEvalCtx &ctx,
                                 common::ObSrsCacheGuard &srs_guard,
                                 const ObString &wkb,
                                 const ObSrsItem *&srs,
                                 bool use_little_bo, /* = false */
                                 const char *func_name /* = NULL */)
{
  int ret = OB_SUCCESS;
  uint32_t srid = UINT32_MAX;
  if (use_little_bo) {
    if (wkb.length() < WKB_GEO_SRID_SIZE) {
      ret = OB_ERR_GIS_INVALID_DATA;
      if (OB_NOT_NULL(func_name)) {
        LOG_USER_ERROR(OB_ERR_GIS_INVALID_DATA, func_name);
      }
    } else if (FALSE_IT(srid = ObGeoWkbByteOrderUtil::read<uint32_t>((const char *)wkb.ptr(),
        ObGeoWkbByteOrder::LittleEndian))) { // adapt mysql, always use little-endian
      // do nothing
    }
  } else if (OB_FAIL(ObGeoTypeUtil::get_srid_from_wkb(wkb, srid))) {
  } 

  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(get_srs_item(ctx, srs_guard, srid, srs))) {
  }

  return ret;
}

int ObGeoExprUtils::build_geometry(ObIAllocator &allocator,
                                   const ObString &wkb,
                                   ObGeometry *&geo,
                                   const ObSrsItem *srs,
                                   const char *func_name,
                                   uint8_t build_flag)
{
  int ret = OB_SUCCESS;
  ObGeoErrLogInfo log_info;

  if (OB_FAIL(ObGeoTypeUtil::build_geometry(allocator, wkb, geo, srs, log_info, build_flag))) {
    if (OB_ERR_GIS_INVALID_DATA == ret && OB_NOT_NULL(func_name)) {
      LOG_USER_ERROR(OB_ERR_GIS_INVALID_DATA, func_name);
    } else if (OB_ERR_GEOMETRY_PARAM_LONGITUDE_OUT_OF_RANGE == ret && OB_NOT_NULL(func_name)) {
      LOG_USER_ERROR(OB_ERR_GEOMETRY_PARAM_LONGITUDE_OUT_OF_RANGE,
                     func_name,
                     log_info.value_out_of_range_,
                     log_info.min_long_val_,
                     log_info.max_long_val_);
    } else if (OB_ERR_GEOMETRY_PARAM_LATITUDE_OUT_OF_RANGE == ret && OB_NOT_NULL(func_name)) {
      LOG_USER_ERROR(OB_ERR_GEOMETRY_PARAM_LATITUDE_OUT_OF_RANGE,
                     func_name,
                     log_info.value_out_of_range_,
                     log_info.min_lat_val_,
                     log_info.max_lat_val_);
    }
  }

  return ret;
}

// 3d-wkb is allow, and will return ObGeometry3D obj
int ObGeoExprUtils::construct_geometry(ObEvalCtx &ctx,
                                       ObIAllocator &allocator,
                                       const ObString &wkb,
                                       common::ObSrsCacheGuard &srs_guard,
                                       const ObSrsItem *&srs,
                                       ObGeometry *&geo,
                                       const char *func_name,
                                       bool has_srid /* = true */,
                                       bool with_copy /* = true */)
{
  int ret = OB_SUCCESS;
  const int64_t len = wkb.length();
  const char *data = wkb.ptr();
  ObGeoSrid srid = 0;
  ObGeoWkbByteOrder bo = ObGeoWkbByteOrder::INVALID;
  ObGeoErrLogInfo log_info;

  if (len < WKB_GEO_SRID_SIZE) {
    ret = OB_ERR_GIS_INVALID_DATA;
    if (OB_NOT_NULL(func_name)) {
      LOG_USER_ERROR(OB_ERR_GIS_INVALID_DATA, func_name);
    }
  } else if (FALSE_IT(srid = static_cast<ObGeoSrid>(ObGeoWkbByteOrderUtil::read<uint32_t>(data, ObGeoWkbByteOrder::LittleEndian)))) {
  } else if (OB_FAIL(get_srs_item(ctx, srs_guard, srid, srs))) {
    if (OB_ERR_SRS_NOT_FOUND == ret) {
      LOG_USER_WARN(OB_ERR_SRS_NOT_FOUND, srid); // adapt mysql
      ret = OB_SUCCESS;
    } else {
    }
  }
  
  if (OB_FAIL(ret)) {
    // do nothing
  } else if (OB_FAIL(ObGeoTypeUtil::construct_geometry(allocator, wkb, srs, geo, has_srid, with_copy))) {
    if (OB_ERR_GIS_INVALID_DATA == ret && OB_NOT_NULL(func_name)) {
      LOG_USER_ERROR(OB_ERR_GIS_INVALID_DATA, func_name);
    } else if (OB_ERR_INVALID_GEOMETRY_TYPE == ret && OB_NOT_NULL(func_name)) {
      ret = OB_ERR_GIS_INVALID_DATA;
      LOG_USER_ERROR(OB_ERR_GIS_INVALID_DATA, func_name);
    } else if (OB_ERR_GEOMETRY_PARAM_LONGITUDE_OUT_OF_RANGE == ret && OB_NOT_NULL(func_name)) {
      LOG_USER_ERROR(OB_ERR_GEOMETRY_PARAM_LONGITUDE_OUT_OF_RANGE,
                     func_name,
                     log_info.value_out_of_range_,
                     log_info.min_long_val_,
                     log_info.max_long_val_);
    } else if (OB_ERR_GEOMETRY_PARAM_LATITUDE_OUT_OF_RANGE == ret && OB_NOT_NULL(func_name)) {
      LOG_USER_ERROR(OB_ERR_GEOMETRY_PARAM_LATITUDE_OUT_OF_RANGE,
                     func_name,
                     log_info.value_out_of_range_,
                     log_info.min_lat_val_,
                     log_info.max_lat_val_);
    } else if (OB_ERR_LONGITUDE_OUT_OF_RANGE == ret && OB_NOT_NULL(func_name)) {
      LOG_USER_ERROR(OB_ERR_LONGITUDE_OUT_OF_RANGE,
                     log_info.value_out_of_range_,
                     func_name,
                     log_info.min_long_val_,
                     log_info.max_long_val_);
    } else if (OB_ERR_LATITUDE_OUT_OF_RANGE == ret && OB_NOT_NULL(func_name)) {
      LOG_USER_ERROR(OB_ERR_LATITUDE_OUT_OF_RANGE,
                     log_info.value_out_of_range_,
                     func_name,
                     log_info.min_lat_val_,
                     log_info.max_lat_val_);
    } else if (OB_ERR_GIS_DATA_WRONG_ENDIANESS == ret) {
      LOG_USER_ERROR(OB_ERR_GIS_DATA_WRONG_ENDIANESS);
    }
  }

  return ret;
}

int ObGeoExprUtils::check_coordinate_range(const ObSrsItem *srs,
                                           ObGeometry *geo,
                                           const char *func_name,
                                           const bool is_param /* = false */,
                                           const bool is_normalized /* = false */)
{
  int ret = OB_SUCCESS;
  ObGeoErrLogInfo log_info;

  if (OB_FAIL(ObGeoTypeUtil::check_coordinate_range(srs, geo, log_info, is_param, is_normalized))) {
    if (OB_ERR_GEOMETRY_PARAM_LONGITUDE_OUT_OF_RANGE == ret && OB_NOT_NULL(func_name)) {
      LOG_USER_ERROR(OB_ERR_GEOMETRY_PARAM_LONGITUDE_OUT_OF_RANGE,
                     func_name,
                     log_info.value_out_of_range_,
                     log_info.min_long_val_,
                     log_info.max_long_val_);
    } else if (OB_ERR_GEOMETRY_PARAM_LATITUDE_OUT_OF_RANGE == ret && OB_NOT_NULL(func_name)) {
      LOG_USER_ERROR(OB_ERR_GEOMETRY_PARAM_LATITUDE_OUT_OF_RANGE,
                     func_name,
                     log_info.value_out_of_range_,
                     log_info.min_lat_val_,
                     log_info.max_lat_val_);
    } else if (OB_ERR_LONGITUDE_OUT_OF_RANGE == ret && OB_NOT_NULL(func_name)) {
      LOG_USER_ERROR(OB_ERR_LONGITUDE_OUT_OF_RANGE,
                     log_info.value_out_of_range_,
                     func_name,
                     log_info.min_long_val_,
                     log_info.max_long_val_);
    } else if (OB_ERR_LATITUDE_OUT_OF_RANGE == ret && OB_NOT_NULL(func_name)) {
      LOG_USER_ERROR(OB_ERR_LATITUDE_OUT_OF_RANGE,
                     log_info.value_out_of_range_,
                     func_name,
                     log_info.min_lat_val_,
                     log_info.max_lat_val_);
    }
  }

  return ret;
}

int ObGeoExprUtils::correct_coordinate_range(const ObSrsItem *srs_item,
                                             ObGeometry *geo,
                                             const char *func_name)
{
  int ret = OB_SUCCESS;
  if (ObGeoTypeUtil::is_3d_geo_type(geo->type())) {
    ObGeometry3D *geo_3d = reinterpret_cast<ObGeometry3D *>(geo);
    if (OB_FAIL(geo_3d->correct_lon_lat(srs_item))) {
    }
  } else {
    ObGeoLatlongCheckVisitor range_visitor(srs_item);

    if (OB_FAIL(geo->do_visit(range_visitor))) {
      ret = OB_ERR_GIS_INVALID_DATA;
      LOG_USER_ERROR(OB_ERR_GIS_INVALID_DATA, func_name);
    } else if (range_visitor.has_changed()) {
      LOG_WARN("Coordinate values were coerced into range [-180 -90, 180 90] for GEOGRAPHY");
    }
  }

  return ret;
}

int ObGeoExprUtils::parse_axis_order(const ObString option_str,
                                     const char *func_name,
                                     ObGeoAxisOrder &axis_order)
{
  int ret = OB_SUCCESS;
  axis_order = ObGeoAxisOrder::INVALID;
  uint64_t pos = 0;
  const uint64_t end = option_str.length();
  uint64_t str_start_pos = 0;
  ObString axis_order_key;
  ObString axis_order_val;
  bool empty_string = false;
  const uint64_t STR_LEN_MAX = 512;
  char err_str[STR_LEN_MAX] = {0};

  if (0 == option_str.length()) {
    empty_string = true;
    axis_order = ObGeoAxisOrder::SRID_DEFINED;
  } else {
    // expect two word, 'axis-order' and its value
    for (int i = 0; i < 2 && OB_SUCC(ret); i++) {
      while(pos < end && isspace(option_str[pos])) {
        pos++;
      }

      // option_str is empty
      if (0 == i && pos == end) {
        empty_string = true;
        axis_order = ObGeoAxisOrder::SRID_DEFINED;
        break;
      }

      if (1 == i) {
        if ('=' != option_str[pos++]) {
          ret = OB_INVALID_OPTION;
        } else {
          while(pos < end && isspace(option_str[pos])) {
            pos++;
          }
        }
      }

      str_start_pos = pos;
      while(OB_SUCC(ret) && pos < end && (isalpha(option_str[pos]) || '-' == option_str[pos])) {
        pos++;
      }

      if (OB_FAIL(ret)) {
        // do nothing
      } else if (str_start_pos == pos) {
        // not valid string or reach end
        ret = OB_INVALID_OPTION;
      } else if (0 == i) {
        if (pos == end) {
          // no value
          ret = OB_INVALID_OPTION;
        } else {
          axis_order_key.assign_ptr(option_str.ptr()+str_start_pos, pos-str_start_pos);
          if (axis_order_key.case_compare(ObString("axis-order"))) {
            ret = OB_ERR_INVALID_OPTION_KEY;
            strncpy(err_str, axis_order_key.ptr(), axis_order_key.length() < (STR_LEN_MAX - 1) ? axis_order_key.length() : (STR_LEN_MAX - 1));
            LOG_USER_ERROR(OB_ERR_INVALID_OPTION_KEY, err_str, func_name);
          }
        }
      } else {
        axis_order_val.assign_ptr(option_str.ptr()+str_start_pos, pos-str_start_pos);
      }
    }

    if (empty_string) {
      // do nothing
    } else if (OB_SUCC(ret)) {
      while(pos < end && isspace(option_str[pos])) {
        pos++;
      }
      if (pos < end) {
      // with extra tail char
        ret = OB_ERR_INVALID_OPTION_VALUE;
      } else {
        if (0 == axis_order_val.case_compare(ObString("long-lat"))) {
          axis_order = ObGeoAxisOrder::LONG_LAT;
        } else if (0 == axis_order_val.case_compare(ObString("lat-long"))) {
          axis_order = ObGeoAxisOrder::LAT_LONG;
        } else if (0 == axis_order_val.case_compare(ObString("srid-defined"))) {
          axis_order = ObGeoAxisOrder::SRID_DEFINED;
        } else {
          ret = OB_ERR_INVALID_OPTION_VALUE;
        }
      }
      if (OB_FAIL(ret)) {
        strncpy(err_str, axis_order_key.ptr(), axis_order_key.length() < (STR_LEN_MAX - 1) ? axis_order_key.length() : (STR_LEN_MAX - 1));
        char val_err_str[STR_LEN_MAX] = {0}; // cstyle err string 
        strncpy(val_err_str, axis_order_val.ptr(), axis_order_val.length() < (STR_LEN_MAX - 1) ? axis_order_val.length() : (STR_LEN_MAX - 1));
        LOG_USER_ERROR(OB_ERR_INVALID_OPTION_VALUE, val_err_str, err_str, func_name);
      } 
    } else if (ret == OB_INVALID_OPTION) {
      ret = OB_ERR_INVALID_OPTION_KEY_VALUE_PAIR;
      strncpy(err_str, option_str.ptr(), option_str.length() < (STR_LEN_MAX - 1) ? option_str.length() : (STR_LEN_MAX - 1));
      LOG_USER_ERROR(OB_ERR_INVALID_OPTION_KEY_VALUE_PAIR, err_str, '=', func_name);
    }
  }

  return ret;
}

int ObGeoExprUtils::check_need_reverse(ObGeoAxisOrder axis_order,
                                       bool &need_reverse)
{
  int ret = OB_SUCCESS;

  switch (axis_order) {
    case ObGeoAxisOrder::LONG_LAT: {
      need_reverse = false;
      break;
    }
    case ObGeoAxisOrder::LAT_LONG: {
      need_reverse = true;
      break;
    }
    case ObGeoAxisOrder::SRID_DEFINED: {
      break;
    }
    default: {
      ret = OB_ERR_UNEXPECTED;
      break;
    }
  }

  return ret;
}

int ObGeoExprUtils::check_empty(ObGeometry *geo,
                                bool &is_empty)
{
  INIT_SUCC(ret);
  is_empty = false;
  if (ObGeoTypeUtil::is_3d_geo_type(geo->type())) {
    ObGeometry3D *geo3D = reinterpret_cast<ObGeometry3D *>(geo);
    if (OB_FAIL(geo3D->check_empty(is_empty))) {
    }
  } else if (ObGeoTypeUtil::is_multi_geo_type(geo->type())) {
    ObGeoCheckEmptyVisitor check_empty_visitor;
    if (OB_FAIL(geo->do_visit(check_empty_visitor))) {
    } else {
      is_empty = check_empty_visitor.get_result();
    }
  } else {
    is_empty = geo->is_empty();
  }
  return ret;
}

int ObGeoExprUtils::parse_srid(const ObString &srid_str,
                               uint32_t &srid)
{
  int ret = OB_SUCCESS;
  uint64_t pos = 0;
  const uint64_t end = srid_str.length();
  uint64_t str_start_pos = 0;
  ObString srid_keyword;
  ObString srid_value;

  while(pos < end && isspace(srid_str[pos])) {
    pos++;
  }
  str_start_pos = pos;
  // parse srid keyword
  while(pos < end && (isalpha(srid_str[pos]))) {
    pos++;
  }
  if (str_start_pos == pos) {
    ret = OB_ERR_GIS_INVALID_DATA;
  } else {
    srid_keyword.assign_ptr(srid_str.ptr()+str_start_pos, pos-str_start_pos);
  }

  // parse srid value
  if (OB_FAIL(ret)) {
  } else if ('=' != srid_str[pos++]) {
    ret = OB_ERR_GIS_INVALID_DATA;
  } else {
    str_start_pos = pos;
    while(pos < end && (isdigit(srid_str[pos]))) {
      pos++;
    }
    if (str_start_pos == pos) {
      ret = OB_ERR_GIS_INVALID_DATA;
    } else {
      srid_value.assign_ptr(srid_str.ptr()+str_start_pos, pos-str_start_pos);
    }
  }

  if (OB_SUCC(ret)) {
    while(pos < end && isspace(srid_str[pos])) {
      pos++;
    }
    if (pos < end) {
      // with extra tail char
      ret = OB_ERR_GIS_INVALID_DATA;
    } else if (srid_keyword.case_compare(ObString("srid"))) {
      ret = OB_ERR_GIS_INVALID_DATA;
    } else {
      int err = 0;
      uint64_t val = 0;
      val = ObCharset::strntoull(srid_value.ptr(), srid_value.length(), 10, &err);
      if (err == 0) {
        if (val > UINT_MAX32) {
          ret = OB_ERR_GIS_INVALID_DATA;
        } else {
          srid = val;
        }
      } else {
        ret = OB_ERR_GIS_INVALID_DATA;
      }
    }
  }

  return ret;
}

int ObGeoExprUtils::get_box_bestsrid(ObGeogBox *geo_box1,
                                     ObGeogBox *geo_box2,
                                     int32 &bestsrid)
{
  int ret = OB_SUCCESS;
  double width = 0.0;
  double height = 0.0;
  ObPoint2d center;
  ObGeogBox geo_box;

  if (OB_ISNULL(geo_box1)) {
    ret = OB_ERR_NULL_VALUE;
  } else {
    geo_box = *geo_box1;
    if (geo_box2 != NULL) {
      ObGeoBoxUtil::box_union(*geo_box2, geo_box);
    }
    ObGeoBoxUtil::get_box_center(geo_box, center);
    width = 180.0 * ObGeoBoxUtil::caculate_box_angular_width(geo_box) / M_PI;
    height = 180.0 * ObGeoBoxUtil::caculate_box_angular_height(geo_box) / M_PI;
  }

  const double UTM_ZONE_GAP = 6.0;
  const uint8_t UTM_ZONE_NUM = 60;
  bestsrid = SRID_WORLD_MERCATOR_PG;
  if (OB_FAIL(ret)) {
    // do nothing
  } else if (height < 45.0 && center.y > 70.0) {
    bestsrid = SRID_NORTH_LAMBERT_PG;
  } else if (height < 45.0 && center.y <= -70.0) {
    bestsrid = SRID_SOUTH_LAMBERT_PG;
  } else if (width < UTM_ZONE_GAP) {
    uint32_t utm_zone = floor((center.x + 180.0) / UTM_ZONE_GAP);
    if (utm_zone >= UTM_ZONE_NUM) {
      utm_zone = UTM_ZONE_NUM - 1;
    }
    if (center.y < 0.0) {
      bestsrid = SRID_SOUTH_UTM_START_PG + utm_zone;
    } else {
      bestsrid = SRID_NORTH_UTM_START_PG + utm_zone;
    }
  } else if (height < 25.0) {
    int32_t x_zone = -1;
    int32_t y_zone = floor(center.y / 30.0) + 3;
    if (width < 30.0 && (y_zone == 2 || y_zone == 3)) {
      x_zone = floor(center.x / 30.0) + 6;
    } else if (width < 45.0 && (y_zone == 1 || y_zone == 4)) {
      x_zone = floor(center.x / 45.0) + 4;
    } else if (width < 90.0 && (y_zone == 0 || y_zone == 5)) {
      x_zone = floor(center.x / 90.0) + 2;
    }
    if (x_zone != -1) {
      bestsrid = SRID_LAEA_START_PG + 20 * y_zone + x_zone;
    }
  }

  return ret;
}

int ObGeoExprUtils::normalize_wkb(const ObSrsItem *srs,
                                  ObString &wkb,
                                  ObIAllocator &allocator,
                                  ObGeometry *&geo)
{
  int ret = OB_SUCCESS;

  if (OB_NOT_NULL(srs) 
      && (srs->is_geographical_srs() || srs->is_lat_long_order())) {
    // points in geom need to be normalized
    ObGeoNormalizeVisitor normalize_visitor(srs);
    ObGeoErrLogInfo log_info;
    if (OB_FAIL(ObGeoTypeUtil::build_geometry(allocator, wkb, geo, srs, log_info, ObGeoBuildFlag::GEO_ALLOW_3D))) {
    } else if (OB_FAIL(geo->do_visit(normalize_visitor))) {
    } else {
      // do nothing
      ObString wkb(geo->length(), geo->val());
    }
  }

  return ret;
}

// for st_transform, normalize wkb inplace accord to proj4text
int ObGeoExprUtils::normalize_wkb(ObString &proj4text,
                                  ObGeometry *geo)
{
  int ret = OB_SUCCESS;
  ObString trimed_proj4text = proj4text.trim();
  const char *lon_lat_alias[] = {"+proj=latlon", "+proj=latlong", "+proj=longlat", "+proj=lonlat"};
  bool is_lon_lat = false;

  for(int i = 0; i < ARRAYSIZEOF(lon_lat_alias) && !is_lon_lat; i++) {
    is_lon_lat = trimed_proj4text.prefix_match_ci(lon_lat_alias[i]);
  }
  if (is_lon_lat) {
    ObGeoNormalizeVisitor normalize_visitor(NULL, true);
    if (OB_FAIL(geo->do_visit(normalize_visitor))) {
    }
  }

  return ret;
}

// for st_transform, denormalize wkb inplace accord to proj4text
int ObGeoExprUtils::denormalize_wkb(ObString &proj4text,
                                    ObGeometry *geo)
{
  int ret = OB_SUCCESS;
  ObString trimed_proj4text = proj4text.trim();
  const char *lon_lat_alias[] = {"+proj=latlon", "+proj=latlong", "+proj=longlat", "+proj=lonlat"};
  bool is_lon_lat = false;

  for(int i = 0; i < ARRAYSIZEOF(lon_lat_alias) && !is_lon_lat; i++) {
    is_lon_lat = trimed_proj4text.prefix_match_ci(lon_lat_alias[i]);
  }
  if (is_lon_lat) {
    ObGeoDeNormalizeVisitor denormalize_visitor;
    if (OB_FAIL(geo->do_visit(denormalize_visitor))) {
    }
  }

  return ret;
}

int ObGeoExprUtils::geo_to_wkb(ObGeometry &geo,
                               const ObExpr &expr,
                               ObEvalCtx &ctx,
                               const ObSrsItem *srs_item,
                               ObString &res_wkb,
                               uint32_t srs_id /* = 0 */)
{
  int ret = OB_SUCCESS;
  if (ObGeoTypeUtil::is_3d_geo_type(geo.type())) {
    if (OB_FAIL(geo_to_3d_wkb(geo, expr, ctx, srs_item, res_wkb, srs_id))) {
    }
  } else {
    if (OB_FAIL(geo_to_2d_wkb(geo, expr, ctx, srs_item, res_wkb, srs_id))) {
    }
  }
  return ret;
}

int ObGeoExprUtils::geo_to_2d_wkb(ObGeometry &geo,
                                  const ObExpr &expr,
                                  ObEvalCtx &ctx,
                                  const ObSrsItem *srs_item,
                                  ObString &res_wkb,
                                  uint32_t srs_id /* = 0 */)
{
  int ret = OB_SUCCESS;
  ObGeoWkbSizeVisitor wkb_size_visitor;

  if (OB_FAIL(geo.do_visit(wkb_size_visitor))) {
  } else {
    // swkb format : srid + version + wkb
    int64_t res_size = WKB_OFFSET + wkb_size_visitor.geo_size();
    char *res_buf = nullptr;
    int64_t res_buf_len = 0;
    ObDatum tmp_res;
    ObTextStringDatumResult str_result(expr.datum_meta_.type_, &expr, &ctx, &tmp_res);
    if (OB_FAIL(str_result.init(res_size, nullptr))) {
    } else if (OB_FAIL(str_result.get_reserved_buffer(res_buf, res_buf_len))) {
    } else if (res_buf_len < res_size) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      uint32_t srid = srs_item == NULL ? srs_id : srs_item->get_srid();
      ObGeoWkbByteOrderUtil::write<uint32_t>(res_buf, srid);
      uint8_t encode_ver = ENCODE_GEO_VERSION(geo.get_version());
      *(res_buf + WKB_GEO_SRID_SIZE) = encode_ver;
      ObString wkb_nosrid_buf(res_size, WKB_OFFSET, res_buf);
      ObGeoWkbVisitor wkb_visitor(srs_item, &wkb_nosrid_buf);
      if (OB_FAIL(geo.do_visit(wkb_visitor))) {
      } else if (OB_FAIL(str_result.lseek(res_size, 0))) {
      } else {
        str_result.get_result_buffer(res_wkb);
      }
    }
  }

  return ret;
}


int ObGeoExprUtils::geo_to_3d_wkb(common::ObGeometry &geo,
                                  const ObExpr &expr,
                                  ObEvalCtx &ctx,
                                  const common::ObSrsItem *srs_item,
                                  common::ObString &res_wkb,
                                  uint32_t srs_id /*= 0 */)
{
  int ret = OB_SUCCESS;
  if (!ObGeoTypeUtil::is_3d_geo_type(geo.type())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObString no_srid_wkb = geo.to_wkb();
    int64_t res_size = WKB_OFFSET + no_srid_wkb.length();
    ObDatum tmp_res;  // not used
    char *res_buf = nullptr;
    int64_t res_buf_len = 0;
    ObTextStringDatumResult str_result(expr.datum_meta_.type_, &expr, &ctx, &tmp_res);
    if (OB_FAIL(str_result.init(res_size, nullptr))) {
    } else if (OB_FAIL(str_result.get_reserved_buffer(res_buf, res_buf_len))) {
    } else if (res_buf_len < res_size) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      uint32_t srid = srs_item == NULL ? srs_id : srs_item->get_srid();
      ObGeoWkbByteOrderUtil::write<uint32_t>(res_buf, srid);
      uint8_t encode_ver = ENCODE_GEO_VERSION(geo.get_version());
      *(res_buf + WKB_GEO_SRID_SIZE) = encode_ver;
      if (OB_FAIL(str_result.lseek(WKB_OFFSET, 0))) {
      } else if (OB_FAIL(str_result.append(no_srid_wkb))) {
      } else {
        str_result.get_result_buffer(res_wkb);
      }
    }
  }
  return ret;
}

void ObGeoExprUtils::geo_func_error_handle(int error_ret, const char* func_name)
{
  if (error_ret == OB_INVALID_ARGUMENT) {
    LOG_USER_ERROR(OB_INVALID_ARGUMENT, func_name);
  } else if (error_ret == OB_OPERATE_OVERFLOW) {
    // about (-9.2233720368547758e+18, 9.2233720368547758e+18)
    LOG_USER_ERROR(OB_OPERATE_OVERFLOW, "coordinate", func_name);
  }
}

int ObGeoExprUtils::zoom_in_geos_for_relation(const ObSrsItem *srs, ObGeometry &geo1, ObGeometry &geo2, bool is_geo1_cached, bool is_geo2_cached)
{
  int ret = OB_SUCCESS;
  uint32_t zoom_in_value1 = 0;
  uint32_t zoom_in_value2 = 0;
  if (geo1.get_srid() != geo2.get_srid()) {
    ret = OB_ERR_GIS_INVALID_DATA;
  } else if (OB_ISNULL(srs) || !srs->is_geographical_srs()) {
    // do not zoom cartesian geometry
  } else {
    ObGeoZoomInVisitor zoom_in_visitor(0, true);
    if (is_geo1_cached) {
    } else if (OB_FAIL(geo1.do_visit(zoom_in_visitor))) {
    } else {
      zoom_in_value1 = zoom_in_visitor.get_zoom_in_value();
      zoom_in_visitor.set_zoom_in_value(0);
    }
    
    if (OB_FAIL(ret) || is_geo2_cached) { // do nothing
    } else if (OB_FAIL(geo2.do_visit(zoom_in_visitor))) {
    } else {
      zoom_in_value2 = zoom_in_visitor.get_zoom_in_value();
    }

    if (OB_SUCC(ret) && (zoom_in_value1 > 0 || zoom_in_value2 > 0)) {
      uint32_t zoom_in = zoom_in_value1 > zoom_in_value2 ? zoom_in_value1 : zoom_in_value2;
      zoom_in_visitor.set_is_calc_zoom(false);
      zoom_in_visitor.set_zoom_in_value(zoom_in);
      if (OB_FAIL(geo1.do_visit(zoom_in_visitor))) {
      } else if (OB_FAIL(geo2.do_visit(zoom_in_visitor))) {
      }
    }
  }
  return ret;
}

int ObGeoExprUtils::reverse_coordinate(ObGeometry *geo, const char *func_name)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(geo)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (ObGeoTypeUtil::is_3d_geo_type(geo->type())) {
    ObGeometry3D *geo_3d  = static_cast<ObGeometry3D *>(geo);
    if (OB_FAIL(geo_3d->reverse_coordinate())) {
    }
  } else {
    ObGeoReverseCoordinateVisitor rcoord_visitor;
    if (OB_FAIL(geo->do_visit(rcoord_visitor))) {
      ret = OB_ERR_GIS_INVALID_DATA;
      LOG_USER_ERROR(OB_ERR_GIS_INVALID_DATA, func_name);
    }
  }
  return ret;
}

int ObGeoExprUtils::ob_geo_find_unit(const ObGeoUnit *units, const ObString &name, double &factor)
{
  INIT_SUCC(ret);
  int begin = 0;
  int end = sizeof(OB_GEO_UNITS)/sizeof(ObGeoUnit) - 1;
  bool is_found = false;
  while (begin <= end && !is_found) {
    int mid = begin + (end - begin) / 2;
    const int cmp_len = MIN(strlen(units[mid].name), name.length());
    int cmp_res = strncasecmp(units[mid].name, name.ptr(), cmp_len);
    if (cmp_res > 0) {
      end = mid - 1;
    } else if (cmp_res < 0) {
      begin = mid + 1;
    } else {
      if (name.length() == strlen(units[mid].name)) {
        is_found = true;
        factor = units[mid].factor;
      } else if (name.length() > strlen(units[mid].name)) {
        begin = mid + 1;
      } else {
        end = mid - 1;
      }
    }
  }

  if (!is_found) {
    ret = OB_ERR_UNIT_NOT_FOUND;
    // Bound diagnostic text independently of SQL input size.
    char name_str[256];
    const int32_t name_len = MIN(name.length(), static_cast<int32_t>(sizeof(name_str) - 1));
    MEMCPY(name_str, name.ptr(), name_len);
    name_str[name_len] = '\0';
    LOG_USER_ERROR(OB_ERR_UNIT_NOT_FOUND, name_str);
  }
  return ret;
}

int ObGeoExprUtils::length_unit_conversion(const ObString &unit_str, const ObSrsItem *srs, 
                                          double in_num, double &out_num)
{
  int ret = OB_SUCCESS;
  double factor = 0.0;
  if (OB_ISNULL(srs) || srs->get_srid() == 0) {
    ret = OB_ERR_GEOMETRY_IN_UNKNOWN_LENGTH_UNIT;
    // Bound diagnostic text independently of SQL input size.
    char name_str[256];
    const int32_t name_len = MIN(unit_str.length(), static_cast<int32_t>(sizeof(name_str) - 1));
    MEMCPY(name_str, unit_str.ptr(), name_len);
    name_str[name_len] = '\0';
    LOG_USER_ERROR(OB_ERR_GEOMETRY_IN_UNKNOWN_LENGTH_UNIT, N_ST_DISTANCE, name_str);
  } else if (OB_FAIL(ob_geo_find_unit(OB_GEO_UNITS, unit_str, factor))) {
  } else {
    out_num = in_num * (srs->linear_uint() / factor);
  }
  return ret;
}

int ObGeoExprUtils::get_input_geometry(const char* func_name, MultimodeAlloctor &allocator, ObDatum *gis_datum, ObEvalCtx &ctx, ObExpr *gis_arg,
    common::ObSrsCacheGuard &srs_guard, const ObSrsItem *&srs, ObGeometry *&geo)
{
  int ret = OB_SUCCESS;
  ObString wkb = gis_datum->get_string();
  ObGeoType type = ObGeoType::GEOTYPEMAX;
  uint32_t srid = -1;
  if (OB_FAIL(ObTextStringHelper::read_real_string_data_with_copy(ctx.exec_ctx_, allocator,
          *gis_datum,
          gis_arg->datum_meta_,
          gis_arg->obj_meta_.has_lob_header(),
          wkb))) {
  } else if (OB_FAIL(ObGeoTypeUtil::get_type_srid_from_wkb(wkb, type, srid))) {
    if (ret == OB_ERR_GIS_INVALID_DATA) {
      LOG_USER_ERROR(OB_ERR_GIS_INVALID_DATA, func_name);
    }
  } else if (OB_FAIL(ObGeoExprUtils::get_srs_item(
                  ctx, srs_guard, wkb, srs, true, func_name))) {
  } else if (OB_FAIL(ObGeoExprUtils::build_geometry(allocator,
                  wkb,
                  geo,
                  srs,
                  func_name,
                  ObGeoBuildFlag::GEO_ALLOW_3D_DEFAULT | GEO_NOT_COPY_WKB))) {
  }
  return ret;
}

int ObGeoExprUtils::union_polygons(
    lib::MemoryContext &mem_ctx, const ObGeometry &poly, ObGeometry *&polygons_union)
{
  int ret = OB_SUCCESS;
  ObGeometry *union_res = nullptr;
  ObGeoEvalCtx union_ctx(mem_ctx);
  if (OB_FAIL(union_ctx.append_geo_arg(&poly))) {
  } else if (OB_FAIL(union_ctx.append_geo_arg(polygons_union))) {
  } else if (OB_FAIL(ObGeoFunc<ObGeoFuncType::Union>::geo_func::eval(union_ctx, union_res))) {
  } else {
    polygons_union = union_res;
  }
  return ret;
}

int ObGeoExprUtils::make_valid_polygon(ObGeometry *poly, lib::MemoryContext &mem_ctx, ObGeometry *&valid_poly)
{
  int ret = OB_SUCCESS;
  ObGeoEvalCtx gis_context(mem_ctx);
  ObIAllocator &allocator = mem_ctx->get_arena_allocator();
  int res_unused = 0;
  if (OB_ISNULL(poly)
      || (poly->type() != ObGeoType::POLYGON && poly->type() != ObGeoType::MULTIPOLYGON)) {
    ret = OB_ERR_GIS_INVALID_DATA;
  } else if (OB_FAIL(gis_context.append_geo_arg(poly))) {
  } else if (OB_FAIL(ObGeoFunc<ObGeoFuncType::Correct>::geo_func::eval(
                 gis_context, res_unused))) {
  } else if (poly->type() == ObGeoType::POLYGON) {
    if (OB_FAIL(make_valid_polygon_inner(static_cast<ObCartesianPolygon&>(*poly),
                                                        mem_ctx, valid_poly))) {
    } 
  } else {
    ObCartesianMultipolygon &mpy = *reinterpret_cast<ObCartesianMultipolygon *>(poly);
    for (uint32_t i = 0; OB_SUCC(ret) && i < mpy.size(); ++i) {
      ObGeometry *valid_inner_poly = nullptr;
      if (OB_FAIL(make_valid_polygon_inner(mpy[i], mem_ctx, valid_inner_poly))) {
      } else if (OB_NOT_NULL(valid_inner_poly)) {
        if (OB_ISNULL(valid_poly)) {
          valid_poly = valid_inner_poly;
        } else if (!valid_inner_poly->is_empty()
                   && OB_FAIL(union_polygons(mem_ctx, *valid_inner_poly, valid_poly))) {
        }
      }
    }
  }
  return ret;
}

int ObGeoExprUtils::make_valid_polygon_inner(
    ObCartesianPolygon &poly, lib::MemoryContext &mem_ctx, ObGeometry *&valid_poly)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator &allocator = mem_ctx->get_arena_allocator();
  if (!poly.empty() && poly.inner_ring_size() != 0) {
    ObCartesianPolygon tmp_ext_poly;
    tmp_ext_poly.exterior_ring() = poly.exterior_ring();
    ObGeometry *holes_union = nullptr;
    ObGeometry *shells_union = nullptr;
    for (uint32_t i = 0; OB_SUCC(ret) && i < poly.inner_ring_size(); ++i) {
      ObCartesianPolygon tmp_poly;
      tmp_poly.exterior_ring() = poly.inner_ring(i);
      bool is_intersects = false;
      ObGeoEvalCtx intersects_ctx(mem_ctx);
      int res_unused;
      if (OB_FAIL(intersects_ctx.append_geo_arg(&tmp_poly))) {
      } else if (OB_FAIL(ObGeoFunc<ObGeoFuncType::Correct>::geo_func::eval(intersects_ctx, res_unused))) {
      } else if (OB_FAIL(intersects_ctx.append_geo_arg(&tmp_ext_poly))) {
      } else if (OB_FAIL(ObGeoFunc<ObGeoFuncType::Intersects>::geo_func::eval(
                    intersects_ctx, is_intersects))) {
      } else if (is_intersects) {
        // holes
        if (OB_ISNULL(holes_union)) {
          ObCartesianPolygon *holes = OB_NEWx(ObCartesianPolygon, &allocator, tmp_poly);
          if (OB_ISNULL(holes)) {
            ret = OB_ALLOCATE_MEMORY_FAILED;
          } else {
            holes_union = holes;
          }
        } else if (OB_FAIL(union_polygons(mem_ctx, *&tmp_poly, holes_union))) {
        }
      } else {
        // shells
        if (OB_ISNULL(shells_union)) {
          ObCartesianPolygon *shells = OB_NEWx(ObCartesianPolygon, &allocator, tmp_poly);
          if (OB_ISNULL(shells)) {
            ret = OB_ALLOCATE_MEMORY_FAILED;
          } else {
            shells_union = shells;
          }
        } else if (OB_FAIL(union_polygons(mem_ctx, *&tmp_poly, shells_union))) {
        }
      }
    }
    if (OB_FAIL(ret)) {
    } else if (OB_ISNULL(holes_union)) {
      holes_union = &tmp_ext_poly;
    } else {
      ObGeoEvalCtx diff_ctx(mem_ctx);
      ObGeometry *diff_holes = nullptr;
      if (OB_FAIL(diff_ctx.append_geo_arg(&tmp_ext_poly))) {
      } else if (OB_FAIL(diff_ctx.append_geo_arg(holes_union))) {
      } else if (OB_FAIL(ObGeoFunc<ObGeoFuncType::SymDifference>::geo_func::eval(diff_ctx, diff_holes))) {
      } else {
        holes_union = diff_holes;
      }
    }
    if (OB_FAIL(ret)) {
    } else if (OB_NOT_NULL(shells_union)
              && OB_FAIL(union_polygons(mem_ctx, *shells_union, holes_union))) {
    } else {
      if (holes_union->type() == ObGeoType::MULTIPOLYGON
         && static_cast<ObCartesianMultipolygon*>(holes_union)->size() == 1) {
        valid_poly = &static_cast<ObCartesianMultipolygon*>(holes_union)->front();
      } else {
        valid_poly = holes_union;
      }
    }
  } else if (!poly.empty() && poly.inner_ring_size() == 0) {
    ObGeoEvalCtx dissol_ctx(mem_ctx);
    ObGeometry *diff_holes;
    if (OB_FAIL(dissol_ctx.append_geo_arg(&poly))) {
    } else if (OB_FAIL(ObGeoFunc<ObGeoFuncType::DissolvePolygon>::geo_func::eval(dissol_ctx, diff_holes))) {
    } else {
      valid_poly = diff_holes;
    }
  } else if (poly.empty()) {
    valid_poly = &poly;
  } else {
    int unused = 0;
    ObGeoEvalCtx gis_context(mem_ctx);
    if (OB_FAIL(gis_context.append_geo_arg(&poly))) {
    } else if (OB_FAIL(
            ObGeoFunc<ObGeoFuncType::Correct>::geo_func::eval(gis_context, unused))) {
    } else {
      valid_poly = &poly;
    }
  }
  return ret;
}
ObGeoConstParamCache* ObGeoExprUtils::get_geo_constParam_cache(const uint64_t& id, ObExecContext *exec_ctx)
{
  INIT_SUCC(ret);
  ObGeoConstParamCache* cache_ctx = NULL;
  uint64_t data_version = 0;
  if (ObExpr::INVALID_EXP_CTX_ID != id) {
    cache_ctx = static_cast<ObGeoConstParamCache*>(exec_ctx->get_expr_op_ctx(id));
    if (OB_ISNULL(cache_ctx)) {
      // if geoparamcache not exist, create one
      void *cache_ctx_buf = NULL;
      if (OB_FAIL(exec_ctx->create_expr_op_ctx(id, sizeof(ObGeoConstParamCache), cache_ctx_buf))) {
      } else if (OB_ISNULL(cache_ctx_buf)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        cache_ctx = new (cache_ctx_buf) ObGeoConstParamCache(&exec_ctx->get_allocator());
      }
    }
  }
  return cache_ctx;
}

void ObGeoExprUtils::expr_get_const_param_cache(ObGeoConstParamCache* const_param_cache, ObGeometry *&geo, uint32_t& srid, bool& is_geo_cached, int cache_idx)
{
  if (OB_NOT_NULL(const_param_cache)) {
    geo = const_param_cache->get_const_param_cache(cache_idx);
    if (geo != NULL) {
      srid = geo->get_srid();
      is_geo_cached = true;
    }
  }
}

int ObGeoExprUtils::expr_prepare_build_geometry(ObExecContext &exec_ctx,
                                                MultimodeAlloctor &allocator,
                                                const ObDatum &datum,
                                                const ObExpr &gis_arg,
                                                ObString &wkb,
                                                ObGeoType &type,
                                                uint32_t &srid)
{
  INIT_SUCC(ret);
  if (OB_FAIL(ObTextStringHelper::read_real_string_data(exec_ctx, allocator, datum,
            gis_arg.datum_meta_, gis_arg.obj_meta_.has_lob_header(), wkb))) {
  } else if (OB_FAIL(ObGeoTypeUtil::get_type_srid_from_wkb(wkb, type, srid))) {
  } 
  return ret;
}

void ObGeoExprUtils::init_box_by_cache(ObGeogBox *&box_ptr, ObGeogBox& box, ObCachedGeom* cache_geo)
{
  if (OB_NOT_NULL(cache_geo)) {
    box.xmax = cache_geo->get_x_max();
    box.xmin = cache_geo->get_x_min();
    box_ptr = &box;
  }
}


ObGeoConstParamCache::~ObGeoConstParamCache()
{
    if (OB_NOT_NULL(cached_param1_)) {
      cached_param1_->destroy_cache();
      cached_param1_ = nullptr;
    }
    if (OB_NOT_NULL(cached_param2_)) {
      cached_param2_->destroy_cache();
      cached_param1_ = nullptr;
    }
  }

ObGeometry * ObGeoConstParamCache::get_const_param_cache(int arg_idx)
{
  ObGeometry * res = nullptr;
  INIT_SUCC(ret);
  if (arg_idx == 1) {
    res = param2_;
  } else if (arg_idx == 0) {
    res = param1_;
  }
  return res;
}

ObCachedGeom *ObGeoConstParamCache::get_cached_geo(int arg_idx)
{
  ObCachedGeom *res = nullptr;
  if (arg_idx == 1) {
    res = cached_param2_;
  } else if (arg_idx == 0) {
    res = cached_param1_;
  }
  return res;
}

int ObGeoConstParamCache::add_const_param_cache(int arg_idx, const common::ObGeometry &cache)
{
  INIT_SUCC(ret);
  ObGeometry *geo = nullptr;
  ObString data;
  if (OB_FAIL(ObGeoTypeUtil::create_geo_by_type(*allocator_, cache.type(), cache.crs() == ObGeoCRS::Geographic, true, geo))) {
  } else if (OB_FAIL(ob_write_string(*allocator_, ObString(cache.length(), cache.val()), data))) {
  } else {
    geo->set_data(data);
    geo->set_srid(cache.get_srid());
    if (arg_idx == 0) {
      param1_ = geo;
    } else if (arg_idx == 1) {
      param2_ = geo;
    }
  }
  return ret;
}

int ObGeoExprUtils::create_3D_empty_collection(ObIAllocator &allocator, uint32_t srid, bool is_3d, bool is_geog, ObGeometry *&geo)
{
  int ret = OB_SUCCESS;
  ObString empty_wkt = is_3d ? "GEOMETRYCOLLECTION Z EMPTY" : "GEOMETRYCOLLECTION EMPTY";
  if (OB_FAIL(ObWktParser::parse_wkt(allocator, empty_wkt, geo, true, is_geog))) {
  } else {
    geo->set_srid(srid);
  }
  return ret;
}

// ob_obj_cast.cpp string_double does not return error
// when empty string is converted to double in mysql mode
int ObGeoExprUtils::string_to_double(const common::ObString &in_str, ObCollationType cs_type,
                                        double &res)
{
  int ret = OB_SUCCESS;
  if (in_str.empty()) {
    ret = OB_ERR_DOUBLE_TRUNCATED;
  } else {
    int err = 0;
    char *endptr = NULL;
    double out_val = ObCharset::strntodv2(in_str.ptr(), in_str.length(), &endptr, &err);
    if (EOVERFLOW == err && (-DBL_MAX == out_val || DBL_MAX == out_val)) {
      ret = OB_DATA_OUT_OF_RANGE;
    } else {
      if (OB_FAIL(check_convert_str_err(in_str.ptr(), endptr, in_str.length(), err, cs_type))) {
        ret = OB_ERR_DOUBLE_TRUNCATED;
      } else {
        res = out_val;
      }
    }
  }
  return ret;
}

void ObGeoConstParamCache::add_cached_geo(int arg_idx, common::ObCachedGeom *cache)
{
  if (arg_idx == 0) {
    cached_param1_ = cache;
  } else if (arg_idx == 1) {
    cached_param2_ = cache;
  }
}

int ObGeoExprUtils::get_intersects_res(ObGeometry &geo1, ObGeometry &geo2, 
                                      ObExpr *gis_arg1, ObExpr *gis_arg2,
                                      ObGeoConstParamCache* const_param_cache, 
                                      const ObSrsItem *srs,
                                      lib::MemoryContext *mem_ctx, bool& res)
{
  INIT_SUCC(ret);
  ObGeoEvalCtx gis_context(*mem_ctx);
  ObArenaAllocator &temp_allocator = (*mem_ctx)->get_arena_allocator();
  bool result = false;
  if (OB_FAIL(gis_context.append_geo_arg(&geo1)) || OB_FAIL(gis_context.append_geo_arg(&geo2))) {
  } else {
    ObCachedGeom *cache_geo = NULL;
    ObGeometry *geo;
    if (OB_NOT_NULL(const_param_cache)) {
      if (gis_arg1->is_static_const_) {
        cache_geo = const_param_cache->get_cached_geo(0);
        if (cache_geo == NULL 
          && OB_FAIL(ObGeoTypeUtil::create_cached_geometry(*const_param_cache->get_allocator(),
                                                            temp_allocator,
                                                            const_param_cache->get_const_param_cache(0),
                                                            srs,
                                                            cache_geo))) {
        } else {
          geo = &geo2;
          const_param_cache->add_cached_geo(0, cache_geo);
        }
      } else if (gis_arg2->is_static_const_) {
        cache_geo = const_param_cache->get_cached_geo(1);
        if (cache_geo == NULL 
          && OB_FAIL(ObGeoTypeUtil::create_cached_geometry(*const_param_cache->get_allocator(),
                                                            temp_allocator,
                                                            const_param_cache->get_const_param_cache(1),
                                                            srs,
                                                            cache_geo))) {
        } else {
          geo = &geo1;
          const_param_cache->add_cached_geo(1, cache_geo);
        }
      }
    }

    if (OB_FAIL(ret)) {
    } else if (OB_NOT_NULL(cache_geo)) {
      if (OB_FAIL(cache_geo->intersects(*geo, gis_context, result))) {
      } else {
        res = result;
      }
    } else if (ObGeoTypeUtil::use_point_polygon_short_circuit(geo1, geo2, ObGeoPredicate::INTERSECTS)) {
      result = false;
      if (OB_FAIL(ObGeoTypeUtil::get_point_polygon_res(&geo1, &geo2, ObGeoPredicate::INTERSECTS, result))) {
      }
    } else if (OB_FAIL(ObGeoFunc<ObGeoFuncType::Intersects>::geo_func::eval(gis_context, result))) {
      ObGeoExprUtils::geo_func_error_handle(ret, N_ST_INTERSECTS);
    } else if (geo1.type() == ObGeoType::POINT
                    && geo2.type() == ObGeoType::POINT
                    && result == true
                    && OB_FAIL(ObGeoTypeUtil::eval_point_box_intersects(srs, &geo1, &geo2, result))) {
    } 
    if (OB_FAIL(ret)) {
    } else {
      res = result;
    }
  }
  return ret;
}


} // sql
} // oceanbase
