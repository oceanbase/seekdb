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
#include "sql/resolver/ddl/table_copy_command.h"
#include "sql/resolver/ob_resolver_utils.h"

namespace oceanbase::sql
{
using namespace common;

namespace command
{
struct TableCopyCatalogAdapter
{
  ObStmtResolver &resolver;
  ObSQLSessionInfo &session;
};

namespace
{
rust::Vec<uint8_t> copy_table_name(const ObString &name)
{
  rust::Vec<uint8_t> bytes;
  bytes.reserve(name.length());
  for (const auto byte : sql_bytes(name)) {
    bytes.push_back(byte);
  }
  return bytes;
}
} // namespace

ResolvedTablePair resolve_copy_tables(const TableCopyCatalogAdapter &ctx,
    TableNameInput source, TableNameInput destination, bool like) noexcept
{
  int ret = OB_SUCCESS;
  ObString source_table;
  ObString source_db;
  ObString destination_table;
  ObString destination_db;
  bool explicit_database = false;
  ResolvedTablePair facts;
  OZ(ctx.resolver.resolve_table_name(syntax_text(destination.table), destination.has_database,
      syntax_text(destination.database), destination_table, destination_db, explicit_database));
  OZ(ctx.resolver.resolve_table_name(syntax_text(source.table), source.has_database,
      syntax_text(source.database), source_table, source_db, explicit_database));
  if (OB_SUCC(ret) && like) {
    facts.protected_destination = destination_db == ObString(OB_RECYCLEBIN_SCHEMA_NAME)
                                   || destination_db == ObString(OB_PUBLIC_SCHEMA_NAME);
    if (!facts.protected_destination) {
      bool equal_database = false;
      bool equal_table = false;
      OZ(ObResolverUtils::name_case_cmp(&ctx.session, source_db, destination_db, OB_TABLE_NAME_CLASS, equal_database));
      OZ(ObResolverUtils::name_case_cmp(&ctx.session, source_table, destination_table, OB_TABLE_NAME_CLASS, equal_table));
      facts.same_table = equal_database && equal_table;
    }
    facts.defining_user = ctx.session.get_priv_user_id();
  }
  if (OB_SUCC(ret)) {
    facts.source = {copy_table_name(source_table), copy_table_name(source_db)};
    facts.destination = {copy_table_name(destination_table), copy_table_name(destination_db)};
  }
  facts.code = ret;
  return facts;
}
} // namespace command

int TableCopyResolver::resolve(const peg::Node &node)
{
  int ret = OB_SUCCESS;
  stmt::StmtType type = stmt::T_NONE;
  TableCopyStmt *stmt = nullptr;
  if (session_info_ == nullptr || allocator_ == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(statement_type(node, type))) {
  } else if (OB_ISNULL(stmt = create_stmt<TableCopyStmt>())) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    stmt->set_stmt_type(type);
    const command::TableCopyCatalogAdapter catalog{*this, *session_info_};
    auto request = command::bind_table_copy(node, catalog);
    switch (request->status()) {
      case command::TableCopyStatus::Bound:
        stmt->set_request(std::move(request));
        break;
      case command::TableCopyStatus::CatalogError:
        ret = request->catalog_error();
        break;
      case command::TableCopyStatus::ProtectedDestination:
        ret = OB_OP_NOT_ALLOW;
        break;
      case command::TableCopyStatus::SameTable: {
        ret = OB_ERR_NONUNIQ_TABLE;
        const ObString table = syntax_text(request->rejected_table());
        LOG_USER_ERROR(OB_ERR_NONUNIQ_TABLE, table.length(), table.ptr());
        break;
      }
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
  }
  return ret;
}
} // namespace oceanbase::sql
