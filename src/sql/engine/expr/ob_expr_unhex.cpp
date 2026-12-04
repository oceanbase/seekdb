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
#include "share/system_variable/ob_sys_var_class_type.h"
#include "sql/engine/expr/ob_expr_unhex.h"
#include "sql/engine/expr/ob_datum_cast.h"
#include "sql/engine/ob_exec_context.h"
#include "rust/sql_binding.h"

using namespace oceanbase::common;

namespace oceanbase
{
namespace sql
{

ObExprUnhex::ObExprUnhex(ObIAllocator &alloc)
    : ObStringExprOperator(alloc, T_FUN_SYS_UNHEX, N_UNHEX, 1, VALID_FOR_GENERATED_COL)
{
}

ObExprUnhex::~ObExprUnhex()
{
}

int ObExprUnhex::calc_result_type1(ObExprResType &type,
                                  ObExprResType &text,
                                  common::ObExprTypeCtx &type_ctx) const
{
  UNUSED(type_ctx);

  if (!ob_is_text_tc(text.get_type())) {
    text.set_calc_type(common::ObVarcharType);
  }

  if (ObTinyTextType == text.get_type()) {
    const int32_t MAX_TINY_TEXT_BUFFER_SIZE = 383;
    type.set_varbinary();
    type.set_length(MAX_TINY_TEXT_BUFFER_SIZE);
  } else if (ObTextType == text.get_type()
      || ObMediumTextType == text.get_type()
      || ObLongTextType == text.get_type()) {
    type.set_type(ObLongTextType);
    type.set_length(OB_MAX_LONGTEXT_LENGTH);
  } else {
    type.set_varchar();
    type.set_length(binding::unhex_declared_width(text.get_length()));
  }
  type.set_collation_level(common::CS_LEVEL_COERCIBLE);
  type.set_collation_type(common::CS_TYPE_BINARY);
  return OB_SUCCESS;
}

int ObExprUnhex::cg_expr(ObExprCGCtx &op_cg_ctx,
                         const ObRawExpr &raw_expr,
                         ObExpr &rt_expr) const
{
  int ret = OB_SUCCESS;
  UNUSED(op_cg_ctx);
  UNUSED(raw_expr);
  rt_expr.eval_func_ = ObExprUnhex::eval_unhex;

  return ret;
}

int ObExprUnhex::eval_unhex(const ObExpr &expr, ObEvalCtx &ctx, ObDatum &res_datum)
{
  int ret = OB_SUCCESS;
  ObDatum *param = NULL;
  bool has_set_res = false;
  if (OB_FAIL(expr.args_[0]->eval(ctx, param))) {
  } else if (param->is_null()) {
    res_datum.set_null();
  } else if (!ob_is_text_tc(expr.args_[0]->datum_meta_.type_)) {
    ret = ObDatumHexUtils::unhex(expr, param->get_string(), ctx, res_datum, has_set_res);
  } else { // text tc
    ObString str;
    ObEvalCtx::TempAllocGuard tmp_alloc_g(ctx);
    common::ObArenaAllocator &temp_allocator = tmp_alloc_g.get_allocator();
    if (OB_FAIL(ObTextStringHelper::read_real_string_data(ctx.exec_ctx_, temp_allocator, *param,
                expr.args_[0]->datum_meta_, expr.args_[0]->obj_meta_.has_lob_header(), str))) {
    } else {
      ret = ObDatumHexUtils::unhex(expr, str, ctx, res_datum, has_set_res);
    }
  }
  if (OB_FAIL(ret)) {
    // when ret is OB_ERR_INVALID_HEX_NUMBER and sql_mode is not strict return null
    if(OB_ERR_INVALID_HEX_NUMBER == ret) {
      ObCastMode default_cast_mode = CM_NONE;
      const ObSQLSessionInfo* session = ctx.exec_ctx_.get_my_session();
      ObSolidifiedVarsGetter helper(expr, ctx, ctx.exec_ctx_.get_my_session());
      ObSQLMode sql_mode = 0;
      if (OB_ISNULL(session)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(helper.get_sql_mode(sql_mode))) {
      } else if (FALSE_IT(ObSQLUtils::get_default_cast_mode(session->get_stmt_type(),
                                                            session->is_ignore_stmt(),
                                                            sql_mode,
                                                            default_cast_mode))) {
      } else if (CM_IS_WARN_ON_FAIL(default_cast_mode)) {
        ret = OB_SUCCESS;
        res_datum.set_null();
      } else {
        ret = OB_ERR_INVALID_HEX_NUMBER;
      }
    } else {
      //ret is other error code 
    }
  }
  return ret;
}

DEF_SET_LOCAL_SESSION_VARS(ObExprUnhex, raw_expr) {
  int ret = OB_SUCCESS;
  SET_LOCAL_SYSVAR_CAPACITY(1);
  EXPR_ADD_LOCAL_SYSVAR(share::SYS_VAR_SQL_MODE);
  return ret;
}

}
}
