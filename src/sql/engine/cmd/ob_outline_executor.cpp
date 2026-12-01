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
#include "sql/engine/cmd/ob_outline_executor.h"
#include "share/ob_local_ddl_serial_call.h"
#include "query/command/ob_root_command_service.h"

#include "share/ob_version.h"
#include "sql/ob_sql.h"
#include "sql/resolver/ddl/outline_command.h"
#include "sql/optimizer/ob_log_plan.h"
#include "sql/optimizer/stat/ob_opt_stat_manager.h"

namespace oceanbase::sql
{
using namespace common;
using namespace share::schema;
using namespace obcall;
namespace
{
static int generate_logical_plan(ObExecContext &ctx,
                                             ObOptimizerContext &opt_ctx,
                                             ObDMLStmt *outline_stmt,
                                             ObLogPlan *&logical_plan)
{
  int ret = OB_SUCCESS;
  ObSQLSessionInfo *session_info = ctx.get_my_session();
  ObPlanCache *plan_cache = ctx.get_plan_cache();
  ObPhysicalPlan *phy_plan = NULL;
  ObOptimizer optimizer(opt_ctx);
  ObCacheObjGuard guard;
  if (OB_ISNULL(session_info) || OB_ISNULL(plan_cache) || OB_ISNULL(outline_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObCacheObjectFactory::alloc(
                  *plan_cache, guard, ObLibCacheNameSpace::NS_CRSR))) {
  } else if (FALSE_IT(phy_plan = static_cast<ObPhysicalPlan*>(guard.get_cache_obj()))) {
    // do nothing
  } else if (OB_ISNULL(phy_plan)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    LOG_ERROR("Failed to alloc physical plan from tc factory", K(ret));
  } else if (OB_FAIL(ObSql::calc_pre_calculable_exprs(outline_stmt->get_calculable_exprs(),
                                                      ctx,
                                                      *outline_stmt,
                                                      *phy_plan))) {
  } else if (OB_FAIL(ObSql::transform_stmt(opt_ctx.get_sql_schema_guard(),
                                           opt_ctx.get_opt_stat_manager(),
                                           &opt_ctx.get_local_server_addr(),
                                           phy_plan,
                                           ctx,
                                           outline_stmt))) {
  } else if (FALSE_IT(opt_ctx.set_root_stmt(outline_stmt))) {
    /*do nothing*/
  } else if (OB_FAIL(ObSql::optimize_stmt(optimizer, *session_info, *outline_stmt, logical_plan))) {
  } else {/*do nothing*/}

  return ret;
}

static bool is_valid_outline_stmt_type(stmt::StmtType type)
{
  return  type == stmt::T_SELECT
      || type == stmt::T_INSERT
      || type == stmt::T_UPDATE
      || type == stmt::T_REPLACE
      || type == stmt::T_DELETE;
}

static int print_outline(ObExecContext &ctx, ObLogPlan *log_plan, ObString &outline)
{
  void *tmp_ptr = NULL;
  char *buf = NULL;
  int ret = OB_SUCCESS;
  if (OB_ISNULL(log_plan)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(NULL == (tmp_ptr = ctx.get_allocator().alloc(OB_MAX_SQL_LENGTH)))) {//the same as __all_outline column outline_content
    ret = OB_ALLOCATE_MEMORY_FAILED;
    LOG_ERROR("fail to alloc memory", K(ret));
  } else if (FALSE_IT(buf = static_cast<char *>(tmp_ptr))) {
  } else {
    PlanText plan_text;
    plan_text.buf_ = buf;
    plan_text.buf_len_ = OB_MAX_SQL_LENGTH;
    if (OB_FAIL(ObSqlPlan::get_plan_outline_info_one_line(plan_text, log_plan))) {
    } else {
      outline.assign_ptr(buf, static_cast<ObString::obstr_size_t>(plan_text.pos_));
    }
  }
  return ret;
}

static int get_outline(ObExecContext &ctx, ObDMLStmt *outline_stmt, ObString &outline)
{
  int ret = OB_SUCCESS;
  ObSQLSessionInfo *session_info = ctx.get_my_session();
  ObPhysicalPlanCtx *pctx = ctx.get_physical_plan_ctx();
  ObLogPlan *log_plan = NULL;

  if (OB_ISNULL(session_info)
      || OB_ISNULL(pctx)
      || OB_ISNULL(outline_stmt)
      || OB_ISNULL(outline_stmt->get_query_ctx())
      || OB_ISNULL(ctx.get_sql_ctx())
      || OB_ISNULL(ctx.get_sql_ctx()->schema_guard_)
      || OB_ISNULL(ctx.get_stmt_factory())
      || OB_ISNULL(ctx.get_stmt_factory()->get_query_ctx())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!is_valid_outline_stmt_type(outline_stmt->get_stmt_type())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(ctx.get_expr_factory())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const auto saved_session_type = session_info->get_stmt_type();
    const auto saved_sql_type = ctx.get_sql_ctx()->stmt_type_;
    session_info->set_stmt_type(outline_stmt->get_stmt_type());
    ctx.get_sql_ctx()->stmt_type_ = outline_stmt->get_stmt_type();
    const ObGlobalHint &global_hint = outline_stmt->get_query_ctx()->get_global_hint();
    ObOptimizerContext optctx(session_info,
                              &ctx,
                              &outline_stmt->get_query_ctx()->sql_schema_guard_,
                              &ObOptStatManager::get_instance(),
                              ctx.get_allocator(),
                              &pctx->get_param_store(),
                              GCTX.self_addr(),
                              global_hint,
                              *ctx.get_expr_factory(),
                              outline_stmt,
                              false,
                              ctx.get_stmt_factory()->get_query_ctx());
    if (OB_FAIL(generate_logical_plan(ctx, optctx, outline_stmt, log_plan))) {
    } else if (OB_FAIL(print_outline(ctx, log_plan, outline))) {
    } else {/*do nothing*/}
    session_info->set_stmt_type(saved_session_type);
    ctx.get_sql_ctx()->stmt_type_ = saved_sql_type;
  }
  return ret;
}

} // namespace

int OutlineCommandExecutor::execute(ObExecContext &ctx, OutlineCommandStmt &stmt)
{
  int ret = OB_SUCCESS;
  ObString ddl_sql;
  const auto *request = stmt.request();
  if (OB_ISNULL(request)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(stmt.get_first_stmt(ddl_sql))) {
  } else {
    command::OutlineExecutionAdapter adapter{ctx, stmt.query_, ddl_sql};
    const auto result = request->execute_outline(adapter);
    using Status = command::OutlineExecutionStatus;
    switch (result.status) {
      case Status::Done:
        break;
      case Status::ServiceError:
        ret = result.code;
        break;
      case Status::ParameterInSource:
        ret = OB_INVALID_OUTLINE;
        LOG_USER_ERROR(OB_INVALID_OUTLINE, "sql text should have no ?");
        break;
      case Status::SignatureMismatch:
        ret = OB_INVALID_OUTLINE;
        LOG_USER_ERROR(OB_INVALID_OUTLINE, "signature derived from on_clause is not same as signature derived from to_clause");
        break;
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
  }
  return ret;
}

namespace command
{
OutlineSourceFact outline_signature(OutlineExecutionAdapter &ctx, rust::Slice<const uint8_t> sql,
    bool format, bool filter_hints) noexcept
{
  int ret = OB_SUCCESS;
  OutlineSourceFact fact{};
  ObString signature;
  if (OB_ISNULL(ctx.execution.get_my_session())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ret = ObSQLUtils::get_outline_key(ctx.execution.get_allocator(), ctx.execution.get_my_session(),
        syntax_text(sql), signature, filter_hints ? FP_PARAMERIZE_AND_FILTER_HINT_MODE : FP_MODE,
        fact.parameter, format);
    if (OB_SUCC(ret)) {
      for (uint8_t byte : sql_bytes(signature)) {
        fact.bytes.push_back(byte);
      }
    }
  }
  fact.code = ret;
  return fact;
}

OutlineSourceFact render_outline_plan(OutlineExecutionAdapter &ctx) noexcept
{
  OutlineSourceFact fact{};
  ObString hint;
  fact.code = ctx.query == nullptr ? OB_ERR_UNEXPECTED : get_outline(ctx.execution, ctx.query, hint);
  if (fact.code == OB_SUCCESS) {
    for (uint8_t byte : sql_bytes(hint)) {
      fact.bytes.push_back(byte);
    }
  }
  return fact;
}

int32_t release_outline_schema(OutlineExecutionAdapter &ctx, bool retained) noexcept
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(GET_SQL_EXECUTOR_CTX(ctx.execution))) {
    ret = OB_NOT_INIT;
  } else if (retained) {
    ret = ctx.execution.get_sql_ctx()->schema_guard_->reset();
  }
  return ret;
}

static int apply_outline_content(ObOutlineInfo &info, OutlineTargetInput target, OutlineContentInput content)
{
  int ret = OB_SUCCESS;
  info.set_format_outline(target.format);
  OZ(info.set_name(syntax_text(target.name)));
  OZ(info.set_outline_target(syntax_text(content.target)));
  OZ(info.set_signature(syntax_text(content.signature)));
  OZ(info.set_outline_content(syntax_text(content.hint)));
  if (target.format) {
    OZ(info.set_format_sql_text(syntax_text(content.sql)));
    OZ(info.set_format_sql_id(syntax_text(content.sql_id)));
  } else {
    OZ(info.set_sql_text(syntax_text(content.sql)));
    OZ(info.set_sql_id(syntax_text(content.sql_id)));
  }
  return ret;
}

int32_t write_outline_create(OutlineExecutionAdapter &ctx, OutlineTargetInput target, bool replace,
    OutlineContentInput content) noexcept
{
  int ret = OB_SUCCESS;
  ObCreateOutlineArg request;
  request.ddl_stmt_str_ = ctx.ddl_sql;
  request.or_replace_ = replace;
  request.db_name_ = syntax_text(target.database);
  auto &info = request.outline_info_;
  const auto *session = ctx.execution.get_my_session();
  if (OB_ISNULL(session)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    info.set_owner_id(session->get_user_id());
    OZ(info.set_owner(session->get_user_name()));
    OZ(info.set_version(ObString(build_version())));
    OZ(apply_outline_content(info, target, content));
    OZ(share::local_ddl_serial_call([&] { return ctx.execution.root_command_service().create_outline(request); }));
  }
  return ret;
}

int32_t write_outline_alter(OutlineExecutionAdapter &ctx, OutlineTargetInput target,
    OutlineContentInput content) noexcept
{
  int ret = OB_SUCCESS;
  ObAlterOutlineArg request;
  request.ddl_stmt_str_ = ctx.ddl_sql;
  request.db_name_ = syntax_text(target.database);
  auto &info = request.alter_outline_info_;
  OZ(apply_outline_content(info, target, content));
  OZ(info.get_alter_option_bitset().add_member(ObAlterOutlineArg::ADD_OUTLINE_CONTENT));
  OZ(share::local_ddl_serial_call([&] { return ctx.execution.root_command_service().alter_outline(request); }));
  return ret;
}

int32_t write_outline_drop(OutlineExecutionAdapter &ctx, OutlineTargetInput target) noexcept
{
  ObDropOutlineArg request;
  request.ddl_stmt_str_ = ctx.ddl_sql;
  request.db_name_ = syntax_text(target.database);
  request.outline_name_ = syntax_text(target.name);
  request.is_format_ = target.format;
  return share::local_ddl_serial_call([&] { return ctx.execution.root_command_service().drop_outline(request); });
}
} // namespace command
} // namespace oceanbase::sql
