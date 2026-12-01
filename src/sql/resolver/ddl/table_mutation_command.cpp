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
#include "sql/resolver/ddl/table_mutation_command.h"
#include "sql/resolver/ob_schema_checker.h"

namespace oceanbase::sql
{
using namespace common;
using namespace share::schema;

namespace command
{
struct TableMutationCatalogAdapter
{
  ObStmtResolver &resolver;
  ObSQLSessionInfo &session;
  ObSchemaChecker &checker;
};

namespace
{
rust::Vec<uint8_t> copy_mutation_name(const ObString &text)
{
  rust::Vec<uint8_t> bytes;
  bytes.reserve(text.length());
  for (auto byte : sql_bytes(text)) {
    bytes.push_back(byte);
  }
  return bytes;
}

int resolve_mutation_name(ObStmtResolver &resolver, TableNameInput syntax, ObString &table, ObString &database)
{
  bool explicit_database = false;
  return resolver.resolve_table_name(syntax_text(syntax.table), syntax.has_database,
      syntax_text(syntax.database), table, database, explicit_database);
}
} // namespace

OptimizeCatalogContext optimize_table_context(const TableMutationCatalogAdapter &ctx) noexcept
{
  ObNameCaseMode mode = OB_NAME_CASE_INVALID;
  const int ret = ctx.session.get_name_case_mode(mode);
  return {ret, static_cast<int8_t>(mode), mode != OB_NAME_CASE_INVALID, 1031};
}

DropCatalogContext drop_table_context(const TableMutationCatalogAdapter &ctx) noexcept
{
  int ret = OB_SUCCESS;
  ObObj recyclebin;
  ObNameCaseMode mode = OB_NAME_CASE_INVALID;
  OZ(ctx.session.get_sys_variable(share::SYS_VAR_RECYCLEBIN, recyclebin));
  OZ(ctx.session.get_name_case_mode(mode));
  return {ret, OB_SUCC(ret) && recyclebin.get_bool(),
      static_cast<int8_t>(mode), mode != OB_NAME_CASE_INVALID, 1031};
}

TableMutationName read_mutation_table(const TableMutationCatalogAdapter &ctx,
    TableNameInput name, bool truncate) noexcept
{
  int ret = OB_SUCCESS;
  ObString database;
  ObString table;
  TableMutationName result;
  OZ(resolve_mutation_name(ctx.resolver, name, table, database));
  if (OB_SUCC(ret) && truncate) {
    const ObTableSchema *schema = nullptr;
    if (OB_FAIL(ctx.checker.get_table_schema(database, table, false, schema))) {
      if (ret == OB_TABLE_NOT_EXIST && schema == nullptr) {
        ObCStringHelper helper;
        LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(database), helper.convert(table));
      }
    }
  }
  if (OB_SUCC(ret)) {
    result.name = {copy_mutation_name(table), copy_mutation_name(database)};
  }
  result.code = ret;
  return result;
}

TableMutationPair read_rename_pair(const TableMutationCatalogAdapter &ctx, TableNameInput source,
    TableNameInput destination) noexcept
{
  int ret = OB_SUCCESS;
  ObString source_database;
  ObString source_table;
  ObString destination_database;
  ObString destination_table;
  TableMutationPair result;
  result.source_id = OB_INVALID_ID;
  OZ(resolve_mutation_name(ctx.resolver, source, source_table, source_database));
  OZ(resolve_mutation_name(ctx.resolver, destination, destination_table, destination_database));
  if (OB_SUCC(ret)) {
    const ObTableSchema *schema = nullptr;
    // The catalog service resolves absent sources when it applies the rename.
    UNUSED(ctx.checker.get_table_schema(source_database, source_table, false, schema));
    if (schema != nullptr) {
      result.source_id = schema->get_table_id();
    }
    result.source = {copy_mutation_name(source_table), copy_mutation_name(source_database)};
    result.destination = {copy_mutation_name(destination_table), copy_mutation_name(destination_database)};
  }
  result.code = ret;
  return result;
}

RenameCatalogContext read_rename_context(const TableMutationCatalogAdapter &ctx) noexcept
{
  return {ctx.session.get_server_sid(), ctx.session.get_sess_create_time()};
}
DropIndexCatalogEntry read_drop_index(const TableMutationCatalogAdapter &ctx,
    TableNameInput syntax, rust::Slice<const uint8_t> index) noexcept
{
  int ret = OB_SUCCESS;
  ObString table;
  ObString database;
  const ObTableSchema *schema = nullptr;
  DropIndexCatalogEntry result;
  if (OB_FAIL(resolve_mutation_name(ctx.resolver, syntax, table, database))) {
  } else if (OB_FAIL(ctx.checker.get_table_schema(database, table, false, schema))) {
    if (ret == OB_TABLE_NOT_EXIST) {
      ObCStringHelper helper;
      LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(database), helper.convert(table));
    }
  } else if (schema == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  } else if (schema->is_parent_table() || schema->is_child_table()) {
    ObArenaAllocator allocator(ObModIds::OB_SCHEMA);
    ObString index_table;
    ObString foreign_key_index;
    const ObTableSchema *index_schema = nullptr;
    if (OB_FAIL(ObTableSchema::build_index_table_name(allocator, schema->get_table_id(),
        syntax_text(index), index_table))) {
    } else if (OB_FAIL(ctx.checker.get_table_schema(database, index_table, true, index_schema))) {
    } else if (index_schema == nullptr) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ObDDLResolver::check_indexes_on_same_cols(
        *schema, *index_schema, ctx.checker, result.has_replacement))) {
    } else if (!result.has_replacement) {
      OZ(ObDDLResolver::find_foreign_key_index_dependency(*schema, *index_schema,
          foreign_key_index, result.needed_for_foreign_key));
      if (OB_SUCC(ret) && result.needed_for_foreign_key) {
        result.foreign_key_index = copy_mutation_name(foreign_key_index);
      }
    }
  }
  if (OB_SUCC(ret)) {
    result.table = {copy_mutation_name(table), copy_mutation_name(database)};
  }
  result.code = ret;
  return result;
}

