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

#define USING_LOG_PREFIX SQL_RESV
#include "sql/resolver/ddl/analyze_table_resolver.h"
#include "sql/resolver/ddl/analyze_table.h"
#include "sql/optimizer/stat/ob_dbms_stats_utils.h"
#include "sql/pl/sys_package/ob_dbms_stats.h"
#include "sql/syntax.h"

namespace oceanbase::sql
{
using namespace common;
using namespace share::schema;

int AnalyzeTableResolver::resolve(const peg::Node &node)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(session_info_) || OB_ISNULL(schema_checker_) || OB_ISNULL(allocator_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    auto *statement = create_stmt<AnalyzeTableStmt>();
    if (OB_ISNULL(statement)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      command::AnalyzeBindAdapter adapter{*this, params_, *statement};
      auto request = command::bind_analyze_table(node, adapter);
      using Status = command::AnalyzeBindStatus;
      switch (request->analyze_status()) {
        case Status::Bound:
          statement->set_request(std::move(request));
          break;
        case Status::CatalogError:
          ret = request->analyze_code();
          break;
        case Status::BadBucketCount:
          ret = OB_INVALID_ARGUMENT;
          LOG_USER_ERROR(OB_INVALID_ARGUMENT, "histogram bucket count (must be between 1 and 1024)");
          break;
        case Status::DuplicateTable: {
          const ObString name = syntax_text(request->analyze_duplicate_table());
          ret = OB_ERR_NONUNIQ_TABLE;
          LOG_USER_ERROR(OB_ERR_NONUNIQ_TABLE, name.length(), name.ptr());
          break;
        }
        default:
          ret = OB_ERR_UNEXPECTED;
          break;
      }
    }
  }
  return ret;
}

