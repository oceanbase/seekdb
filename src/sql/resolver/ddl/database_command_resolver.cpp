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
namespace
{
void copy_database_text(const ObString &source, rust::Vec<uint8_t> &destination)
{
  destination.reserve(source.length());
  for (auto byte : sql_bytes(source)) {
    destination.push_back(byte);
  }
}
} // namespace

DatabaseDropFacts read_drop_database_facts(const ObResolverParams &ctx,
    rust::Slice<const uint8_t> name) noexcept
{
  int ret = OB_SUCCESS;
  ObString database_name;
  ObNameCaseMode mode = OB_NAME_CASE_INVALID;
  ObCollationType connection_collation = CS_TYPE_INVALID;
  int64_t server_charset_collation = -1;
  int64_t server_collation = -1;
  ObString server_charset;
  ObObj recyclebin;
  DatabaseDropFacts facts;
  if (OB_FAIL(ob_write_string(*ctx.allocator_, syntax_text(name), database_name))) {
  } else if (OB_FAIL(ctx.session_info_->get_name_case_mode(mode))) {
  } else if (OB_FAIL(ctx.session_info_->get_collation_connection(connection_collation))) {
  } else if (OB_FAIL(ObSQLUtils::check_and_convert_db_name(
      connection_collation, mode != OB_LOWERCASE_AND_INSENSITIVE, database_name))) {
  } else if (ctx.schema_checker_ == nullptr || ctx.schema_checker_->get_schema_guard() == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObSQLUtils::cvt_db_name_to_org(*ctx.schema_checker_->get_schema_guard(),
      ctx.session_info_, database_name, ctx.allocator_))) {
  } else if (OB_FAIL(ctx.session_info_->get_sys_variable(
      share::SYS_VAR_CHARACTER_SET_SERVER, server_charset_collation))) {
  } else if (OB_FAIL(ctx.session_info_->get_sys_variable(
      share::SYS_VAR_COLLATION_SERVER, server_collation))) {
  } else if (!ObCharset::is_valid_collation(server_charset_collation)
             || !ObCharset::is_valid_collation(server_collation)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObCharset::charset_name_by_coll(
      static_cast<ObCollationType>(server_charset_collation), server_charset))) {
  } else if (OB_FAIL(ctx.session_info_->get_sys_variable(share::SYS_VAR_RECYCLEBIN, recyclebin))) {
  } else {
    copy_database_text(database_name, facts.name);
    copy_database_text(ObString(ObCharset::collation_name(
        static_cast<ObCollationType>(server_collation))), facts.server_collation);
    facts.to_recyclebin = recyclebin.get_bool();
  }
  facts.code = ret;
  return facts;
}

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
      copy_database_text(source_name, result.source);
      copy_database_text(destination_name, result.destination);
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
