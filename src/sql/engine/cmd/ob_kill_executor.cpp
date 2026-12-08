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
#include <optional>
#include "sql/resolver/cmd/ob_kill_stmt.h"
#include "sql/engine/cmd/ob_kill_executor.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "sql/code_generator/ob_column_index_provider.h"
#include "sql/engine/ob_exec_context.h"
#include "sql/engine/ob_physical_plan.h"
#include "sql/session/ob_sql_session_mgr.h"

namespace oceanbase
{
using namespace common;
namespace sql
{
namespace command
{
struct SessionKillAdapter
{
  ObExecContext &ctx;
  ObRawExpr *target_expression;
  ObSQLSessionMgr &manager;
  std::optional<ObSessionGetterGuard> guard;
  ObSQLSessionInfo *target = nullptr;
  uint32_t session_id = 0;

  int evaluate_id();
};

KillSessionId evaluate_session_kill_id(SessionKillAdapter &ctx) noexcept
{
  const int ret = ctx.evaluate_id();
  return {ret, ctx.session_id};
}

KillSessionActor read_session_kill_actor(SessionKillAdapter &ctx) noexcept
{
  int ret = OB_SUCCESS;
  KillSessionActor fact{};
  auto *session = ctx.ctx.get_my_session();
  auto *sql_context = ctx.ctx.get_sql_ctx();
  share::schema::ObSessionPrivInfo actor;
  share::schema::ObStmtNeedPrivs required(ctx.ctx.get_allocator());
  share::schema::ObNeedPriv privilege;
  privilege.priv_level_ = share::schema::OB_PRIV_USER_LEVEL;
  privilege.priv_set_ = OB_PRIV_SUPER;
  if (OB_ISNULL(session) || OB_ISNULL(sql_context) || OB_ISNULL(sql_context->schema_guard_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    auto &schema = *sql_context->schema_guard_;
    OZ(schema.get_session_priv_info(session->get_priv_user_id(), ObString(), actor));
    OZ(required.need_privs_.init(1));
    OZ(required.need_privs_.push_back(privilege));
    if (OB_SUCC(ret)) {
      const int status = schema.check_priv(actor, session->get_enable_role_array(), required);
      if (OB_SUCCESS == status || OB_ERR_NO_PRIVILEGE == status) {
        fact.super_privilege = OB_SUCCESS == status;
        fact.login_user = session->get_user_id();
        fact.identified = fact.login_user != OB_INVALID_ID;
      } else {
        ret = status;
      }
    }
  }
  fact.code = ret;
  return fact;
}

KillSessionTarget pin_session_kill_target(SessionKillAdapter &ctx, uint32_t id) noexcept
{
  int ret = OB_SUCCESS;
  KillSessionTarget fact{};
  ctx.guard.emplace(ctx.manager, id);
  if (OB_FAIL(ctx.guard->get_session(ctx.target))) {
  } else if (OB_ISNULL(ctx.target)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    fact.owner = ctx.target->get_user_id();
    fact.identified = fact.owner != OB_INVALID_ID;
    fact.internal = ctx.target->is_real_inner_session();
  }
  fact.code = ret == OB_ENTRY_NOT_EXIST ? OB_UNKNOWN_CONNECTION : ret;
  return fact;
}

int32_t terminate_bound_session(SessionKillAdapter &ctx, SessionTerminationMode mode) noexcept
{
  const int result = mode == SessionTerminationMode::Query
      ? ctx.manager.kill_query(*ctx.target)
      : ctx.manager.kill_session(*ctx.target);
  return result == OB_ENTRY_NOT_EXIST ? OB_UNKNOWN_CONNECTION : result;
}

int SessionKillAdapter::evaluate_id()
{
  int ret = OB_SUCCESS;
  ObSQLSessionInfo *my_session = ctx.get_my_session();
  ObPhysicalPlanCtx *plan_ctx = ctx.get_physical_plan_ctx();
  if (OB_ISNULL(my_session) || OB_ISNULL(plan_ctx) || OB_ISNULL(ctx.get_sql_ctx())
      || OB_ISNULL(ctx.get_sql_ctx()->schema_guard_)) {
    return OB_ERR_UNEXPECTED;
  }
  HEAP_VAR(ObPhysicalPlan, phy_plan) {
    ObPhysicalPlanCtx phy_plan_ctx(ctx.get_allocator());
    ObExecContext *exec_ctx = NULL;//because ObExecContext is bigger than 10K, can't use it as local variable
    ObExprCtx expr_ctx;
    ObNewRow tmp_row;
    RowDesc row_desc;
    ObObj value_obj;
    ObRawExpr *value_expr = NULL;
    void *tmp_ptr = NULL;
    {
      ObArenaAllocator allocator(common::ObModIds::OB_SQL_EXPR_CALC,
                                 OB_MALLOC_NORMAL_BLOCK_SIZE);
      ObSqlExpression sql_expr(allocator, 0);
      const int64_t cur_time = plan_ctx->has_cur_time() ?
          plan_ctx->get_cur_time().get_timestamp() : ObTimeUtility::current_time();
      phy_plan_ctx.set_cur_time(cur_time, *my_session);

      if (OB_UNLIKELY(NULL == (tmp_ptr = allocator.alloc(sizeof(ObExecContext))))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
        LOG_ERROR("fail to alloc ObExecContext", K(ret));
      } else {
        exec_ctx = new (tmp_ptr) ObExecContext(allocator);
        phy_plan_ctx.set_phy_plan(&phy_plan);
        expr_ctx.phy_plan_ctx_ = &phy_plan_ctx;
        expr_ctx.my_session_ = my_session;
        expr_ctx.exec_ctx_ = exec_ctx;
        expr_ctx.calc_buf_ = &allocator;
        ObTempExpr *temp_expr = NULL;
        if (OB_ISNULL(value_expr = target_expression)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(ObStaticEngineExprCG::gen_expr_with_row_desc(value_expr,
             row_desc, ctx.get_allocator(), ctx.get_my_session(),
             ctx.get_sql_ctx()->schema_guard_, temp_expr))) {
        } else if (OB_ISNULL(temp_expr)) {
          ret = OB_INVALID_ARGUMENT;
        } else if (OB_FAIL(temp_expr->eval(ctx, tmp_row, value_obj))) {
        } else {
          const ObObj *res_obj = NULL;
          EXPR_DEFINE_CAST_CTX(expr_ctx, CM_WARN_ON_FAIL);
          EXPR_CAST_OBJ_V2(ObIntType, value_obj, res_obj);
          ret = OB_ERR_TRUNCATED_WRONG_VALUE_FOR_FIELD == ret ? OB_SUCCESS : ret;
          if (OB_FAIL(ret)) {
          } else if (OB_ISNULL(res_obj)) {
            ret = OB_ERR_UNEXPECTED;
          } else {
            session_id = static_cast<uint32_t>(res_obj->get_int());
          }
        }
      }
    }
  } else {
    ret = phy_planret;
  }
  return ret;
}
} // namespace command

int ObKillExecutor::execute(ObExecContext &ctx, ObKillStmt &stmt)
{
  int ret = OB_SUCCESS;
  uint32_t id = 0;
  auto *manager = ctx.get_session_mgr();
  const auto *request = stmt.request();
  if (OB_ISNULL(manager)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(request)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    command::SessionKillAdapter adapter{ctx, stmt.target(), *manager};
    const auto result = request->execute_session_kill(adapter);
    ret = result.denied ? OB_ERR_KILL_DENIED : result.code;
    id = adapter.session_id;
  }
  if (OB_UNKNOWN_CONNECTION == ret) {
    LOG_USER_ERROR(OB_UNKNOWN_CONNECTION, static_cast<uint64_t>(id));
  } else if (OB_ERR_KILL_DENIED == ret) {
    LOG_USER_ERROR(OB_ERR_KILL_DENIED, static_cast<uint64_t>(id));
  }
  return ret;
}
} // namespace sql
} // namespace oceanbase
