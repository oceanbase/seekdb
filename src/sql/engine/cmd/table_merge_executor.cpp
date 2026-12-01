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

#define USING_LOG_PREFIX SQL_ENG
#include "sql/resolver/cmd/table_comparison_command.h"

#include <inttypes.h>
#include "common/mysqlclient/ob_isql_client.h"
#include "query/session/ob_inner_sql_connection_access.h"
#include "sql/engine/ob_exec_context.h"
#include "sql/engine/ob_physical_plan_ctx.h"
#include "sql/session/ob_sql_session_info.h"

namespace oceanbase::sql
{
using namespace common;

namespace command
{
struct MergeSessionAdapter
{
  ObSQLSessionInfo &session;
  sqlclient::ObISQLConnection &connection;
};

bool merge_in_transaction(const MergeSessionAdapter &ctx) noexcept
{
  return ctx.session.is_in_transaction();
}

int32_t merge_start_transaction(MergeSessionAdapter &ctx) noexcept
{
  return ctx.connection.start_transaction();
}

int32_t merge_commit(MergeSessionAdapter &ctx) noexcept
{
  const int ret = ctx.connection.commit();
  if (ret != OB_SUCCESS) {
    LOG_WARN("failed to commit MERGE TABLE", K(ret));
  }
  return ret;
}

int32_t merge_rollback(MergeSessionAdapter &ctx) noexcept
{
  return ctx.connection.rollback();
}

MergeRows merge_count_conflicts(MergeSessionAdapter &ctx, rust::Slice<const uint8_t> sql) noexcept
{
  int ret = OB_SUCCESS;
  int64_t conflicts = 0;
  ObISQLClient::ReadResult rows;
  sqlclient::ObMySQLResult *result = nullptr;
  if (OB_FAIL(ctx.connection.execute_read(syntax_text(sql), rows))) {
  } else if (OB_ISNULL(result = rows.get_result())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    OZ(result->next());
    OZ(result->get_int("conflict_cnt", conflicts));
  }
  return {ret, conflicts};
}

MergeRows merge_write(MergeSessionAdapter &ctx, rust::Slice<const uint8_t> sql) noexcept
{
  int64_t affected_rows = 0;
  const int ret = ctx.connection.execute_write(syntax_text(sql), affected_rows);
  return {ret, affected_rows};
}
} // namespace command

int TableMergeExecutor::execute(ObExecContext &ctx, TableMergeStmt &stmt)
{
  int ret = OB_SUCCESS;
  ObSQLSessionInfo *session = ctx.get_my_session();
  sqlclient::ObISQLConnectionGuard connection;
  if (session == nullptr || ctx.get_sql_proxy() == nullptr || stmt.request() == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(query::ObInnerSQLConnectionAccess::create_spi_connection_with_external_session(
      session, connection))) {
  } else if (connection.get_ptr() == nullptr) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    command::MergeSessionAdapter service{*session, *connection.get_ptr()};
    const auto result = stmt.request()->execute_table_merge(service);
    ret = result.code;
    if (result.conflicts > 0) {
      char message[256];
      snprintf(message, sizeof(message),
          "MERGE TABLE: %" PRId64 " conflict(s) detected. Use THEIRS or OURS strategy to resolve. FAIL strategy is",
          result.conflicts);
      ret = OB_OP_NOT_ALLOW;
      LOG_USER_ERROR(OB_OP_NOT_ALLOW, message);
    } else if (OB_SUCC(ret) && ctx.get_physical_plan_ctx() != nullptr) {
      ctx.get_physical_plan_ctx()->set_affected_rows(result.affected_rows);
    }
  }
  return ret;
}
} // namespace oceanbase::sql
