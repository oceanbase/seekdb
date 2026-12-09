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
#include "ob_index_executor.h"
#include "share/schema/legacy_ddl.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "share/ob_local_ddl_serial_call.h"
#include "query/command/ob_root_command_service.h"

#include "sql/engine/cmd/ob_ddl_executor_util.h"
#include "sql/engine/cmd/ob_partition_executor_utils.h"
#include "share/ob_structured_event_logger.h"

using namespace oceanbase::common;
namespace oceanbase
{
using namespace oceanbase::share::schema;

namespace sql
{

namespace command
{
struct CreateIndexAdapter
{
  ObExecContext &execution;
  ObSQLSessionInfo &session;
  obcall::ObCreateIndexArg &index;
  obcall::ObAlterTableRes &submission;
  int64_t start_time = 0;
  int64_t submitted_time = 0;
};

IndexBuildSubmission submit_index_build(CreateIndexAdapter &ctx) noexcept
{
  ctx.start_time = ObTimeUtility::current_time();
  const int ret = share::local_ddl_serial_call([&] {
    return ctx.execution.root_command_service().create_index(ctx.index, ctx.submission);
  });
  ctx.submitted_time = ObTimeUtility::current_time();
  return {ret, ctx.submission.task_id_, ctx.submission.index_table_id_, ctx.submission.schema_version_,
      ctx.submission.index_table_id_ != OB_INVALID_ID, ctx.submission.ddl_need_retry_at_executor_};
}

void assign_index_identity(CreateIndexAdapter &ctx, uint64_t index_id, int64_t version) noexcept
{
  ctx.index.index_schema_.set_table_id(index_id);
  ctx.index.index_schema_.set_schema_version(version);
}

int32_t wait_for_created_index(const CreateIndexAdapter &ctx, int64_t task_id,
    bool retry_at_executor) noexcept
{
  return ObDDLExecutorUtil::wait_ddl_finish(task_id, retry_at_executor, &ctx.session,
      *ctx.execution.get_query_runtime_environment(), ctx.execution.local_command_service());
}
} // namespace command

int ObCreateIndexExecutor::execute(ObExecContext &ctx, ObCreateIndexStmt &stmt)
{
  int ret = OB_SUCCESS;
  auto &index = stmt.get_create_index_arg();
  const auto *binding = stmt.get_create_index_binding();
  ObSQLSessionInfo *session = ctx.get_my_session();
  const bool system_index = is_inner_table(index.index_table_id_);
  obcall::ObAlterTableRes submission;
  ObString first_stmt;
  int64_t start_time = 0;
  int64_t submitted_time = 0;

  if (OB_FAIL(stmt.get_first_stmt(first_stmt))) {
  } else if (FALSE_IT(index.ddl_stmt_str_ = first_stmt)) {
  } else if (OB_ISNULL(session) || OB_ISNULL(binding)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(GET_SQL_EXECUTOR_CTX(ctx))) {
    ret = OB_NOT_INIT;
    LOG_WARN("get task executor context failed");
  } else if (OB_FAIL(ObPartitionExecutorUtils::calc_values_exprs(ctx, stmt))) {
  } else {
    if (index.session_id_ == OB_INVALID_ID) {
      index.session_id_ = session->get_sessid_for_table();
    }
    index.is_inner_ = session->is_inner();
    index.parallelism_ = stmt.get_parallelism();
    index.data_version_ = DATA_CURRENT_VERSION;
    command::CreateIndexAdapter adapter{ctx, *session, index, submission};
    const auto result = binding->execute_index_build(adapter, system_index);
    ret = result.missing_index ? OB_ERR_ADD_INDEX : result.code;
    start_time = adapter.start_time;
    submitted_time = adapter.submitted_time;
  }
  SERVER_EVENT_ADD("ddl", "create index execute finish",
    "ret", ret,
    "trace_id", *ObCurTraceId::get_trace_id(),
    "task_id", submission.task_id_,
    "table_id", submission.index_table_id_,
    "schema_version", submission.schema_version_);
  SQL_ENG_LOG(INFO, "finish create index execute.", K(ret),
              "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));
  const int64_t end_time = ObTimeUtility::current_time();
  LOG_INFO("[create_index]", KR(ret),
           "cost", end_time - start_time,
           "execute_time", submitted_time - start_time,
           "wait_schema", 0L,
           "wait_ddl_task", end_time - submitted_time,
           "index_name", index.index_name_);
  return ret;
}

namespace command
{
int set_drop_index_stmt_str(
    obcall::ObDropIndexArg &drop_index_arg,
    common::ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  char *buf = NULL;
  int64_t buf_len = OB_MAX_SQL_LENGTH;
  int64_t pos = 0;

  if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(buf_len)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                        "ALTER TABLE `%.*s`.`%.*s` DROP INDEX `%.*s`",
                        drop_index_arg.database_name_.length(),
                        drop_index_arg.database_name_.ptr(),
                        drop_index_arg.table_name_.length(),
                        drop_index_arg.table_name_.ptr(),
                        drop_index_arg.index_name_.length(),
                        drop_index_arg.index_name_.ptr()))) {
  } else {
    drop_index_arg.ddl_stmt_str_.assign_ptr(buf, static_cast<int32_t>(pos));
  }