namespace command
{
int32_t analyze_parallel_degree(const AnalyzeBindAdapter &ctx, uint64_t &degree) noexcept
{
  return ctx.params.session_info_->get_force_parallel_query_dop(degree);
}

uint64_t default_analyze_buckets() noexcept
{
  return ObColumnStatParam::DEFAULT_HISTOGRAM_BUCKET_NUM;
}

AnalyzeTableFact read_analyze_table(AnalyzeBindAdapter &ctx, TableNameInput input) noexcept
{
  int ret = OB_SUCCESS;
  AnalyzeTableFact fact{};
  auto &checker = *ctx.params.schema_checker_;
  ObString table;
  ObString database;
  const ObTableSchema *schema = nullptr;
  bool database_explicit = false;
  OZ(ctx.resolver.resolve_table_name(syntax_text(input.table), input.has_database, syntax_text(input.database),
      table, database, database_explicit));
  OZ(checker.get_database_id(database, fact.database_id));
  OZ(checker.get_table_schema(database, table, false, schema));
  if (OB_SUCC(ret) && schema == nullptr) {
    ret = OB_TABLE_NOT_EXIST;
  }
  if (OB_SUCC(ret)) {
    fact.table_id = schema->get_table_id();
    for (const auto byte : sql_bytes(table)) {
      fact.name.table.push_back(byte);
    }
    for (const auto byte : sql_bytes(database)) {
      fact.name.database.push_back(byte);
    }
  }
  fact.code = ret;
  return fact;
}

static int analyze_table_schema(AnalyzeBindAdapter &ctx, uint64_t id, const ObTableSchema *&schema)
{
  int ret = ctx.params.schema_checker_->get_table_schema(id, schema);
  if (OB_SUCC(ret) && schema == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int32_t load_analyze_column_stats(AnalyzeBindAdapter &ctx, TableNameInput name, uint64_t database_id,
    uint64_t table_id) noexcept
{
  int ret = OB_SUCCESS;
  AnalyzeTableStats *table = nullptr;
  const ObTableSchema *schema = nullptr;
  auto &allocator = *ctx.params.allocator_;
  OZ(analyze_table_schema(ctx, table_id, schema));
  if (OB_SUCC(ret) && OB_ISNULL(table = ctx.statement.tables_.alloc_place_holder())) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  }
  if (OB_SUCC(ret)) {
    table->database_id = database_id;
    table->table_id = table_id;
    table->table_type = schema->get_table_type();
    OZ(ob_write_string(allocator, syntax_text(name.database), table->database));
    OZ(ob_write_string(allocator, syntax_text(name.table), table->table));
    OZ(pl::ObDbmsStats::init_column_stat_params(allocator,
        *ctx.params.schema_checker_->get_schema_guard(), *schema, table->columns));
    OZ(pl::ObDbmsStats::init_column_group_stat_param(*schema, table->column_groups));
  }
  return ret;
}

AnalyzePartitionFact load_analyze_partition_stats(AnalyzeBindAdapter &ctx, size_t index) noexcept
{
  int ret = OB_SUCCESS;
  AnalyzePartitionFact fact{};
  auto &table = ctx.statement.tables_.at(index);
  const ObTableSchema *schema = nullptr;
  ObSEArray<int64_t, 4> partition_ids;
  ObSEArray<int64_t, 4> subpartition_ids;
  OZ(analyze_table_schema(ctx, table.table_id, schema));
  OZ(ObDbmsStatsUtils::get_part_infos(*schema, *ctx.params.allocator_, table.partitions, table.subpartitions,
      partition_ids, subpartition_ids));
  if (OB_SUCC(ret)) {
    table.partition_level = schema->get_part_level();
    if (table.partition_level == PARTITION_LEVEL_TWO) {
      const auto function = schema->get_sub_part_option().get_part_func_type();
      fact.subpartition_histograms = is_range_part(function) || is_list_part(function);
    }
  }
  fact.code = ret;
  return fact;
}

int32_t use_analyze_default_columns(AnalyzeBindAdapter &ctx, size_t index, bool subpartition_histograms) noexcept
{
  auto &table = ctx.statement.tables_.at(index);
  table.gather_subpartition_histograms = subpartition_histograms;
  return pl::ObDbmsStats::set_default_column_params(table.columns);
}

int32_t select_analyze_histogram(AnalyzeBindAdapter &ctx, rust::Slice<const AnalyzeColumnInput> columns,
    uint64_t buckets) noexcept
{
  int ret = OB_SUCCESS;
  auto &table = ctx.statement.tables_.at(0);
  const ObTableSchema *schema = nullptr;
  OZ(analyze_table_schema(ctx, table.table_id, schema));
  for (const auto &input : columns) {
    if (OB_FAIL(ret)) {
      break;
    }
    const auto *column = schema->get_column_schema(syntax_text(input.name));
    if (column == nullptr) {
      ret = OB_ERR_COLUMN_NOT_FOUND;
    } else {
      for (int64_t i = 0; i < table.columns.count(); ++i) {
        auto &param = table.columns.at(i);
        if (param.column_id_ == column->get_column_id()) {
          if (param.is_valid_opt_col()) {
            param.set_need_basic_stat();
            param.bucket_num_ = buckets;
            param.set_size_manual();
          }
          break;
        }
      }
    }
  }
  return ret;
}

int32_t prune_analyze_columns(AnalyzeBindAdapter &ctx) noexcept
{
  int ret = OB_SUCCESS;
  ObSEArray<ObColumnStatParam, 4> selected;
  auto &tables = ctx.statement.tables_;
  for (int64_t index = 0; OB_SUCC(ret) && index < tables.count(); ++index) {
    auto &table = tables.at(index);
    selected.reuse();
    for (int64_t i = 0; OB_SUCC(ret) && i < table.columns.count(); ++i) {
      if (table.columns.at(i).need_col_stat()) {
        OZ(selected.push_back(table.columns.at(i)));
      }
    }
    OZ(table.columns.assign(selected));
  }
  return ret;
}
} // namespace command
} // namespace oceanbase::sql
