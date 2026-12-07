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

#include "sql/generated_dependencies.h"

#include "rust/sql_command.h"
#include "sql/engine/expr/ob_expr_operator_factory.h"
#include "sql/parse_diagnostic.h"
#include "sql/parser_stack.h"
#include "sql/sql_text.h"

namespace oceanbase::sql {
using namespace common;

int read_generated_dependencies(const ObString &source, ObIAllocator &allocator,
                                ObItemType &root, ObIArray<ObString> &columns)
{
  root = T_INVALID;
  return run_parser<command::CatalogStackBounds>([&](auto bounds, bool &stack_limit) -> int {
    auto info = command::generated_dependencies(sql_bytes(source), bounds);
    using Status = command::GeneratedDependencyStatus;
    switch (info.status) {
      case Status::Syntax: return report_parse_error(info.error_source.empty() ? source : syntax_text(info.error_source),
                                                    info.error_start, info.error_end);
      case Status::StackLimit: stack_limit = true; return OB_SIZE_OVERFLOW;
      case Status::QualifiedColumn: return OB_ERR_UNEXPECTED;
      case Status::MissingColumn: return OB_INVALID_ARGUMENT;
      case Status::Ok: break;
      default: return OB_ERR_UNEXPECTED;
    }
    int ret = OB_SUCCESS;
    for (const auto &name : info.columns) {
      ObString owned;
      if (OB_FAIL(ob_write_string(allocator, syntax_text(name), owned)) || OB_FAIL(columns.push_back(owned))) break;
    }
    if (OB_SUCC(ret) && info.json_query) {
      root = T_FUN_SYS_JSON_QUERY;
    } else if (OB_SUCC(ret) && !info.function.empty()) {
      root = ObExprOperatorFactory::get_type_by_name(syntax_text(info.function));
      if (root == T_INVALID) ret = OB_ERR_FUNCTION_UNKNOWN;
    }
    return ret;
  });
}
}
