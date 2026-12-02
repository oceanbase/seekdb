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

#include "sql/engine/expr/ob_expr_vec_ivf_pq_center_id.h"

namespace oceanbase
{
using namespace common;
namespace sql
{
ObExprVecIVFPQCenterId::ObExprVecIVFPQCenterId(ObIAllocator &allocator)
  : VectorIvfBinaryIdExpr(allocator, T_FUN_SYS_VEC_IVF_PQ_CENTER_ID, N_VEC_IVF_PQ_CENTER_ID)
{
}

}  // namespace sql
}  // namespace oceanbase

