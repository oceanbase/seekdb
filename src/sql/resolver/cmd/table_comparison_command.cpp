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
#include "sql/resolver/cmd/table_comparison_command.h"
#include "sql/resolver/ob_schema_checker.h"
#include "sql/session/ob_sql_session_info.h"
#include "share/schema/ob_column_schema.h"

namespace oceanbase::sql
{
using namespace common;
using namespace share::schema;

namespace command
{
struct ComparisonCatalogAdapter
{
  ObStmtResolver &resolver;
  ObSchemaChecker *checker;
};

namespace
{
rust::Vec<uint8_t> comparison_bytes(const ObString &text)
{
  rust::Vec<uint8_t> bytes;
  bytes.reserve(text.length());
  for (const uint8_t byte : sql_bytes(text)) {
    bytes.push_back(byte);
  }
  return bytes;
}

struct ResolvedComparisonName
{
  ObString db;
  ObString table;
};

int resolve_comparison_name(ObStmtResolver &resolver, TableNameInput input, ResolvedComparisonName &name)
{
  bool explicit_database = false;
  return resolver.resolve_table_name(syntax_text(input.table), input.has_database, syntax_text(input.database),
      name.table, name.db, explicit_database);
}

int compare_column_definitions(const ObColumnSchemaV2 &lhs, const ObColumnSchemaV2 &rhs, bool &same)
{
  int ret = OB_SUCCESS;
  same = false;
  if (lhs.get_column_name_str() != rhs.get_column_name_str()
      || lhs.get_rowkey_position() != rhs.get_rowkey_position()
      || lhs.is_nullable() != rhs.is_nullable()
      || lhs.is_zero_fill() != rhs.is_zero_fill()
      || lhs.is_autoincrement() != rhs.is_autoincrement()
      || lhs.is_generated_column() != rhs.is_generated_column()
      || lhs.is_default_expr_v2_column() != rhs.is_default_expr_v2_column()
      || lhs.is_on_update_current_timestamp() != rhs.is_on_update_current_timestamp()) {
  } else if (OB_FAIL(ObTableSchema::check_is_exactly_same_type(lhs, rhs, same))) {
  } else if (same) {
    same = lhs.get_orig_default_value().strict_equal(rhs.get_orig_default_value())
        && lhs.get_cur_default_value().strict_equal(rhs.get_cur_default_value());
  }
  return ret;
}

int find_visible_column(ObTableSchema::const_column_iterator &it,
                        ObTableSchema::const_column_iterator end)
{
  while (it != end) {
    if (*it == nullptr) {
      return OB_ERR_UNEXPECTED;
    }
    if ((*it)->is_user_visible_column()) {
      break;
    }
    ++it;
  }
  return OB_SUCCESS;
}

int capture_comparison_columns(const ObTableSchema &current, const ObTableSchema &incoming,
                               ComparisonSnapshot &facts)
{
  int ret = OB_SUCCESS;
  auto cur = current.column_begin();
  auto inc = incoming.column_begin();
  facts.identical_columns = true;
  while (OB_SUCC(ret)) {
    if (OB_FAIL(find_visible_column(cur, current.column_end()))) {
      break;
    } else if (OB_FAIL(find_visible_column(inc, incoming.column_end()))) {
      break;
    }
    const bool current_end = cur == current.column_end();
    const bool incoming_end = inc == incoming.column_end();
    if (current_end || incoming_end) {
      facts.identical_columns = current_end && incoming_end;
      break;
    }
    const ObColumnSchemaV2 &left = **cur;
    const ObColumnSchemaV2 &right = **inc;
    if (OB_FAIL(compare_column_definitions(left, right, facts.identical_columns))) {
    } else if (!facts.identical_columns) {
      LOG_WARN("column definition mismatch", "column", left.get_column_name_str(), K(left), K(right));
      break;
    } else {
      const bool primary = left.is_rowkey_column() || left.is_heap_table_primary_key_column();
      facts.columns.push_back({comparison_bytes(left.get_column_name_str()), primary, left.is_generated_column()});
      ++cur;
      ++inc;
    }
  }
  return ret;
}
} // namespace

ComparisonSnapshot read_comparison_catalog(const ComparisonCatalogAdapter &ctx, TableNameInput incoming,
    TableNameInput current, bool merge) noexcept
{
  int ret = OB_SUCCESS;
  ResolvedComparisonName inc_name;
  ResolvedComparisonName cur_name;
  const ObTableSchema *cur_schema = nullptr;
  const ObTableSchema *inc_schema = nullptr;
  ComparisonSnapshot facts;
  if (merge) {
    OZ(resolve_comparison_name(ctx.resolver, incoming, inc_name));
    OZ(resolve_comparison_name(ctx.resolver, current, cur_name));
  } else {
    OZ(resolve_comparison_name(ctx.resolver, current, cur_name));
    OZ(resolve_comparison_name(ctx.resolver, incoming, inc_name));
  }
  if (OB_FAIL(ret)) {
  } else if (ctx.checker == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ctx.checker->get_table_schema(cur_name.db, cur_name.table, false, cur_schema))) {
  } else if (cur_schema == nullptr) {
    ret = OB_TABLE_NOT_EXIST;
  } else if (OB_FAIL(ctx.checker->get_table_schema(inc_name.db, inc_name.table, false, inc_schema))) {
  } else if (inc_schema == nullptr) {
    ret = OB_TABLE_NOT_EXIST;
  } else if (OB_FAIL(capture_comparison_columns(*cur_schema, *inc_schema, facts))) {
  } else {
    facts.current = {comparison_bytes(cur_name.table), comparison_bytes(cur_name.db)};
    facts.incoming = {comparison_bytes(inc_name.table), comparison_bytes(inc_name.db)};
  }
  facts.code = ret;
  return facts;
}
} // namespace command