  return ret;
}

struct AlterIndexObserverAdapter
{
  ObSQLSessionInfo &session;
  query::ObIRootCommandService &root_commands;
  const obcall::ObCreateIndexArg &index;
  common::ObIAllocator &allocator;
  int64_t task_id;
};

AlterIndexInterruption alter_index_interruption(const AlterIndexObserverAdapter &ctx) noexcept
{
  const int ret = ctx.session.check_session_status();
  return {ret, ret == OB_ERR_QUERY_INTERRUPTED || ret == OB_SESSION_KILLED};
}

IndexBuildObservation observe_alter_index(const AlterIndexObserverAdapter &ctx) noexcept
{
  bool completed = false;
  const int ret = ObDDLExecutorUtil::wait_build_index_finish(ctx.task_id, completed);
  if (ret == OB_SUCCESS) {
    const uint64_t index_table_id = ctx.index.index_schema_.get_table_id();
    LOG_INFO("index status", K(index_table_id), K(completed));
  }
  return {ret, completed};
}

void drop_unfinished_index(AlterIndexObserverAdapter &ctx) noexcept
{
  obcall::ObDropIndexArg drop;
  drop.index_table_id_ = ctx.index.index_schema_.get_table_id();
  drop.session_id_ = ctx.index.session_id_;
  drop.index_name_ = ctx.index.index_name_;
  drop.table_name_ = ctx.index.table_name_;
  drop.database_name_ = ctx.index.database_name_;
  drop.index_action_type_ = obcall::ObIndexArg::DROP_INDEX;
  drop.is_add_to_scheduler_ = false;
  int ret = OB_SUCCESS;
  ObDropIndexRes result;
  if (OB_FAIL(set_drop_index_stmt_str(drop, ctx.allocator))) {
    LOG_WARN("prepare interrupted index cleanup failed", K(ret));
  } else if (OB_FAIL(share::local_ddl_serial_call([&] {
        return ctx.root_commands.drop_index(drop, result);
      }))) {
    LOG_WARN("interrupted index cleanup failed", K(ret));
  }
}
} // namespace command

int ObCreateIndexExecutor::sync_check_index_status(ObSQLSessionInfo &session,
    query::ObIRootCommandService &root_commands, const obcall::ObCreateIndexArg &index,
    const obcall::ObAlterTableRes &submission, common::ObIAllocator &allocator,
    bool is_update_global_indexes)
{
  THIS_WORKER.set_timeout_ts(ObTimeUtility::current_time() + OB_MAX_USER_SPECIFIED_TIMEOUT);
  command::AlterIndexObserverAdapter adapter{session, root_commands, index, allocator, submission.task_id_};
  const auto result = command::wait_alter_index(adapter, index.index_schema_.get_table_id() != OB_INVALID_ID,
      index.if_not_exist_, !is_update_global_indexes);
  return result.missing_index ? OB_ERR_ADD_INDEX : result.code;
}

}/* ns sql*/
}/* ns oceanbase */