RecycleName read_recycle_name(const TableMutationCatalogAdapter &ctx, TableNameInput syntax,
    bool allow_missing_database) noexcept
{
  int ret = OB_SUCCESS;
  ObString table;
  ObString database;
  bool explicit_database = false;
  RecycleName result;
  OZ(ctx.resolver.resolve_table_name(syntax_text(syntax.table), syntax.has_database,
      syntax_text(syntax.database), table, database, explicit_database, allow_missing_database));
  if (OB_SUCC(ret)) {
    result.name = {copy_mutation_name(table), copy_mutation_name(database)};
    result.reserved_database = database == ObString(OB_RECYCLEBIN_SCHEMA_NAME)
                               || database == ObString(OB_PUBLIC_SCHEMA_NAME);
  }
  result.code = ret;
  return result;
}

rust::Vec<uint8_t> recycle_current_database(const TableMutationCatalogAdapter &ctx) noexcept
{
  return copy_mutation_name(ctx.session.get_database_name());
}

RecycleDatabaseId read_recycle_database_id(const TableMutationCatalogAdapter &ctx,
    rust::Slice<const uint8_t> name) noexcept
{
  uint64_t database_id = OB_INVALID_ID;
  const int ret = ctx.checker.get_database_id(syntax_text(name), database_id);
  return {ret, database_id};
}

uint64_t read_recycled_index_id(const TableMutationCatalogAdapter &ctx,
    rust::Slice<const uint8_t> name) noexcept
{
  const ObTableSchema *schema = nullptr;
  UNUSED(ctx.checker.get_table_schema(OB_RECYCLEBIN_SCHEMA_ID, syntax_text(name),
      true, false, false, schema));
  return schema != nullptr ? schema->get_table_id() : OB_INVALID_ID;
}

RecyclePurgeBatch read_recycle_purge_batch() noexcept
{
  return {ObTimeUtility::current_time(), obcall::ObPurgeRecycleBinArg::DEFAULT_PURGE_EACH_TIME};
}
} // namespace command

int TableMutationResolver::resolve(const peg::Node &node)
{
  int ret = OB_SUCCESS;
  stmt::StmtType type = stmt::T_NONE;
  TableMutationStmt *stmt = nullptr;
  if (session_info_ == nullptr || schema_checker_ == nullptr || allocator_ == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(statement_type(node, type))) {
  } else if (OB_ISNULL(stmt = create_stmt<TableMutationStmt>())) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    // DROP VIEW uses the same named-object DROP privilege and envelope as DROP TABLE.
    stmt->set_stmt_type(type == stmt::T_DROP_VIEW ? stmt::T_DROP_TABLE : type);
    const command::TableMutationCatalogAdapter catalog{*this, *session_info_, *schema_checker_};
    auto request = command::bind_table_mutation(node, catalog);
    switch (request->status()) {
      case command::TableMutationStatus::Bound:
        stmt->set_request(std::move(request));
        break;
      case command::TableMutationStatus::CatalogError:
        ret = request->catalog_error();
        break;
      case command::TableMutationStatus::DuplicateTable: {
        ret = OB_ERR_NONUNIQ_TABLE;
        const ObString table = syntax_text(request->duplicate_table());
        LOG_USER_ERROR(OB_ERR_NONUNIQ_TABLE, table.length(), table.ptr());
        break;
      }
      case command::TableMutationStatus::TooManyTables:
        ret = OB_HASH_FULL;
        break;
      case command::TableMutationStatus::ProtectedRestoreDestination:
        ret = OB_OP_NOT_ALLOW;
        break;
      case command::TableMutationStatus::NoCurrentDatabase:
        ret = OB_ERR_NO_DB_SELECTED;
        break;
      case command::TableMutationStatus::PurgeTableFromAnotherDatabase:
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "purge tables in recyclebin dropped from other schema");
        break;
      case command::TableMutationStatus::PurgeIndexFromAnotherDatabase:
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "purge indexes in recyclebin dropped from other schema");
        break;
      case command::TableMutationStatus::EmptyPurgeName:
        ret = OB_INVALID_ARGUMENT;
        break;
      case command::TableMutationStatus::NeededForForeignKey: {
        const auto name = syntax_text(request->foreign_key_index());
        ret = OB_ERR_ALTER_COLUMN_FK;
        LOG_USER_ERROR(OB_ERR_ALTER_COLUMN_FK, name.length(), name.ptr());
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
