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

#include "common/ob_accuracy.h"
#include "common/wide_integer/ob_wide_integer.h"

namespace oceanbase::sql {
struct ObUserLoggingCtx;

namespace binding {
int assign_decimal_value(const common::ObDecimalInt *coefficient, int32_t int_bytes,
                         common::ObScale source_scale, common::ObScale target_scale,
                         common::ObPrecision precision, uint64_t cast_mode,
                         common::ObDecimalIntBuilder &value,
                         const ObUserLoggingCtx *logging, bool defer_range_error);
}
}
