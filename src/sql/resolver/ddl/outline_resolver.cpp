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
#include "sql/resolver/ddl/outline_resolver.h"

#include "sql/engine/ob_exec_context.h"
#include "sql/ob_sql_utils.h"
#include "sql/resolver/ddl/outline_command.h"
#include "sql/resolver/dml/ob_dml_stmt.h"
#include "sql/resolver/ob_resolver.h"

namespace oceanbase::sql
{
using namespace common;

int OutlineResolver::resolve(const peg::Node &node)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(allocator_) || OB_ISNULL(session_info_) || OB_ISNULL(schema_checker_)
      || OB_ISNULL(schema_checker_->get_schema_guard()) || OB_ISNULL(params_.syntax_)) {
    ret = OB_NOT_INIT;
  } else {
    ObDMLStmt *query = nullptr;
    command::OutlineBindAdapter adapter{params_, query};
    auto request = command::bind_outline(node, adapter);
    stmt::StmtType type = stmt::T_NONE;
    using Status = command::OutlineBindStatus;
    switch (request->outline_bind_status()) {
      case Status::Create: type = stmt::T_CREATE_OUTLINE; break;
      case Status::Alter: type = stmt::T_ALTER_OUTLINE; break;
      case Status::Drop: type = stmt::T_DROP_OUTLINE; break;
      case Status::CatalogError: ret = request->outline_bind_code(); break;
      case Status::InvalidHint:
        ret = OB_INVALID_OUTLINE;
        LOG_USER_ERROR(OB_INVALID_OUTLINE, "Hint is not correct, please check");
        break;
      default: ret = OB_ERR_UNEXPECTED; break;
    }
    if (OB_SUCC(ret)) {
      auto *statement = create_stmt<OutlineCommandStmt>();
      if (OB_ISNULL(statement)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        statement->set_stmt_type(type);
        statement->set_request(std::move(request));
        statement->query_ = query;
      }
    }
  }
  return ret;
}

namespace command
{
AccessNameFact resolve_outline_target(OutlineBindAdapter &ctx, bool explicit_db,
    rust::Slice<const uint8_t> database_input, rust::Slice<const uint8_t> name_input) noexcept
{
  int ret = OB_SUCCESS;
  auto &params = ctx.resolver;
  auto &session = *params.session_info_;
  ObString database;
  if (explicit_db) {
    ObNameCaseMode mode = OB_NAME_CASE_INVALID;
    ObCollationType collation = CS_TYPE_INVALID;
    OZ(ob_write_string(*params.allocator_, syntax_text(database_input), database));
    OZ(session.get_name_case_mode(mode));
    OZ(session.get_collation_connection(collation));
    OZ(ObSQLUtils::check_and_convert_db_name(collation, mode != OB_LOWERCASE_AND_INSENSITIVE, database));
    OZ(ObSQLUtils::cvt_db_name_to_org(*params.schema_checker_->get_schema_guard(), &session, database,
        params.allocator_));
  } else {
    database = session.get_database_name().empty()
        ? ObString(OB_MOCK_DEFAULT_DATABASE_NAME) : session.get_database_name();
  }
  AccessNameFact fact{};
  fact.code = ret;
  if (OB_SUCC(ret)) {
    for (uint8_t byte : sql_bytes(database)) {
      fact.database.push_back(byte);
    }
    for (uint8_t byte : name_input) {
      fact.name.push_back(byte);
    }
  }
  return fact;
}

int32_t bind_outline_query(OutlineBindAdapter &ctx, const peg::Node &query) noexcept
{
  int ret = OB_SUCCESS;
  auto &params = ctx.resolver;
  auto &session = *params.session_info_;
  const auto saved_scope = params.resolver_scope_stmt_type_;
  const auto saved_type = session.get_stmt_type();
  auto *exec = session.get_cur_exec_ctx();
  auto *sql = exec == nullptr ? nullptr : exec->get_sql_ctx();
  const auto saved_sql_type = sql == nullptr ? stmt::T_NONE : sql->stmt_type_;
  ObResolver resolver(params);
  ObStmt *statement = nullptr;
  ret = resolver.resolve(query, statement);
  params.resolver_scope_stmt_type_ = saved_scope;
  session.set_stmt_type(saved_type);
  if (sql != nullptr) {
    sql->stmt_type_ = saved_sql_type;
  }
  if (OB_SUCC(ret)) {
    ctx.query = static_cast<ObDMLStmt *>(statement);
  }
  return ret;
}

OutlineSourceFact read_outline_source(OutlineBindAdapter &ctx, const peg::Node &node) noexcept
{
  int ret = OB_SUCCESS;
  auto &params = ctx.resolver;
  const auto span = node.span();
  const ObString expanded = params.syntax_->source(node);
  const ObString trimmed = expanded.trim();
  const ObString source(trimmed.length(), params.syntax_->original_source().ptr()
      + span.start + (trimmed.ptr() - expanded.ptr()));
  ObString stored;
  OZ(ob_write_string(*params.allocator_, source, stored));
  OZ(ObSQLUtils::convert_sql_text_to_schema_for_storing(*params.allocator_,
      params.session_info_->get_dtc_params(), stored));
  OutlineSourceFact fact{};
  fact.code = ret;
  if (OB_SUCC(ret)) {
    for (uint8_t byte : sql_bytes(stored)) {
      fact.bytes.push_back(byte);
    }
  }
  return fact;
}
} // namespace command
} // namespace oceanbase::sql
