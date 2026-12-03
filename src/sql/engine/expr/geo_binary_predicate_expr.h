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

#include "sql/engine/expr/ob_expr_operator.h"
#include "sql/engine/expr/ob_geo_expr_utils.h"

namespace oceanbase
{
namespace sql
{

template <common::ObObjType ResultType>
class GeoBinaryPredicateExpr : public ObFuncExprOperator
{
public:
  int calc_result_type2(ObExprResType &type, ObExprResType &type1, ObExprResType &type2,
                        common::ObExprTypeCtx &) const override
  {
    return ObGeoExprUtils::calc_binary_predicate_result_type(type, type1, type2, ResultType);
  }

protected:
  GeoBinaryPredicateExpr(common::ObIAllocator &alloc, ObExprOperatorType type, const char *name)
    : ObFuncExprOperator(alloc, type, name, 2, VALID_FOR_GENERATED_COL, NOT_ROW_DIMENSION)
  {}
};

}  // namespace sql
}  // namespace oceanbase
