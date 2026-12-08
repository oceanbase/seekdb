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

#pragma once

#include <optional>
#include <utility>
#include "rust/sql_command.h"
#include "sql/resolver/ob_cmd.h"
#include "sql/optimizer/stat/ob_stat_define.h"
#include "sql/resolver/ob_stmt.h"

namespace oceanbase::sql
{
class ObStmtResolver;

struct AnalyzeTableStats
{
  common::ObString database;
  common::ObString table;
  uint64_t database_id = common::OB_INVALID_ID;
  uint64_t table_id = common::OB_INVALID_ID;
  share::schema::ObTableType table_type = share::schema::MAX_TABLE_TYPE;
  share::schema::ObPartitionLevel partition_level = share::schema::PARTITION_LEVEL_ZERO;
  bool gather_subpartition_histograms = false;
  common::ObSEArray<common::PartInfo, 4> partitions;
  common::ObSEArray<common::PartInfo, 4> subpartitions;
  common::ObSEArray<common::ObColumnStatParam, 4> columns;
  common::ObSEArray<common::ObColumnGroupStatParam, 4> column_groups;

  int assign(const AnalyzeTableStats &other);
  int fill(ObExecContext &ctx, common::ObTableStatParam &param) const;
};

class AnalyzeTableStmt final : public ObStmt, public ObICmd
{
public:
  command::DispatchRoute dispatch_route() const override { return command::DispatchRoute::Analyze; }
  AnalyzeTableStmt() : ObStmt(nullptr, stmt::T_ANALYZE) {}
  int get_cmd_type() const override { return get_stmt_type(); }

  void set_request(rust::Box<command::AnalyzeBinding> request)
  {
    request_.emplace(std::move(request));
  }

  const command::AnalyzeBinding *request() const
  {
    return request_.has_value() ? &**request_ : nullptr;
  }

  common::ObSEArray<AnalyzeTableStats, 1, common::ModulePageAllocator, true> tables_;

private:
  std::optional<rust::Box<command::AnalyzeBinding>> request_;
};

namespace command
{
struct AnalyzeBindAdapter
{
  ObStmtResolver &resolver;
  ObResolverParams &params;
  AnalyzeTableStmt &statement;
};
} // namespace command
} // namespace oceanbase::sql
