// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#pragma once

#include "rust/pl_runtime.h"
#include "sql/parse_diagnostic.h"
#include "sql/parser_stack.h"
#include "sql/sql_text.h"

namespace oceanbase::sql {
inline int read_catalog_routine(const common::ObString &definition, ObSQLMode mode,
                                pl::runtime::RoutineDisplayText &text)
{
  using namespace pl::runtime;
  return run_parser<StoredStackBounds>([&](StoredStackBounds bounds, bool &stack_limit) -> int {
    text = read_routine_display(sql_bytes(definition), read_parser_mode<StoredTextMode>(mode), bounds);
    if (text.status == StoredTextStatus::Ok) return common::OB_SUCCESS;
    if (text.status == StoredTextStatus::StackLimit) {
      stack_limit = true;
      return common::OB_SIZE_OVERFLOW;
    }
    return report_parse_error(syntax_text(text.error_source), text.error_start, text.error_end);
  });
}
} // namespace oceanbase::sql
