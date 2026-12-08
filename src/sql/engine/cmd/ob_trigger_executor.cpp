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
#include "ob_trigger_executor.h"
#include "share/ob_local_ddl_serial_call.h"
#include "query/command/ob_root_command_service.h"
#include "sql/pl/ob_pl_package.h"
#include "sql/resolver/ddl/ob_trigger_resolver.h"

namespace oceanbase
{
using namespace obcall;
using namespace pl;
using namespace common;
using namespace share::schema;

namespace sql
{
static int analyze_dependencies(ObSchemaGetterGuard &schema_guard,
                                                  ObSQLSessionInfo *session_info,
                                                  ObPlanCache &plan_cache,
                                                  ObIPLSqlRuntime *pl_sql_runtime,
                                                  pl::ObPL *pl_engine,
                                                  ObMySQLProxy *sql_proxy,
                                                  ObIAllocator &allocator,
                                                  ObCreateTriggerArg &arg)
{
  int ret = OB_SUCCESS;
  
  const ObString &trigger_name = arg.trigger_info_.get_trigger_name();
  const ObString &db_name = arg.trigger_database_;
  const ObTriggerInfo *trigger_info = NULL;
  if (OB_FAIL(schema_guard.get_trigger_info( arg.trigger_info_.get_database_id(),
                                            trigger_name, trigger_info))) {
  } else if (NULL == trigger_info) {
    ret = OB_ERR_TRIGGER_NOT_EXIST;
  } else {
    if (OB_FAIL(ObTriggerResolver::analyze_trigger(schema_guard, session_info, plan_cache,
                                                   pl_sql_runtime, pl_engine, sql_proxy,
                                                   allocator, *trigger_info, db_name, arg.dependency_infos_))) {
    }
    if (OB_FAIL(ret) && ret != OB_ERR_UNEXPECTED) {
        LOG_USER_WARN(OB_ERR_TRIGGER_COMPILE_ERROR, "TRIGGER",
                      db_name.length(), db_name.ptr(),
                      trigger_name.length(), trigger_name.ptr());
        ObPL::insert_error_msg(ret);
        ret = OB_SUCCESS;
    }
    if (OB_SUCC(ret)) {
      arg.trigger_info_.deep_copy(*trigger_info);
      arg.error_info_.collect_error_info(&arg.trigger_info_);
      arg.in_second_stage_ = true;
      arg.with_replace_ = true;
    }
  }
  return ret;
}

namespace command
{
struct TriggerApplyAdapter
{
  ObExecContext &execution;
  ObCreateTriggerArg *physical;
  ObString ddl;
};

static TriggerPublishResult trigger_publication(int ret, const obcall::ObCreateTriggerRes &versions)
{
  const auto status = ret == OB_SUCCESS ? TriggerPublishStatus::Applied
      : ret == OB_ERR_TRIGGER_ALREADY_EXIST ? TriggerPublishStatus::AlreadyExists
      : ret == OB_ERR_PARALLEL_DDL_CONFLICT ? TriggerPublishStatus::ConcurrentChange
      : TriggerPublishStatus::Failed;
  return {status, ret, versions.table_schema_version_, versions.trigger_schema_version_};
}

TriggerPublishResult publish_trigger(TriggerApplyAdapter &ctx) noexcept
{
  obcall::ObCreateTriggerRes versions;
  ctx.physical->ddl_stmt_str_ = ctx.ddl;
  const int ret = share::local_ddl_serial_call([&] {
    return ctx.execution.root_command_service().create_trigger_with_res(*ctx.physical, versions);
  });
  return trigger_publication(ret, versions);
}

TriggerPublishResult analyze_trigger_dependencies(TriggerApplyAdapter &ctx) noexcept
{
  int ret = OB_SUCCESS;
  auto &execution = ctx.execution;
  OZ (ObSPIService::force_refresh_schema());
  CK (OB_NOT_NULL(execution.get_sql_ctx()));
  CK (OB_NOT_NULL(execution.get_sql_ctx()->schema_guard_));
  CK (OB_NOT_NULL(execution.get_my_session()));
  CK (OB_NOT_NULL(execution.get_sql_proxy()));
  CK (OB_NOT_NULL(execution.get_sql_exec_ctx().schema_service_));
  OZ (execution.get_sql_exec_ctx().schema_service_->get_runtime_schema_guard(
      *execution.get_sql_ctx()->schema_guard_));
  OZ (analyze_dependencies(*execution.get_sql_ctx()->schema_guard_, execution.get_my_session(),
      *execution.get_plan_cache(), execution.get_pl_sql_runtime(), execution.get_pl_engine(),
      execution.get_sql_proxy(), execution.get_allocator(), *ctx.physical));
  OZ (execution.get_sql_ctx()->schema_guard_->reset());
  return trigger_publication(ret, {});
}

TriggerPublishResult publish_trigger_dependencies(TriggerApplyAdapter &ctx,
    int64_t table_version, int64_t trigger_version) noexcept
{
  int ret = OB_SUCCESS;
  obcall::ObCreateTriggerRes result;
  auto &arg = *ctx.physical;
  arg.ddl_stmt_str_.reset();
  arg.based_schema_object_infos_.reset();
  OZ (arg.based_schema_object_infos_.push_back(ObBasedSchemaObjectInfo(arg.trigger_info_.get_base_object_id(),
      arg.trigger_info_.is_dml_type() ? TABLE_SCHEMA : USER_SCHEMA, table_version)));
  OZ (arg.based_schema_object_infos_.push_back(ObBasedSchemaObjectInfo(arg.trigger_info_.get_trigger_id(),
      TRIGGER_SCHEMA, trigger_version)));
  OZ (share::local_ddl_serial_call([&] {
    return ctx.execution.root_command_service().create_trigger_with_res(arg, result);
  }));
  return trigger_publication(ret, result);
}

int32_t drop_bound_trigger(const TriggerApplyAdapter &ctx, rust::Slice<const uint8_t> database,
    rust::Slice<const uint8_t> name, bool if_exists) noexcept
{
  ObDropTriggerArg arg;
  arg.trigger_database_ = syntax_text(database);
  arg.trigger_name_ = syntax_text(name);
  arg.if_exist_ = if_exists;
  arg.ddl_stmt_str_ = ctx.ddl;
  return share::local_ddl_serial_call([&] {
    return ctx.execution.root_command_service().drop_trigger(arg);
  });
}
} // namespace command

int TriggerMutationExecutor::execute(ObExecContext &ctx, TriggerMutationStmt &stmt)
{
  int ret = OB_SUCCESS;
  auto *physical = stmt.get_stmt_type() == stmt::T_CREATE_TRIGGER
      ? &static_cast<TriggerCreateStmt &>(stmt).physical() : nullptr;
  command::TriggerApplyAdapter adapter{ctx, physical, {}};
  if (OB_ISNULL(stmt.request())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(stmt.get_first_stmt(adapter.ddl))) {
  } else {
    const auto result = stmt.request()->execute_trigger(adapter);
    ret = result.code;
    if (result.already_exists && physical != nullptr) {
      const auto &name = physical->trigger_info_.get_trigger_name();
      LOG_USER_WARN(OB_ERR_TRIGGER_ALREADY_EXIST, name.length(), name.ptr());
    }
  }
  return ret;
}


} // namespace sql
} // namespace oceanbase
