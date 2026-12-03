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
#include "common/udt/ob_map_type.h"
#include "sql/engine/expr/ob_expr_map.h"
#include <map>
#include "sql/engine/expr/ob_expr_result_type_util.h"
#include "sql/engine/expr/ob_array_expr_utils.h"
#include "sql/engine/ob_exec_context.h"

using namespace oceanbase::common;
using namespace oceanbase::sql;
using namespace oceanbase::omt;

namespace oceanbase
{
namespace sql
{
ObExprMap::ObExprMap(ObIAllocator &alloc)
    : ObFuncExprOperator(alloc, T_FUN_SYS_MAP, N_MAP, PARAM_NUM_UNKNOWN, VALID_FOR_GENERATED_COL, NOT_ROW_DIMENSION)
{
}

ObExprMap::ObExprMap(ObIAllocator &alloc,
                         ObExprOperatorType type,
                         const char *name,
                         int32_t param_num, 
                         int32_t dimension) : ObFuncExprOperator(alloc, type, name, param_num, VALID_FOR_GENERATED_COL, dimension) 
{
}

ObExprMap::~ObExprMap()
{
}

int ObExprMap::calc_result_typeN(ObExprResType& type,
                                   ObExprResType* types_stack,
                                   int64_t param_num,
                                   ObExprTypeCtx& type_ctx) const
{
  int ret = OB_SUCCESS;
  ObSQLSessionInfo *session = const_cast<ObSQLSessionInfo *>(type_ctx.get_session());
  ObExecContext *exec_ctx = OB_ISNULL(session) ? NULL : session->get_cur_exec_ctx();
  uint16_t subschema_id;

  uint16_t key_subid;
  uint16_t value_subid;
  if (OB_ISNULL(exec_ctx)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (param_num % 2 != 0) {
    ret = OB_ERR_PARAM_SIZE;
  } else if (param_num > MAX_ARRAY_ELEMENT_SIZE * 2) {
    ret = OB_SIZE_OVERFLOW;
    OB_LOG(WARN, "array element size exceed max", K(ret), K(param_num), K(MAX_ARRAY_ELEMENT_SIZE));
  } else if (OB_FAIL(deduce_element_type(exec_ctx, types_stack, param_num, key_subid, value_subid))) {
  } else if (OB_FAIL(ObArrayExprUtils::deduce_map_subschema_id(exec_ctx, key_subid, value_subid, subschema_id))) {
  } else {
    type.set_collection(subschema_id);
  }
  return ret;
}

int ObExprMap::eval_map(const ObExpr &expr, ObEvalCtx &ctx, ObDatum &res)
{
  int ret = OB_SUCCESS;
  ObEvalCtx::TempAllocGuard tmp_alloc_g(ctx);
  common::ObArenaAllocator &tmp_allocator = tmp_alloc_g.get_allocator();
  ObSubSchemaValue value;
  uint16_t subschema_id = expr.obj_meta_.get_subschema_id();
  const ObSqlCollectionInfo *coll_info = NULL;
  ObCollectionMapType *map_type = NULL;
  ObIArrayType *map_obj = NULL;

  if (OB_FAIL(ctx.exec_ctx_.get_sqludt_meta_by_subschema_id(subschema_id, value))) {
  } else if (value.type_ >= OB_SUBSCHEMA_MAX_TYPE) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(coll_info = reinterpret_cast<const ObSqlCollectionInfo *>(value.value_))) {
    ret = OB_ERR_NULL_VALUE;
  } else if (OB_ISNULL(map_type = dynamic_cast<ObCollectionMapType *>(coll_info->collection_meta_))) {
    ret = OB_ERR_NULL_VALUE;
  } else if (OB_FAIL(ObArrayTypeObjFactory::construct(tmp_allocator, *map_type, map_obj))) {
  } else {
    ObCollectionArrayType *key_type = dynamic_cast<ObCollectionArrayType *>(map_type->key_type_);
    ObCollectionArrayType *value_type = dynamic_cast<ObCollectionArrayType *>(map_type->value_type_);
    ObIArrayType *key_arr = dynamic_cast<ObMapType *>(map_obj)->get_key_array();
    ObIArrayType *value_arr = dynamic_cast<ObMapType *>(map_obj)->get_value_array();
    ObIArrayType *full_key_arr = NULL;
    ObCollectionBasicType *key_elem = NULL;
    uint32_t *idx_arr;
    uint32_t idx_count = 0;
    if (key_type->element_type_->type_id_ != ObNestedType::OB_BASIC_TYPE) {
      ret = OB_NOT_SUPPORTED;
    } else if (OB_ISNULL(key_elem = dynamic_cast<ObCollectionBasicType *>(key_type->element_type_))) {
      ret = OB_ERR_NULL_VALUE;
    } else if (OB_FAIL(key_arr->clone_empty(tmp_allocator, full_key_arr, false))) {
    } else if (OB_ISNULL(idx_arr = static_cast<uint32_t *>(tmp_allocator.alloc(expr.arg_cnt_ / 2 * sizeof(uint32_t))))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(construct_key_array(ctx, expr, key_elem->basic_meta_.get_obj_type(), full_key_arr, idx_arr, idx_count))) {
    }
    for (int i = 0; i < idx_count && OB_SUCC(ret); i++) {
      if (OB_FAIL(key_arr->insert_from(*full_key_arr, idx_arr[i] / 2))) {
      } else if (OB_FAIL(ObArrayExprUtils::add_elem_to_array(expr, ctx, tmp_allocator, value_type, value_arr, idx_arr[i] + 1))) {
      }
    } // end for
    if (OB_FAIL(ret)) {
    } else if (key_arr->size() != value_arr->size()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      dynamic_cast<ObMapType *>(map_obj)->set_size(key_arr->size());
      ObString res_str;
      if (OB_FAIL(ObArrayExprUtils::set_array_res(map_obj, map_obj->get_raw_binary_len(), expr, ctx, res_str))) {
      } else {
        res.set_string(res_str);
      }
    }
  }
  return ret;
}

int ObExprMap::deduce_element_type(ObExecContext *exec_ctx, ObExprResType* types_stack,
                                   int64_t param_num, uint16_t &key_subid, uint16_t &value_subid)
{
  int ret = OB_SUCCESS;
  uint16_t value_elem_subid = ObInvalidSqlType;
  ObExprResType coll_calc_type;
  ObDataType key_type;
  ObDataType value_type;
  key_type.meta_.set_utinyint(); // default type
  value_type.meta_.set_utinyint(); // default type
  bool is_first_value_elem = true;
  // calculate element type
  for (int64_t i = 0; i < param_num && OB_SUCC(ret); i++) {
    if (types_stack[i].is_null()) {
    } else if (i % 2 == 0) {
      // key param
      if (ob_is_collection_sql_type(types_stack[i].get_type())) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "collection type as map key");
      } else if (!ob_is_array_supported_type(types_stack[i].get_type())) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "array element type");
      } else if (ob_is_varbinary_or_binary(types_stack[i].get_type(), types_stack[i].get_collation_type())) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "array element in binary type");
      } else if (OB_FAIL(ObExprResultTypeUtil::get_deduce_element_type(types_stack[i], key_type))) {
      }
    } else {
      // value param
      if (ob_is_collection_sql_type(types_stack[i].get_type())) {
        // element is collection type
        if (is_first_value_elem) {
          is_first_value_elem = false;
          coll_calc_type = types_stack[i];
          value_elem_subid = types_stack[i].get_subschema_id();
          value_type.meta_.set_collection(value_elem_subid);
        } else if (value_elem_subid == ObInvalidSqlType) {
          ret = OB_ERR_INVALID_TYPE_FOR_OP;
        } else if (value_elem_subid != types_stack[i].get_subschema_id()) {
          ObExprResType tmp_calc_type;
          if (OB_FAIL(ObExprResultTypeUtil::get_array_calc_type(exec_ctx, coll_calc_type, types_stack[i], tmp_calc_type))) {
          } else {
            value_elem_subid = tmp_calc_type.get_subschema_id();
            coll_calc_type = tmp_calc_type;
            value_type.meta_.set_collection(value_elem_subid);
          }
        }
      } else if (value_elem_subid != ObInvalidSqlType) {
        ret = OB_ERR_INVALID_TYPE_FOR_OP;
      } else if (!ob_is_array_supported_type(types_stack[i].get_type())) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "array element type");
      } else if (ob_is_varbinary_or_binary(types_stack[i].get_type(), types_stack[i].get_collation_type())) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "array element in binary type");
      } else if (OB_FAIL(ObExprResultTypeUtil::get_deduce_element_type(types_stack[i], value_type))) {
      } else {
        is_first_value_elem = false;
      }
    }
  } // end for
  
  // set params calculate type
  for (int64_t i = 0; i < param_num && OB_SUCC(ret); i++) {
    if (types_stack[i].is_null()) {
    } else if (i % 2 == 0) {
      // key param
      if (types_stack[i].get_type() != key_type.get_obj_type()) {
        types_stack[i].set_calc_meta(key_type.get_meta_type());
        types_stack[i].set_calc_accuracy(key_type.get_accuracy());
      }
    } else {
      // value param
      if (value_elem_subid == ObInvalidSqlType) {
        // basic type
        if (types_stack[i].get_type() != value_type.get_obj_type()) {
          types_stack[i].set_calc_meta(value_type.get_meta_type());
          types_stack[i].set_calc_accuracy(value_type.get_accuracy());
        }
      } else {
        // collection type
        if (types_stack[i].get_subschema_id() != value_elem_subid) {
          types_stack[i].set_calc_meta(value_type.get_meta_type());
        }
      }
    }
  } // end for

  // get subschema id
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(exec_ctx->get_subschema_id_by_collection_elem_type(ObNestedType::OB_ARRAY_TYPE,
                                                                        key_type, key_subid))) {
  } else if (value_elem_subid == ObInvalidSqlType) {
    if (OB_FAIL(exec_ctx->get_subschema_id_by_collection_elem_type(ObNestedType::OB_ARRAY_TYPE,
                                                                   value_type, value_subid))) {
    }
  } else {
    if (OB_FAIL(ObArrayExprUtils::deduce_nested_array_subschema_id(exec_ctx, value_type, value_subid))) {
    }
  }
  return ret;
}

