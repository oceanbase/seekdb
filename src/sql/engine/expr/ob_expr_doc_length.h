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

#ifndef SQL_ENGINE_EXPR_OB_EXPR_DOC_LENGTH_H_
#define SQL_ENGINE_EXPR_OB_EXPR_DOC_LENGTH_H_
#include "sql/engine/expr/variadic_generated_column_expr.h"

namespace oceanbase
{
namespace sql
{
class ObExprDocLength : public UnsignedCountGeneratedColumnExpr
{
public:
  explicit ObExprDocLength(common::ObIAllocator &alloc);
  virtual ~ObExprDocLength() = default;
private :
  //disallow copy
  DISALLOW_COPY_AND_ASSIGN(ObExprDocLength);
};
}
}
#endif //SQL_ENGINE_EXPR_OB_EXPR_DOC_LENGTH_H_
