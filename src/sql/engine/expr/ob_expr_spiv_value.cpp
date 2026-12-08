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

#include "sql/engine/expr/ob_expr_spiv_value.h"

namespace oceanbase
{
using namespace common;
namespace sql
{
ObExprSpivValue::ObExprSpivValue(ObIAllocator &allocator)
  : NullGeneratedColumnExpr(allocator, T_FUN_SYS_SPIV_VALUE, N_SPIV_VALUE)
{}

int ObExprSpivValue::calc_result_typeN(ObExprResType &type,
                                      ObExprResType *types,
                                      int64_t param_num,
                                      ObExprTypeCtx &type_ctx) const
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(param_num < 1) || OB_ISNULL(types)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    type.set_float();
  }
  return ret;
}

}  // namespace sql
}  // namespace oceanbase

