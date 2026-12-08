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

#include "rust/sql_command.h"
#include "sql/resolver/ddl/command_stmt.h"

namespace oceanbase::sql
{
class ObDMLStmt;
class OutlineCommandStmt final : public DdlCommandStmt<command::OutlineBinding>
{
public:
  command::DispatchRoute dispatch_route() const override { return command::DispatchRoute::Outline; }
  OutlineCommandStmt() : DdlCommandStmt(stmt::T_CREATE_OUTLINE) {}
  ObDMLStmt *query_ = nullptr;
};

namespace command
{
struct OutlineBindAdapter
{
  ObResolverParams &resolver;
  ObDMLStmt *&query;
};

struct OutlineExecutionAdapter
{
  ObExecContext &execution;
  ObDMLStmt *query;
  common::ObString ddl_sql;
};
} // namespace command
} // namespace oceanbase::sql