namespace
{
int table_comparison_bind_error(const command::TableComparisonBinding &request, const char *name)
{
  int ret = OB_SUCCESS;
  switch (request.status()) {
    case command::ComparisonStatus::Bound:
      break;
    case command::ComparisonStatus::CatalogError:
      ret = request.catalog_error();
      break;
    case command::ComparisonStatus::DifferentColumns: {
      char message[256];
      snprintf(message, sizeof(message), "%s requires both tables to have identical column definitions", name);
      ret = OB_SCHEMA_ERROR;
      LOG_USER_ERROR(OB_SCHEMA_ERROR, message);
      break;
    }
    case command::ComparisonStatus::MissingPrimaryKey: {
      char message[256];
      snprintf(message, sizeof(message), "%s on table without primary key", name);
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, message);
      break;
    }
    default:
      ret = OB_ERR_UNEXPECTED;
      break;
  }
  return ret;
}
} // namespace

int TableMergeResolver::resolve(const peg::Node &node)
{
  int ret = OB_SUCCESS;
  TableMergeStmt *stmt = create_stmt<TableMergeStmt>();
  if (stmt == nullptr) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    const command::ComparisonCatalogAdapter catalog{*this, schema_checker_};
    auto request = command::bind_table_comparison(node, catalog);
    if (OB_FAIL(table_comparison_bind_error(*request, "MERGE TABLE"))) {
    } else {
      stmt->set_request(std::move(request));
    }
  }
  return ret;
}

int TableDiffResolver::resolve(const peg::Node &node)
{
  int ret = OB_SUCCESS;
  const command::ComparisonCatalogAdapter catalog{*this, schema_checker_};
  auto request = command::bind_table_comparison(node, catalog);
  ObString select_sql;
  ParsedSql query;
  if (OB_FAIL(table_comparison_bind_error(*request, "DIFF TABLE"))) {
  } else if (OB_FAIL(ob_write_string(*allocator_, syntax_text(request->diff_sql()), select_sql))) {
  } else {
    ObParser parser(*allocator_, session_info_->get_sql_mode());
    if (OB_FAIL(parser.parse(select_sql, query))) {
    } else {
      const ParsedSql *previous_syntax = params_.syntax_;
      params_.syntax_ = &query;
      ret = ObSelectResolver::resolve(*query.statement());
      params_.syntax_ = previous_syntax;
    }
  }
  if (OB_SUCC(ret)) {
    if (stmt_ == nullptr || stmt_->get_stmt_type() != stmt::T_SELECT || stmt_->get_query_ctx() == nullptr) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      stmt_->get_query_ctx()->set_literal_stmt_type(stmt::T_DIFF_TABLE);
    }
  }
  return ret;
}
} // namespace oceanbase::sql
