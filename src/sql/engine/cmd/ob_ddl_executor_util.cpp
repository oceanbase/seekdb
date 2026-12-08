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
#include "share/schema/legacy_ddl.h"
#include "common/ob_timeout_ctx.h"
#include "query/command/ob_local_command_service.h"
#include "share/ob_server_struct.h"
#include "query/command/ob_root_command_service.h"
#include "lib/stat/ob_diagnostic_info_guard.h"
#include "ob_ddl_executor_util.h"
#include "query/engine/cmd/ob_ddl_execution.h"
#include "share/ob_ddl_task_executor.h"
#include "share/ob_ex_rpc.h"
#include "share/ob_structured_event_logger.h"
#include "share/ob_share_util.h"
#include "share/schema/ob_schema_utils.h"

namespace oceanbase
{
using namespace common;
using namespace share;
using namespace share::schema;
namespace sql
{
int ObDDLExecutorUtil::handle_session_exception(ObSQLSessionInfo &session)
{
  int ret = OB_SUCCESS;
  
  bool write_enabled = true;
  if (OB_UNLIKELY(session.is_query_killed())) {
    ret = OB_ERR_QUERY_INTERRUPTED;
  } else if (OB_UNLIKELY(session.is_zombie())) {
    ret = OB_SESSION_KILLED;
  } else if (OB_FAIL(ObShareUtil::is_server_write_enabled(write_enabled))) {
  } else if (!write_enabled) {
    ret = OB_SESSION_KILLED;
  }
  return ret;
}

namespace command
{
struct DdlWaitAdapter
{
  ObSQLSessionInfo *session = nullptr;
  query::ObIQueryRuntimeEnvironment *runtime = nullptr;
  query::ObILocalCommandService *local_commands = nullptr;
  ObDDLErrorMessageTableOperator::ObBuildDDLErrorMessage error_message;
  int64_t forward_user_msg_len = 0;
};

TaskObservation observe_ddl_task(DdlWaitAdapter &ctx, int64_t task_id, bool retry_task) noexcept
{
  if (retry_task) {
    const ObAddr unused_addr;
    const int ret = ObDDLErrorMessageTableOperator::get_ddl_error_message(
        task_id, -1 /* target_object_id */, unused_addr, true /* is_ddl_retry_task */,
        *GCTX.sql_proxy_, ctx.error_message, ctx.forward_user_msg_len);
    return {ret == OB_SUCCESS, false};
  }
  const int ret = ObDDLErrorMessageTableOperator::get_ddl_error_message(
      task_id, *GCTX.sql_proxy_, ctx.error_message);
  const bool retryable = ret == OB_SUCCESS && ctx.error_message.ret_code_ != OB_SUCCESS
      && share::ObIDDLTask::in_ddl_retry_white_list(ctx.error_message.ret_code_);
  return {ret == OB_SUCCESS, retryable};
}

bool ddl_writes_blocked() noexcept
{
  bool write_enabled = true;
  return OB_SUCCESS == ObShareUtil::is_server_write_enabled(write_enabled) && !write_enabled;
}

int32_t ddl_session_interruption(const DdlWaitAdapter &ctx, bool index_drop) noexcept
{
  if (ctx.session == nullptr) {
    return OB_SUCCESS;
  }
  return index_drop ? ctx.session->check_session_status() : ObDDLExecutorUtil::handle_session_exception(*ctx.session);
}

bool request_ddl_cancel(const DdlWaitAdapter &ctx) noexcept
{
  const ObTaskId task_id = *ObCurTraceId::get_trace_id();
  auto &local_commands = *ctx.local_commands;
  int ret = ex_rpc::sync_call([&] {
    return local_commands.cancel_sys_task(task_id);
  });
  if (ret == OB_ENTRY_NOT_EXIST) {
    ret = OB_SUCCESS;
  }

  SERVER_EVENT_ADD("ddl", "finish cancel ddl task",
    "ret", ret,
    "trace_id", task_id,
    "rpc_dest", GCTX.self_addr());
  LOG_INFO("finish cancel ddl task", K(ret), K(task_id), "rpc_dest", GCTX.self_addr(), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));
  if (ret != OB_SUCCESS) {
    LOG_WARN("cancel ddl task failed", K(ret));
  }
  return ret == OB_SUCCESS;
}

bool ddl_runtime_stopping(const DdlWaitAdapter &ctx) noexcept
{
  return query::query_server_stopped(*ctx.runtime);
}

void pause_ddl_poll(uint64_t interval_us) noexcept
{
  ob_usleep(interval_us);
}
} // namespace command

namespace
{
int ddl_wait_error(const command::TaskWaitResult &outcome)
{
  using command::TaskWaitStatus;
  int ret = OB_SUCCESS;
  switch (outcome.status) {
    case TaskWaitStatus::Completed:
    case TaskWaitStatus::Pending:
      break;
    case TaskWaitStatus::Retry:
      ret = OB_EAGAIN;
      break;
    case TaskWaitStatus::InvalidTask:
      ret = OB_INVALID_ARGUMENT;
      break;
    case TaskWaitStatus::Interrupted:
      ret = outcome.session_error;
      break;
    case TaskWaitStatus::Standby:
    case TaskWaitStatus::ShuttingDown:
      ret = outcome.status == TaskWaitStatus::Standby ? OB_STANDBY_DATABASE_READ_ONLY : OB_TIMEOUT;
      FORWARD_USER_ERROR(ret, "DDL execution status is undecided, please check later if it finishes successfully or not.");
      break;
    default:
      ret = OB_ERR_UNEXPECTED;
      break;
  }
  return ret;
}

void forward_retry_task_result(const command::DdlWaitAdapter &wait)
{
  const auto &error_message = wait.error_message;
  const int ret = error_message.ret_code_;
  const int64_t len = wait.forward_user_msg_len;
  if (OB_UNLIKELY(len == 0 && OB_SUCCESS != ret)) {
    const char *str_user_error = ob_errpkt_strerror(ret);
    FORWARD_USER_ERROR(ret, str_user_error);
    FLOG_INFO("error code is not succ, but forward user msg is null", K(ret), K(error_message), K(str_user_error));
  } else if (len > 0) {
    int64_t pos = 0;
    rpc::frame::ObResultCode result_code;
    if (OB_SUCCESS != result_code.deserialize(error_message.user_message_, len, pos)) {
    } else if (OB_UNLIKELY(OB_SUCCESS != result_code.rcode_)) {
      FORWARD_USER_ERROR(result_code.rcode_, result_code.msg_);
    } else {
      for (int64_t i = 0; i < result_code.warnings_.count(); ++i) {
        const auto &warning_item = result_code.warnings_.at(i);
        if (USER_WARN == warning_item.log_level_) {
          FORWARD_USER_WARN(warning_item.code_, warning_item.msg_);
        } else if (USER_NOTE == warning_item.log_level_) {
          FORWARD_USER_NOTE(warning_item.code_, warning_item.msg_);
        } else {
          LOG_WARN("unknown log type", K(ret), "warning", warning_item.log_level_);
          break;
        }
      }
    }
  }
}
} // namespace

int ObDDLExecutorUtil::wait_ddl_finish(const int64_t task_id,
    const bool ddl_need_retry_at_executor,
    ObSQLSessionInfo *session,
    query::ObIQueryRuntimeEnvironment &runtime_environment,
    query::ObILocalCommandService &local_command_service,
    const bool is_support_cancel)
{
  int ret = OB_SUCCESS;
  THIS_WORKER.set_timeout_ts(ObTimeUtility::current_time() + OB_MAX_USER_SPECIFIED_TIMEOUT);
  command::DdlWaitAdapter wait{session, &runtime_environment, &local_command_service};
  const auto &error_message = wait.error_message;
  if (OB_UNLIKELY(task_id <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    SERVER_EVENT_ADD("ddl", "start wait ddl finish",
      "ret", ret,
      "trace_id", *ObCurTraceId::get_trace_id(),
      "task_id", task_id,
      "rpc_dest", GCTX.self_addr());
    LOG_INFO("start wait ddl finsih", K(task_id), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));
    const auto mode = is_support_cancel
        ? command::TaskWaitMode::CancellableSchemaChange
        : command::TaskWaitMode::SchemaChange;
    const auto outcome = command::wait_ddl_task(wait, task_id, mode, ddl_need_retry_at_executor);
    if (outcome.status == command::TaskWaitStatus::Completed
        || outcome.status == command::TaskWaitStatus::CompletedSilently) {
      ret = error_message.ret_code_;
      if (ret != OB_SUCCESS && outcome.status == command::TaskWaitStatus::Completed) {
        FORWARD_USER_ERROR(ret, error_message.user_message_);
      }
    } else {
      ret = ddl_wait_error(outcome);
    }
    SERVER_EVENT_ADD("ddl", "end wait ddl finish",
      "ret", error_message.ret_code_,
      "trace_id", *ObCurTraceId::get_trace_id(),
      "task_id", task_id,
      "rpc_dest", GCTX.self_addr());
    LOG_INFO("finish wait ddl", K(ret), K(task_id), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()), K(error_message));
  }
  return ret;
}

