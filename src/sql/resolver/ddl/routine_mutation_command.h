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
#include "share/ob_rpc_struct.h"
#include "sql/resolver/ddl/command_stmt.h"
#include "sql/resolver/ddl/ob_ddl_resolver.h"

namespace oceanbase::sql
{
class RoutineMutationStmt : public DdlCommandStmt<command::RoutineMutationBinding>
{
public:
  command::DispatchRoute dispatch_route() const override { return command::DispatchRoute::RoutineMutation; }
  RoutineMutationStmt() : RoutineMutationStmt(stmt::T_DROP_ROUTINE) {}

protected:
  explicit RoutineMutationStmt(stmt::StmtType type) : DdlCommandStmt(type) {}
};

class RoutineAlterStmt final : public RoutineMutationStmt
{
public:
  RoutineAlterStmt() : RoutineMutationStmt(stmt::T_ALTER_ROUTINE) {}

  obcall::ObDDLArg &get_ddl_arg() override { return physical_; }
  obcall::ObCreateRoutineArg &physical() { return physical_; }

private:
  obcall::ObCreateRoutineArg physical_;
};

class RoutineMutationResolver : public ObDDLResolver
{
public:
  explicit RoutineMutationResolver(ObResolverParams &params) : ObDDLResolver(params) {}
  int resolve(const peg::Node &statement);
};

class RoutineMutationExecutor
{
public:
  int execute(ObExecContext &ctx, RoutineMutationStmt &stmt);
};
} // namespace oceanbase::sql
