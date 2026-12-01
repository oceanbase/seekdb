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

#define USING_LOG_PREFIX SQL_RESV
#include "sql/resolver/ddl/database_recycle_resolver.h"
#include "sql/resolver/ddl/ob_purge_stmt.h"

namespace oceanbase::sql {
using namespace common;

int DatabaseRecycleResolver::resolve(const peg::Node &node)
{
  int ret = OB_SUCCESS;
  stmt::StmtType type = stmt::T_NONE;
  DatabaseRecycleStmt *stmt = nullptr;
  if (OB_ISNULL(session_info_) || OB_ISNULL(allocator_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(statement_type(node, type))) {
  } else if (OB_ISNULL(stmt = create_stmt<DatabaseRecycleStmt>())) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    auto request = command::bind_database_recycle(node, OB_MAX_DATABASE_NAME_LENGTH);
    switch (request->status()) {
      case command::DatabaseBindStatus::Bound:
        stmt->set_stmt_type(type);
        stmt->set_request(std::move(request));
        break;
      case command::DatabaseBindStatus::IdentifierTooLong: {
        const auto name = syntax_text(request->rejected_name());
        ret = OB_ERR_TOO_LONG_IDENT;
        LOG_USER_ERROR(OB_ERR_TOO_LONG_IDENT, name.length(), name.ptr());
        break;
      }
      case command::DatabaseBindStatus::EmptyPurgeName:
        ret = OB_INVALID_ARGUMENT;
        break;
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
  }
  return ret;
}

} // namespace oceanbase::sql
