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

#pragma once
#include <optional>
#include <utility>

#include "rust/sql_command.h"
#include "sql/resolver/cmd/ob_cmd_stmt.h"
#include "sql/resolver/dml/ob_select_resolver.h"

namespace oceanbase::sql
{
class TableMergeStmt : public ObCMDStmt
{
public:
  command::DispatchRoute dispatch_route() const override { return command::DispatchRoute::TableMerge; }
  TableMergeStmt() : ObCMDStmt(stmt::T_MERGE_TABLE) {}

  void set_request(rust::Box<command::TableComparisonBinding> request)
  {
    request_.emplace(std::move(request));
  }

  const command::TableComparisonBinding *request() const
  {
    return request_ ? &**request_ : nullptr;
  }

private:
  std::optional<rust::Box<command::TableComparisonBinding>> request_;
};

class TableMergeResolver : public ObStmtResolver
{
public:
  explicit TableMergeResolver(ObResolverParams &params) : ObStmtResolver(params) {}
  int resolve(const peg::Node &node);
};

class TableDiffResolver : public ObSelectResolver
{
public:
  explicit TableDiffResolver(ObResolverParams &params) : ObSelectResolver(params) {}
  int resolve(const peg::Node &node) override;
};

class TableMergeExecutor
{
public:
  int execute(ObExecContext &ctx, TableMergeStmt &stmt);
};
} // namespace oceanbase::sql
