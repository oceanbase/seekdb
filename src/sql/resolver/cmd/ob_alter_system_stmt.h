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

#ifndef OCEANBASE_RESOLVER_CMD_OB_ALTER_SYSTEM_STMT_
#define OCEANBASE_RESOLVER_CMD_OB_ALTER_SYSTEM_STMT_

#include <optional>
#include "rust/sql_command.h"
#include "share/cache/ob_cache_type.h"
#include "sql/resolver/cmd/ob_system_cmd_stmt.h"
#include "share/ob_rpc_struct.h"
#include "data_plane/scheduler/ob_sys_task_stat.h"
namespace oceanbase
{
namespace sql
{
// The statement factory owns this envelope. Rust owns the bound request.
class RustManagementStmt : public ObSystemCmdStmt
{
public:
  command::DispatchRoute dispatch_route() const override { return command::DispatchRoute::Management; }
  RustManagementStmt() : ObSystemCmdStmt(stmt::T_NONE) {}
  std::optional<rust::Box<command::ManagementBinding>> request_;
};

} // end namespace sql
} // end namespace oceanbase

#endif // OCEANBASE_RESOLVER_CMD_OB_ALTER_SYSTEM_STMT_