int ObDDLExecutorUtil::wait_drop_index_finish(const int64_t task_id, ObSQLSessionInfo &session)
{
  int ret = OB_SUCCESS;
  if (task_id <= 0) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    THIS_WORKER.set_timeout_ts(ObTimeUtility::current_time() + OB_MAX_USER_SPECIFIED_TIMEOUT);
    command::DdlWaitAdapter wait;
    wait.session = &session;
    const auto outcome = command::wait_ddl_task(wait, task_id, command::TaskWaitMode::IndexDrop, false);
    if (outcome.status == command::TaskWaitStatus::Completed) {
      ret = wait.error_message.ret_code_;
      if (ret != OB_SUCCESS) {
        FORWARD_USER_ERROR(ret, wait.error_message.user_message_);
      }
    } else if (outcome.status == command::TaskWaitStatus::Standby) {
      ret = OB_STANDBY_DATABASE_READ_ONLY;
      FORWARD_USER_ERROR(ret, "DDL not finish, need check");
    } else {
      ret = ddl_wait_error(outcome);
    }
  }
  return ret;
}

int ObDDLExecutorUtil::wait_build_index_finish(const int64_t task_id, bool &is_finish)
{
  int ret = OB_SUCCESS;
  THIS_WORKER.set_timeout_ts(ObTimeUtility::current_time() + OB_MAX_USER_SPECIFIED_TIMEOUT);
  command::DdlWaitAdapter wait;
  const auto &error_message = wait.error_message;
  SERVER_EVENT_ADD("ddl", "start wait build index finish",
    "ret", ret,
    "trace_id", *ObCurTraceId::get_trace_id(),
    "task_id", task_id);
  LOG_INFO("start wait build index finish", K(task_id), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));

  const auto outcome = command::wait_ddl_task(wait, task_id, command::TaskWaitMode::Observe, false);
  is_finish = outcome.status == command::TaskWaitStatus::Completed;
  if (is_finish) {
    ret = error_message.ret_code_;
    if (ret != OB_SUCCESS) {
      FORWARD_USER_ERROR(ret, error_message.user_message_);
    }
  } else {
    ret = ddl_wait_error(outcome);
  }

  SERVER_EVENT_ADD("ddl", "end wait build index finish",
    "ret", error_message.ret_code_,
    "trace_id", *ObCurTraceId::get_trace_id(),
    "task_id", task_id);
  LOG_INFO("finish wait build index", K(ret), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()), K(error_message));
  return ret;
}

