/*
 * Copyright (c) 2026 OceanBase.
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

#include "lib/container/ob_iarray.h"
#include <cstdint>

namespace oceanbase::sql {
namespace binding {
enum class PartitionOp : uint8_t;
struct PartitionStep;
}
class ObRawExpr;
class ObRawExprFactory;
class ObSQLSessionInfo;

bool is_schema_scalar_form(binding::PartitionOp operation);
int schema_scalar_form(const binding::PartitionStep &step, ObRawExprFactory &factory,
                       ObSQLSessionInfo &session, const common::ObIArray<ObRawExpr *> &values,
                       int64_t begin, ObRawExpr *&out);
} // namespace oceanbase::sql
