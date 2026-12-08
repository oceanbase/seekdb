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

#include "lib/string/ob_string.h"

namespace oceanbase::sql
{
class ObSQLSessionInfo;
}

namespace oceanbase::pl
{
struct PLSourceLocation
{
  int32_t first_line_ = 0;
  int32_t first_column_ = 0;
};

PLSourceLocation pl_source_location(const common::ObString &source, size_t offset);
int record_pl_error_location(sql::ObSQLSessionInfo &session_info, PLSourceLocation location,
                             const common::ObString &db_name, const common::ObString &package_name,
                             const common::ObString &name);
}