int ObDDLExecutorUtil::wait_ddl_retry_task_finish(const int64_t task_id,
    ObSQLSessionInfo &session,
    query::ObIQueryRuntimeEnvironment &runtime_environment,
    query::ObILocalCommandService &local_command_service,
    int64_t &affected_rows)
{
  int ret = OB_SUCCESS;
  affected_rows = 0;
  THIS_WORKER.set_timeout_ts(ObTimeUtility::current_time() + OB_MAX_USER_SPECIFIED_TIMEOUT);
  command::DdlWaitAdapter wait{&session, &runtime_environment, &local_command_service};
  const auto &error_message = wait.error_message;
  if (OB_UNLIKELY(task_id <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    SERVER_EVENT_ADD("ddl", "start wait ddl retry task finish",
      "ret", ret,
      "trace_id", *ObCurTraceId::get_trace_id(),
      "task_id", task_id,
      "rpc_dest", GCTX.self_addr());
    LOG_INFO("start wait ddl retry task finish", K(task_id), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()), K(error_message));

    const auto outcome = command::wait_ddl_task(wait, task_id, command::TaskWaitMode::RetryingChange, false);
    if (outcome.status == command::TaskWaitStatus::Completed) {
      ret = error_message.ret_code_;
      forward_retry_task_result(wait);
    } else {
      ret = ddl_wait_error(outcome);
    }
    affected_rows = error_message.affected_rows_;

    SERVER_EVENT_ADD("ddl", "end wait ddl retry task finish",
      "ret", error_message.ret_code_,
      "trace_id", *ObCurTraceId::get_trace_id(),
      "task_id", task_id,
      "rpc_dest", GCTX.self_addr());
    LOG_INFO("finish wait ddl retry task", K(ret), K(task_id), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()), K(error_message));
  }
  return ret;
}

}  // namespace sql

namespace query
{

int ObDDLExecution::wait_ddl_finish(
    const int64_t task_id,
    const bool ddl_need_retry_at_executor,
    sql::ObSQLSessionInfo *session,
    ObIQueryRuntimeEnvironment &runtime_environment,
    ObILocalCommandService &local_command_service,
    const bool is_support_cancel)
{
  return sql::ObDDLExecutorUtil::wait_ddl_finish(
      task_id, ddl_need_retry_at_executor, session,
      runtime_environment, local_command_service, is_support_cancel);
}

int ObDDLExecution::handle_session_exception(sql::ObSQLSessionInfo &session)
{
  return sql::ObDDLExecutorUtil::handle_session_exception(session);
}

} // namespace query
}  // namespace oceanbase
