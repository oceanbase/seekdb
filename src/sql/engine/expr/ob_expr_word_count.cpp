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

#define USING_LOG_PREFIX STORAGE_FTS

#include "sql/engine/expr/ob_expr_word_count.h"

namespace oceanbase
{
using namespace common;
namespace sql
{
ObExprWordCount::ObExprWordCount(ObIAllocator &allocator)
  : UnsignedCountGeneratedColumnExpr(allocator, T_FUN_SYS_WORD_COUNT, N_WORD_COUNT)
{}

}  // namespace sql
}  // namespace oceanbase

