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

#include "rust/sql_command.h"
#include "share/ob_rpc_struct.h"
#include "sql/resolver/ddl/command_stmt.h"

namespace oceanbase::sql
{
class TriggerMutationStmt : public DdlCommandStmt<command::TriggerBinding>
{
public:
  command::DispatchRoute dispatch_route() const override { return command::DispatchRoute::Trigger; }
  TriggerMutationStmt() : TriggerMutationStmt(stmt::T_DROP_TRIGGER) {}

protected:
  explicit TriggerMutationStmt(stmt::StmtType type) : DdlCommandStmt(type) {}
};

class TriggerCreateStmt final : public TriggerMutationStmt
{
public:
  TriggerCreateStmt() : TriggerMutationStmt(stmt::T_CREATE_TRIGGER) {}

  obcall::ObDDLArg &get_ddl_arg() override { return physical_; }
  obcall::ObCreateTriggerArg &physical() { return physical_; }

private:
  obcall::ObCreateTriggerArg physical_;
};
} // namespace oceanbase::sql
