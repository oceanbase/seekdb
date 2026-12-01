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
#include "sql/resolver/ddl/database_command_resolver.h"
#include "sql/resolver/ddl/database_command_stmt.h"
#include "sql/ob_sql_utils.h"

namespace oceanbase::sql {
using namespace common;

namespace command
{
DatabaseNameResult normalize_fork_databases(const ObResolverParams &ctx,
    rust::Slice<const uint8_t> source, rust::Slice<const uint8_t> destination) noexcept
{
  int ret = OB_SUCCESS;
  ObString source_name;
  ObString destination_name;
  ObNameCaseMode mode = OB_NAME_CASE_INVALID;
  ObCollationType collation = CS_TYPE_INVALID;
  DatabaseNameResult result;
  if (OB_FAIL(ob_write_string(*ctx.allocator_, syntax_text(destination), destination_name))) {
  } else if (OB_FAIL(ob_write_string(*ctx.allocator_, syntax_text(source), source_name))) {
  } else if (OB_FAIL(ctx.session_info_->get_name_case_mode(mode))) {
  } else if (OB_FAIL(ctx.session_info_->get_collation_connection(collation))) {
  } else {
    const bool preserve_case = mode != OB_LOWERCASE_AND_INSENSITIVE;
    if (OB_FAIL(ObSQLUtils::check_and_convert_db_name(collation, preserve_case, destination_name))) {
    } else if (OB_FAIL(ObSQLUtils::check_and_convert_db_name(collation, preserve_case, source_name))) {
    } else {
      result.source.reserve(source_name.length());
      result.destination.reserve(destination_name.length());
      for (auto byte : sql_bytes(source_name)) {
        result.source.push_back(byte);
      }
      for (auto byte : sql_bytes(destination_name)) {
        result.destination.push_back(byte);
      }
    }
  }
  result.code = ret;
  return result;
}
} // namespace command

int DatabaseCommandResolver::resolve(const peg::Node &node)
{
  int ret = OB_SUCCESS;
  stmt::StmtType type = stmt::T_NONE;
  DatabaseCommandStmt *stmt = nullptr;
  if (OB_ISNULL(session_info_) || OB_ISNULL(allocator_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(statement_type(node, type))) {
  } else if (OB_ISNULL(stmt = create_stmt<DatabaseCommandStmt>())) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    auto request = command::bind_database(node, OB_MAX_DATABASE_NAME_LENGTH, params_);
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
      case command::DatabaseBindStatus::NameRulesError:
        ret = request->name_rules_error();
        break;
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
  }
  return ret;
}

} // namespace oceanbase::sql
