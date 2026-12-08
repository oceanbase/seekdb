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

#define USING_LOG_PREFIX SQL_ENG
#include "rust/config.h"
#include "sql/engine/cmd/ob_lock_table_executor.h"
#include "sql/resolver/ddl/ob_lock_table_stmt.h"
#include "sql/engine/ob_exec_context.h"
#include "sql/tablelock/ob_mysql_lock_table_executor.h"
#include "data_plane/tablelock/ob_table_lock_target.h"

namespace oceanbase
{
using namespace common;
using namespace share::schema;
using namespace transaction::tablelock;
namespace sql
{

namespace command
{
struct TableLockAdapter
{
  ObExecContext &execution;
};

int32_t apply_session_table_locks(TableLockAdapter &ctx, rust::Slice<const SessionTableLockTarget> targets) noexcept
{
  int ret = OB_SUCCESS;
  ObSEArray<data_plane::ObTableLockTarget, 2> locks;
  for (const auto &target : targets) {
    const auto mode = target.mode == SessionTableLockMode::Write ? EXCLUSIVE : SHARE;
    OZ(locks.push_back(data_plane::ObTableLockTarget(target.table_id, mode)));
  }
  ObMySQLLockTableExecutor executor;
  OZ(executor.execute(ctx.execution, locks));
  return ret;
}

int32_t release_session_table_locks(TableLockAdapter &ctx) noexcept
{
  ObMySQLUnlockTableExecutor executor;
  return executor.execute(ctx.execution);
}
} // namespace command

int ObLockTableExecutor::execute(ObExecContext &ctx, ObLockTableStmt &stmt)
{
  const auto *request = stmt.request();
  command::TableLockAdapter adapter{ctx};
  return request == nullptr ? OB_ERR_UNEXPECTED : request->execute_table_lock(config::enable_lock_priority(), adapter);
}

} // namespace sql
} // namespace oceanbase