int ObExprMap::construct_key_array(ObEvalCtx &ctx, const ObExpr &expr,
                                   const ObObjType elem_type, ObIArrayType *&full_key_arr,
                                   uint32_t *&idx_arr, uint32_t &idx_count)
{
  int ret = OB_SUCCESS;
  auto collect = [&](auto &key_indexes, auto get_key) {
    int ret = OB_SUCCESS;
    for (uint32_t i = 0; i < expr.arg_cnt_ && OB_SUCC(ret); i += 2) {
      ObDatum *datum = nullptr;
      if (OB_FAIL(expr.args_[i]->eval(ctx, datum))) {
        LOG_WARN("failed to eval args", K(ret), K(i));
      } else if (OB_FAIL(ObArrayUtil::append(*full_key_arr, elem_type, datum))) {
        LOG_WARN("failed to append array value", K(ret), K(i));
      } else if (datum->is_null()) {
        idx_arr[0] = i;
        idx_count = 1;
      } else {
        key_indexes[get_key(*datum)] = i;
      }
    }
    return ret;
  };
  if (ObVarcharType == elem_type) {
    ret = map_detail::collect_key_indexes<ObString>(idx_arr, idx_count, collect,
        [](const ObDatum &key) { return key.get_string(); });
  } else {
    ret = map_detail::collect_numeric_key_indexes<ObDatum>(elem_type, idx_arr, idx_count, collect);
  }
  if (OB_SUCC(ret) && OB_FAIL(full_key_arr->init())) {
  }
  return ret;
}

int ObExprMap::cg_expr(ObExprCGCtx &expr_cg_ctx,
                         const ObRawExpr &raw_expr,
                         ObExpr &rt_expr) const
{
  UNUSED(expr_cg_ctx);
  UNUSED(raw_expr);
  rt_expr.eval_func_ = eval_map;
  return OB_SUCCESS;
}

} // namespace sql
} // namespace oceanbase
