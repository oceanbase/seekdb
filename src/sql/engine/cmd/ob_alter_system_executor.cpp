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

#include <cstring>
#include "sql/engine/cmd/ob_alter_system_executor.h"
#include "query/command/ob_local_command_service.h"
#include "query/command/ob_root_command_service.h"
#include "share/rc/ob_server_runtime.h"
#include "share/ob_tenant_role_transition_service.h"
#include "share/ob_ex_rpc.h"
#include "share/ob_server_struct.h"
#include "data_plane/scheduler/ob_dag_warning_history.h"
#include "sql/pl/pl_cache/ob_pl_cache_mgr.h"
#include "sql/plan_cache/ob_ps_cache.h"
#include "sql/syntax.h"

namespace oceanbase
{
using namespace common;
using namespace obcall;
using namespace share;
using namespace omt;
using namespace obmysql;
namespace sql
{
namespace command
{
int32_t evict_cache(CacheExecution request) noexcept
{
  int ret = OB_SUCCESS;
  if (request.action == CacheAction::DagWarnings) {
    share::clear_dag_warning_history();
  } else if (request.action == CacheAction::KeyValue) {
    auto &cache = ObKVGlobalCache::get_instance();
    if (request.text.empty()) {
      if (OB_SUCC(ret = cache.erase_cache())) {
        LOG_INFO("success erase all kvcache");
      }
    } else {
      char name[OB_MAX_RUNTIME_NAME_LENGTH + 1] = {};
      if (request.text.size() >= sizeof(name)) {
        ret = OB_BUF_NOT_ENOUGH;
      } else {
        std::memcpy(name, request.text.data(), request.text.size());
        if (OB_SUCC(ret = cache.erase_cache(name))) {
          LOG_INFO("success erase kvcache", K(name));
        }
      }
    }
  } else if (request.action == CacheAction::PreparedStatements) {
    SERVER_MODULE_SCOPE {
      auto *cache = ::oceanbase::share::server_service<ObPsCache>();
      if (OB_ISNULL(cache)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (cache->is_inited()) {
        ret = cache->cache_evict_all_ps();
      }
    }
  } else {
    SERVER_MODULE_SCOPE {
      auto *cache = ::oceanbase::share::server_service<ObPlanCache>();
      if (OB_ISNULL(cache)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        switch (request.action) {
          case CacheAction::Plans:
            ret = cache->flush_plan_cache();
            break;
          case CacheAction::PlanSql:
            ret = cache->flush_plan_cache_by_sql_id(request.database, syntax_text(request.text));
            break;
          case CacheAction::Procedures:
            ret = cache->flush_pl_cache();
            break;
          case CacheAction::ProcedureSql: {
            ObString sql_id = syntax_text(request.text);
            ret = cache->flush_pl_cache_single_cache_obj<pl::ObGetPLKVEntryBySQLIDOp>(request.database, sql_id);
            break;
          }
          case CacheAction::ProcedureSchema:
            ret = cache->flush_pl_cache_single_cache_obj<pl::ObGetPLKVEntryBySchemaIdOp>(
                request.database, request.value);
            break;
          case CacheAction::ProceduresInDatabase: {
            uint64_t any_schema = OB_INVALID_ID;
            ret = cache->flush_pl_cache_single_cache_obj<pl::ObGetPLKVEntryByDbIdOp>(request.database, any_schema);
            break;
          }
          case CacheAction::Library:
            ret = cache->flush_lib_cache();
            break;
          case CacheAction::LibraryNamespace:
            ret = cache->flush_lib_cache_by_ns(static_cast<ObLibCacheNameSpace>(request.value));
            break;
          default:
            ret = OB_INVALID_ARGUMENT;
            break;
        }
      }
    }
  }
  return ret;
}

int32_t suspend_merge(const ObExecContext &ctx) noexcept
{
  return ctx.root_command_service().suspend_merge();
}

int32_t resume_merge(const ObExecContext &ctx) noexcept
{
  return ctx.root_command_service().resume_merge();
}

int32_t clear_merge_error(const ObExecContext &ctx) noexcept
{
  return ctx.root_command_service().clear_merge_error();
}

int32_t cancel_task(const ObExecContext &ctx, rust::Slice<const uint8_t> id) noexcept
{
  int ret = OB_SUCCESS;
  char trace_text[OB_TRACE_STAT_BUFFER_SIZE] = {};
  share::ObTaskId task_id;
  if (id.empty() || id.size() >= sizeof(trace_text)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    std::memcpy(trace_text, id.data(), id.size());
    if (OB_FAIL(task_id.parse_from_buf(trace_text))
        || task_id.get_addr().using_ipv6() != (trace_text[0] == 'Z')) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      LOG_INFO("cancel sys task log", K(task_id));
      auto &local_commands = ctx.local_command_service();
      ret = ex_rpc::sync_call([&] {
        return local_commands.cancel_sys_task(task_id);
      });
    }
  }
  return ret;
}
} // namespace command

namespace command
{
int32_t minor_freeze(const ObExecContext &ctx, uint64_t tablet_id) noexcept
{
  ObMinorFreezeArg arg;
  arg.tablet_id_ = tablet_id;
  return ctx.root_command_service().root_minor_freeze(arg);
}

FreezeResult major_freeze(const ObExecContext &ctx) noexcept
{
  const int code = ctx.root_command_service().major_freeze();
  const bool pending = code == OB_FROZEN_INFO_ALREADY_EXIST || code == OB_MAJOR_FREEZE_NOT_FINISHED;
  LOG_INFO("major freeze request finished", K(code), K(pending));
  return {pending ? OB_SUCCESS : code, pending};
}

int32_t tablet_major_freeze(const ObExecContext &ctx, uint64_t tablet_id) noexcept
{
  return ctx.root_command_service().tablet_major_freeze(ObTabletID(tablet_id));
}

int32_t transition_role(TransitionOperation operation, bool verify) noexcept
{
  using Transition = share::ObTenantRoleTransitionOp;
  Transition transition;
  switch (operation) {
    case TransitionOperation::Standby: transition = Transition::SWITCHOVER_TO_STANDBY; break;
    case TransitionOperation::Primary: transition = Transition::SWITCHOVER_TO_PRIMARY; break;
    case TransitionOperation::Failover: transition = Transition::FAILOVER_TO_PRIMARY; break;
    default: return OB_ERR_UNEXPECTED;
  }
  int ret = OB_SUCCESS;
  auto *service = share::server_service<share::ObITenantRoleTransitionService>();
  if (service == nullptr) {
    ret = OB_NOT_INIT;
    LOG_WARN("server role transition service is not initialized", KR(ret), K(transition));
  } else if (OB_FAIL(service->execute(transition, verify))) {
    LOG_WARN("failed to execute server role transition", KR(ret), K(transition), K(verify));
  }
  return ret;
}

int32_t set_tracepoint(const ObExecContext &ctx, TracepointRequest request) noexcept
{
  int ret = OB_SUCCESS;
  if (ctx.get_local_command_service() == nullptr) {
    ret = OB_NOT_INIT;
  } else {
    ObSetTracepointParam param;
    param.event_no_ = request.number;
    param.event_name_ = syntax_text(request.name);
    param.occur_ = request.occurrence;
    param.trigger_freq_ = request.frequency;
    param.error_code_ = request.error;
    param.cond_ = request.condition;
    if (OB_FAIL(ctx.local_command_service().set_tracepoint(param))) {
    } else {
      LOG_INFO("set tracepoint locally", K(param));
    }
  }
  return ret;
}
int32_t write_configuration(const ObExecContext &ctx,
    rust::Slice<const ConfigurationWrite> updates) noexcept
{
  int ret = OB_SUCCESS;
  ObAdminSetConfigArg arg;
  for (const auto &update : updates) {
    if (OB_FAIL(ret)) {
      break;
    }
    HEAP_VAR(ObAdminSetConfigItem, item) {
      OZ(item.name_.assign(syntax_text(update.name)));
      OZ(item.value_.assign(syntax_text(update.value)));
      OZ(item.comment_.assign(syntax_text(update.comment)));
      item.is_reset_ = update.reset;
      OZ(arg.items_.push_back(item));
    }
  }
  OZ(ctx.root_command_service().admin_set_config(arg));
  return ret;
}
} // namespace command

int RustManagementExecutor::execute(ObExecContext &ctx, RustManagementStmt &stmt)
{
  int ret = OB_SUCCESS;
  const auto type = stmt.get_stmt_type();
  const bool cancel = type == stmt::T_CANCEL_TASK;
  const bool needs_task_context = type == stmt::T_FREEZE || type == stmt::T_ADMIN_MERGE
      || type == stmt::T_CLEAR_MERGE_ERROR
      || type == stmt::T_ALTER_SYSTEM_SET_PARAMETER || type == stmt::T_ALTER_SYSTEM_RESET_PARAMETER;
  if (cancel && ctx.get_local_command_service() == nullptr) {
    ret = OB_ERR_SYS;
    LOG_ERROR("local command service is not bound", K(ret));
  } else if (needs_task_context && GET_SQL_EXECUTOR_CTX(ctx) == nullptr) {
    ret = OB_NOT_INIT;
    LOG_WARN("get task executor context failed");
  } else if (!stmt.request_.has_value()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const auto result = (*stmt.request_)->execute_management(ctx, OB_TRACE_STAT_BUFFER_SIZE);
    switch (result.status) {
      case command::ManagementStatus::ServiceResult:
        ret = result.service_code;
        break;
      case command::ManagementStatus::InvalidTaskId:
        ret = OB_INVALID_ARGUMENT;
        break;
      case command::ManagementStatus::TaskIdTooLong:
        ret = OB_BUF_NOT_ENOUGH;
        break;
      case command::ManagementStatus::MajorFreezePending:
        LOG_USER_WARN(OB_FROZEN_INFO_ALREADY_EXIST,
            "larger frozen_scn already exist, prev merge may not finish");
        break;
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
  }
  return ret;
}

} // end namespace sql
} // end namespace oceanbase
