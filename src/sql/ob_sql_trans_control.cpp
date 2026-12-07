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

#define USING_LOG_PREFIX SQL_EXE

#include "rust/config.h"
#include "ob_sql_trans_control.h"
#include "data_plane/transaction/ob_lock_wait_stat.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "data_plane/lob/ob_lob_access_context.h"
#include "common/storage/ob_sequence.h"
#include "share/ob_server_struct.h"
#include "sql/monitor/show_trace/ob_show_trace.h"

#ifdef CHECK_SESSION
#error "redefine macro CHECK_SESSION"
#else
#define CHECK_SESSION(session) \
  if (OB_SUCC(ret) && session->is_zombie()) {                   \
    ret = OB_ERR_SESSION_INTERRUPTED;                           \
    LOG_WARN("session has been killed", KR(ret), KPC(session)); \
  }
#endif

namespace oceanbase
{
using namespace common;
using namespace transaction;
using namespace share;
using namespace share::schema;
namespace sql
{
static inline int build_tx_param_(ObSQLSessionInfo *session, ObTxParam &p, const bool *readonly = nullptr)
{
  int ret = OB_SUCCESS;
  int64_t tx_timeout_us = 0;
  session->get_tx_timeout(tx_timeout_us);

  p.timeout_us_ = tx_timeout_us;
  p.lock_timeout_us_ = session->get_trx_lock_timeout();
  bool ro = OB_NOT_NULL(readonly) ? *readonly : session->get_tx_read_only();
  p.access_mode_ = ro ? ObTxAccessMode::RD_ONLY : ObTxAccessMode::RW;
  p.isolation_ = session->get_tx_isolation();

  return ret;
}

int ObSqlTransControl::build_tx_param(ObSQLSessionInfo *session,
                                      ObTxParam &tx_param,
                                      const bool *readonly)
{
  return build_tx_param_(session, tx_param, readonly);
}

int ObSqlTransControl::explicit_start_trans(ObExecContext &ctx, const bool read_only, const ObString hint)
{
  int ret = OB_SUCCESS;
  ObPhysicalPlanCtx *plan_ctx = GET_PHY_PLAN_CTX(ctx);
  if (OB_ISNULL(plan_ctx)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = explicit_start_trans(ctx.get_my_session(),
                               plan_ctx->get_trans_param(),
                               ctx.get_need_disconnect_for_update(),
                               read_only,
                               hint);
  }
  return ret;
}

int ObSqlTransControl::explicit_start_trans(ObSQLSessionInfo *session,
                                            transaction::ObTxParam &tx_param,
                                            bool &need_disconnect,
                                            const bool read_only,
                                            const ObString hint)
{
  int ret = OB_SUCCESS;
  ObTransID tx_id;
  CK (OB_NOT_NULL(session));
  CHECK_SESSION(session);
  if (OB_SUCC(ret) && session->is_in_transaction()) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("nested start transaction not allowed", KR(ret), KP(session));
  }
  OZ (build_tx_param_(session, tx_param, &read_only));
  if (OB_SUCC(ret)) {
    ObSQLSessionInfo::LockGuard guard(session->get_thread_data_lock());
    CHECK_SESSION(session);
    if (OB_SUCC(ret)) {
      if (session->local_transaction()) {
        ret = OB_STATE_NOT_MATCH;
      } else {
        ret = data_plane::begin_local_transaction(tx_param, true, get_stmt_expire_ts(nullptr, *session),
            session->get_server_sid(), session->local_transaction());
      }
    }
  }
  OX (tx_id = session->get_tx_id());
  OX (set_audit_tx_id_(session));
  OX (session->get_raw_audit_record().seq_num_ = ObSequence::get_max_seq_no());
  NG_TRACE_EXT(start_trans, OB_ID(ret), ret,
               OB_ID(trans_id), tx_id.get_id(),
               OB_ID(timeout), tx_param.timeout_us_,
               OB_ID(start_time), session ? session->get_query_start_time() : 0);

  if (hint.length()) {
    LOG_INFO("explicit start trans with hint", "trans_id", tx_id,
             K(ret), K(hint), K(read_only), "session_id", (session ? session->get_server_sid() : 0));
  }
#ifndef NDEBUG
  LOG_INFO("start_trans", K(ret), K(tx_id), KPC(session), K(read_only));
#endif
  return ret;
}

static data_plane::ILocalWritableTransaction *local_parent_transaction(ObExecContext &ctx)
{
  if (!ObSQLUtils::is_nested_sql(&ctx)) {
    return nullptr;
  }
  for (auto *parent = ctx.get_parent_ctx(); parent != nullptr
       && parent->get_my_session() == ctx.get_my_session(); parent = parent->get_parent_ctx()) {
    if (auto *tx = DAS_CTX(*parent).get_local_transaction(); tx != nullptr) {
      return tx;
    }
  }
  return nullptr;
}

static bool is_optimizer_read(ObExecContext &ctx)
{
  const auto *session = ctx.get_my_session();
  return session != nullptr && session->is_optimizer_read_child(ctx.get_parent_ctx());
}

bool ObSqlTransControl::owns_implicit_end(ObExecContext &exec_ctx)
{
  return !is_optimizer_read(exec_ctx) && local_parent_transaction(exec_ctx) == nullptr;
}

int ObSqlTransControl::implicit_end_trans(ObExecContext &exec_ctx,
                                          const bool is_rollback,
                                          ObEndTransAsyncCallback *callback,
                                          bool reset_trans_variable)
{
  if (!owns_implicit_end(exec_ctx)) {
    return OB_SUCCESS;
  }
  return end_trans(exec_ctx.get_my_session(),
                   exec_ctx.get_need_disconnect_for_update(),
                   exec_ctx.get_trans_state(),
                   is_rollback,
                   false,
                   callback,
                   reset_trans_variable);
}

int ObSqlTransControl::implicit_end_trans_if_active(
    ObSQLSessionInfo &session_info, ObExecContext &ctx, bool is_rollback, bool can_async)
{
  int ret = OB_SUCCESS;
  bool is_async = false;
  if (session_info.is_in_transaction()) {
    is_async = !is_rollback && ctx.is_end_trans_async() && can_async;
    if (!is_async) {
      if (OB_FAIL(ObSqlTransControl::implicit_end_trans(ctx, is_rollback))) {
      }
    } else {
      ObEndTransAsyncCallback &callback = session_info.get_end_trans_cb();
      if (OB_FAIL(ObSqlTransControl::implicit_end_trans(ctx, is_rollback, &callback))) {
      }
      ctx.get_trans_state().set_end_trans_executed(OB_SUCCESS == ret);
    }
  } else {
    ObSqlTransControl::reset_session_tx_state(&session_info, true);
    ctx.set_need_disconnect(false);
  }
  return ret;
}

int ObSqlTransControl::explicit_end_trans(ObExecContext &exec_ctx, const bool is_rollback, const ObString hint)
{
  ObSQLSessionInfo *session = exec_ctx.get_my_session();
  ObEndTransAsyncCallback *callback = nullptr;
  if (exec_ctx.is_end_trans_async() && OB_NOT_NULL(session)) {
    callback = &session->get_end_trans_cb();
  }
  return end_trans(session,
                   exec_ctx.get_need_disconnect_for_update(),
                   exec_ctx.get_trans_state(),
                   is_rollback,
                   true,
                   callback,
                   true,
                   hint);
}

int ObSqlTransControl::end_trans(ObSQLSessionInfo *session,
                                 bool &need_disconnect,
                                 TransState &trans_state,
                                 const bool is_rollback,
                                 const bool is_explicit,
                                 ObEndTransAsyncCallback *callback,
                                 bool reset_trans_variable,
                                 const ObString hint)
{
  int ret = OB_SUCCESS;
  bool sync = false;
  int64_t tx_id = 0;
#ifndef NDEBUG
  LOG_INFO("end_trans", K(session->is_in_transaction()),
                        K(session->has_explicit_start_trans()),
                        "tx_id", session->get_tx_id(),
                        K(is_explicit),
                        KP(callback));
#endif
  ObTraceSpanGuard end_trans_span(session, TRACE_END_TRANSACTION);

  if (OB_ISNULL(session)) {
    ret = OB_INVALID_ARGUMENT;
    LOG_ERROR("invalid argument", K(ret), KPC(session));
  } else {
    if (OB_NOT_NULL(callback)) {
      callback->set_is_need_rollback(is_rollback);
      callback->set_end_trans_type(is_explicit ?
                                   ObExclusiveEndTransCallback::END_TRANS_TYPE_EXPLICIT :
                                   ObExclusiveEndTransCallback::END_TRANS_TYPE_IMPLICIT);
    }
    tx_id = session->get_tx_id().get_id();
  }

  if (OB_FAIL(ret)) {
  } else if (!session->is_in_transaction()) {
    if (!is_rollback && OB_NOT_NULL(callback)) {
      if (OB_FAIL(inc_session_ref(session))) {
      } else {
        callback->handout();
        callback->callback(OB_SUCCESS);
      }
    } else {
      reset_session_tx_state(session, reset_trans_variable);
      need_disconnect = false;
    }
  } else {
    // add tx id to AuditRecord
    set_audit_tx_id_(session);
    int64_t expire_ts = get_stmt_expire_ts(NULL, *session);
    bool rollback_rejected = false;
    if (OB_FAIL(do_end_trans_(session,
                              is_rollback,
                              is_explicit,
                              expire_ts,
                              callback,
                              &rollback_rejected))) {
    }
    if (rollback_rejected || (is_rollback && ret == OB_TIMEOUT && !session->has_local_transaction())) {
      // The rollback owns its transaction after the SQL wait expires.
      need_disconnect = false;
    } else {
      ObSQLUtils::check_if_need_disconnect_after_end_trans(ret,
                                                           is_rollback,
                                                           is_explicit,
                                                           need_disconnect);
    }
    if (!rollback_rejected && (is_rollback || OB_FAIL(ret) || !callback)) {
      reset_session_tx_state(session, reset_trans_variable);
    }
  }
  if (callback && !is_rollback) {
    trans_state.set_end_trans_executed(OB_SUCC(ret));
  }

  OX (session->get_raw_audit_record().seq_num_ = ObSequence::get_max_seq_no());
  if (is_explicit && hint.length()) {
    LOG_INFO("explicit end trans with hint",
             "trans_id", tx_id, "action", (is_rollback ? "ROLLBACK" : "COMMIT"),
             K(ret), K(hint), "session_id", session->get_server_sid());
  }
  return ret;
}

int ObSqlTransControl::end_trans_before_cmd_execute(ObSQLSessionInfo &session,
                                                    bool &need_disconnect,
                                                    TransState &trans_state,
                                                    const int cmd_type)
{
  int ret = OB_SUCCESS;
  // implicit end transaction and start transaction will not clear next scope transaction settings by:
  // a. set by `set transaction read only`
  // b. set by `set transaction isolation level XXX`
  bool keep_trans_variable = (cmd_type == stmt::T_START_TRANS);
  if (OB_FAIL(ObSqlTransControl::end_trans(&session,
                                            need_disconnect,
                                            trans_state,
                                            false,   // is_rollback
                                            false,   // is_explicit
                                            nullptr, // callback
                                            !keep_trans_variable))) {
  } else if (session.need_recheck_txn_readonly() && session.get_tx_read_only()) {
    ret = OB_ERR_CANT_EXECUTE_IN_READ_ONLY_TRANSACTION;
  }
  return ret;
}

// Serialize a session kill with COMMIT and with release of the engine lease.
static int finish_local_transaction(ObBasicSessionInfo &session, const bool rollback)
{
  ObBasicSessionInfo::LockGuard guard(session.get_thread_data_lock());
  auto &tx = session.local_transaction();
  if (!tx) {
    return OB_SUCCESS;
  }
  const int ret = tx->finish(rollback);
  if (ret == OB_SUCCESS) {
    tx.reset();
  }
  return ret;
}

static data_plane::LocalCommitResult submit_local_commit(
    ObSQLSessionInfo &session, ObEndTransAsyncCallback &callback)
{
  ObBasicSessionInfo::LockGuard guard(session.get_thread_data_lock());
  auto &tx = session.local_transaction();
  auto *writer = tx ? tx->writable() : nullptr;
  if (writer == nullptr) {
    return {OB_SUCCESS, false};
  }
  auto result = writer->submit_row_commit([&callback](int result) { callback.callback(result); });
  if (result.accepted) {
    tx.reset();
  }
  return result;
}

// Keep the handle after an interrupt so a subsequent COMMIT sees the abort.
static int abort_local_transaction(ObBasicSessionInfo &session)
{
  ObBasicSessionInfo::LockGuard guard(session.get_thread_data_lock());
  const auto &tx = session.local_transaction();
  return tx ? tx->abort() : OB_SUCCESS;
}

int ObSqlTransControl::kill_idle_timeout_tx(ObSQLSessionInfo *session)
{
  return abort_local_transaction(*session);
}

int ObSqlTransControl::kill_deadlock_tx(ObSQLSessionInfo *session)
{
  return abort_local_transaction(*session);
}

int ObSqlTransControl::kill_tx_on_session_killed(ObSQLSessionInfo *session)
{
  return abort_local_transaction(*session);
}

int ObSqlTransControl::kill_tx_on_session_disconnect(ObSQLSessionInfo *session)
{
  return abort_local_transaction(*session);
}

int ObSqlTransControl::rollback_trans(ObSQLSessionInfo *session,
                                      bool &need_disconnect)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(session)) {
    ret = OB_INVALID_ARGUMENT;
    LOG_ERROR("", K(ret), K(session));
  } else if (session->is_in_transaction()) {
    need_disconnect = false;
    if (OB_FAIL(do_end_trans_(session, true, false, INT64_MAX, NULL))) {
      LOG_ERROR("fail rollback trans", K(ret),
                "tx_id", session->get_tx_id());
      ObSQLUtils::check_if_need_disconnect_after_end_trans(
          ret, true, false, need_disconnect);
    }
    reset_session_tx_state(session);
  } else {
    reset_session_tx_state(session);
  }
  return ret;
}

ERRSIM_POINT_DEF(SQL_DO_END_TX_FAIL)
int ObSqlTransControl::do_end_trans_(ObSQLSessionInfo *session,
                                     const bool is_rollback,
                                     const bool is_explicit,
                                     const int64_t expire_ts,
                                     ObEndTransAsyncCallback *callback,
                                     bool *rollback_rejected)
{
  int ret = OB_SUCCESS;
  const ObTransID tx_id = session->get_tx_id();
  if (OB_FAIL(SQL_DO_END_TX_FAIL)) {
  } else if (is_rollback && is_explicit) {
    std::unique_ptr<data_plane::ILocalTransaction> tx;
    {
      ObBasicSessionInfo::LockGuard guard(session->get_thread_data_lock());
      tx = std::move(session->local_transaction());
    }
    const auto outcome = data_plane::rollback_local_transaction(tx, expire_ts);
    ret = outcome.status;
    if (!outcome.accepted) {
      ObBasicSessionInfo::LockGuard guard(session->get_thread_data_lock());
      session->local_transaction() = std::move(tx);
      if (rollback_rejected != nullptr) {
        *rollback_rejected = true;
      }
    }
  } else if (is_rollback || callback == nullptr) {
    ret = finish_local_transaction(*session, is_rollback);
  } else if (OB_FAIL(inc_session_ref(session))) {
  } else {
    callback->handout();
    const auto submitted = submit_local_commit(*session, *callback);
    ret = submitted.status;
    if (!submitted.accepted) {
      if (OB_SUCC(ret)) {
        ret = finish_local_transaction(*session, false);
      }
      if (OB_SUCC(ret)) {
        callback->callback(OB_SUCCESS);
      } else {
        callback->handin();
        session->get_session_manager()->revert_session(session);
      }
    }
  }

  bool print_log = OB_FAIL(ret);
#ifndef NDEBUG
 print_log = true;
#endif
 if (print_log) {
   LOG_INFO("do_end_trans", K(ret),
            K(tx_id),
            K(is_rollback),
            K(expire_ts),
            K(is_explicit),
            KP(callback));
 }
 return ret;
}

int ObSqlTransControl::decide_trans_read_interface_specs(
    const ObConsistencyLevel &sql_consistency_level,
    ObTxConsistencyType &trans_consistency_type)
{
  int ret = OB_SUCCESS;
  if (sql_consistency_level == STRONG) {
    trans_consistency_type = ObTxConsistencyType::CURRENT_READ;
  } else if (sql_consistency_level == WEAK || sql_consistency_level == FROZEN){
    trans_consistency_type = ObTxConsistencyType::BOUNDED_STALENESS_READ;
  } else {
    ret = OB_INVALID_ARGUMENT;
    SQL_LOG(ERROR, "invalid consistency_level", K(sql_consistency_level));
  }
  return ret;
}

// The caller holds the session data lock while admitting the transaction.
static int begin_implicit_local_transaction(ObSQLSessionInfo &session, const int64_t deadline)
{
  int ret = OB_SUCCESS;
  ObTxParam param;
  if (session.local_transaction()) {
    ret = OB_STATE_NOT_MATCH;
  } else if (OB_FAIL(build_tx_param_(&session, param))) {
  } else if (OB_FAIL(data_plane::begin_local_transaction(param, false, deadline,
                        session.get_server_sid(), session.local_transaction()))) {
  }
  return ret;
}

static bool uses_held_ddl_snapshot(const ObSQLSessionInfo &session, const ObPhysicalPlan &plan)
{
  return session.is_inner() && session.get_ddl_info().is_ddl()
      && plan.get_stmt_type() == stmt::T_INSERT
      && plan.get_ddl_task_id() > 0 && plan.get_ddl_execution_id() > 0
      && plan.get_ddl_table_id() > 0;
}

int ObSqlTransControl::start_stmt(ObExecContext &exec_ctx)
{
  int ret = OB_SUCCESS;
  data_plane::begin_lock_wait_request();
  ObSQLSessionInfo *session = GET_MY_SESSION(exec_ctx);
  ObPhysicalPlanCtx *plan_ctx = GET_PHY_PLAN_CTX(exec_ctx);
  const auto *plan = plan_ctx == nullptr ? nullptr : plan_ctx->get_phy_plan();
  ObDASCtx &das_ctx = DAS_CTX(exec_ctx);
  CK (OB_NOT_NULL(session), OB_NOT_NULL(plan_ctx), OB_NOT_NULL(plan));
  OX (session->set_task_cleanup_incomplete(false));
  if (OB_SUCC(ret) && das_ctx.has_local_statement()) {
    ret = OB_STATE_NOT_MATCH;
  }
  if (OB_SUCC(ret)) {
    using Role = LocalStatement::Role;
    using SessionScope = LocalStatement::SessionScope;
    ObSQLSessionInfo::LockGuard guard(session->get_thread_data_lock());
    auto &local = session->local_transaction();
    const auto stmt_type = plan->get_stmt_type();
    const bool is_dml = stmt_type == stmt::T_INSERT || stmt_type == stmt::T_REPLACE
        || stmt_type == stmt::T_UPDATE || stmt_type == stmt::T_DELETE
        || (stmt_type == stmt::T_SELECT && plan->has_for_update());
    const bool select_with_udf_writes = stmt_type == stmt::T_SELECT
        && !plan->has_for_update() && !plan->is_plain_select();
    const int64_t deadline = get_stmt_expire_ts(plan_ctx, *session);
    if (is_optimizer_read(exec_ctx)) {
      if (!plan->is_plain_select() || is_dml) {
        return OB_NOT_SUPPORTED;
      }
      ret = data_plane::open_local_read(local.get(), deadline, das_ctx.get_snapshot(),
                                        data_plane::LocalReadScope::CURRENT_STATEMENT);
      if (OB_SUCC(ret)) {
        das_ctx.admit_local_statement({Role::OPTIMIZER_READ}, nullptr);
      }
      return ret;
    }
    if (uses_held_ddl_snapshot(*session, *plan)) {
      ObTxReadSnapshot held;
      if (local) {
        ret = OB_STATE_NOT_MATCH;
      } else if (OB_FAIL(data_plane::open_held_local_snapshot(
          session->get_ddl_info().get_snapshot_hold_id(plan->get_ddl_task_id()), deadline, held))) {
      } else if (OB_FAIL(session->set_start_stmt())) {
      } else {
        // PX serializes the version. Each worker opens its own Rust read view.
        das_ctx.get_snapshot().init_weak_read(held.version());
        das_ctx.admit_local_statement({Role::HELD_DDL_READ, SessionScope::OWNED}, nullptr);
        session->set_reserved_snapshot_version(held.version());
        session->get_raw_audit_record().seq_num_ = ObSequence::get_max_seq_no();
      }
      return ret;
    }
    if (auto *parent = local_parent_transaction(exec_ctx); parent != nullptr && local && parent == local->writable()) {
      const bool supported = is_dml
          ? !plan->has_link_sfd()
          : (plan->is_plain_select() || select_with_udf_writes) && plan->is_local_plan();
      auto &snapshot = das_ctx.get_snapshot();
      const bool start_session_statement = !session->has_start_stmt();
      data_plane::ILocalStatementWriter *writer = nullptr;
      if (!supported) {
        ret = OB_NOT_SUPPORTED;
      } else if (OB_FAIL(parent->begin_write_statement(snapshot, writer, session->get_trx_lock_timeout(),
          data_plane::LocalWriteStatementScope::NESTED))) {
      } else if (start_session_statement && OB_FAIL(session->set_start_stmt())) {
        (void)parent->finish_write_statement(true, false, data_plane::LocalWriteStatementScope::NESTED);
        snapshot.reset();
      } else {
        das_ctx.admit_local_statement(
            {Role::NESTED_TRANSACTION,
             start_session_statement ? SessionScope::OWNED : SessionScope::BORROWED, parent},
            is_dml ? writer : nullptr);
      }
      return ret;
    }
    if (local && OB_FAIL(local->update_idle_isolation(session->get_tx_isolation()))) {
      return ret;
    }
    // A PL expression can own session bookkeeping while its SQL executes in a separate Rust statement.
    const bool inside_pl = session->get_pl_context() != nullptr;
    const bool borrow_session_statement = inside_pl && session->has_start_stmt();
    if (is_dml || select_with_udf_writes) {
      const bool implicit = !local;
      auto &snapshot = das_ctx.get_snapshot();
      const bool supported = select_with_udf_writes ? plan->is_local_plan()
          : !plan->has_link_sfd() && (!ObSQLUtils::is_nested_sql(&exec_ctx) || inside_pl);
      if (!supported) {
        return OB_NOT_SUPPORTED;
      }
      if (implicit) {
        ret = begin_implicit_local_transaction(*session, deadline);
      }
      auto *writable = local ? local->writable() : nullptr;
      data_plane::ILocalStatementWriter *writer = nullptr;
      if (OB_FAIL(ret)) {
      } else if (writable == nullptr) {
        ret = OB_ERR_CANT_EXECUTE_IN_READ_ONLY_TRANSACTION;
      } else if (OB_FAIL(writable->begin_write_statement(snapshot, writer, session->get_trx_lock_timeout()))) {
      } else if (!borrow_session_statement && OB_FAIL(session->set_start_stmt())) {
        (void)writable->finish_write_statement(true);
        snapshot.reset();
      } else {
        das_ctx.admit_local_statement(
            {Role::TRANSACTION,
             borrow_session_statement ? SessionScope::BORROWED : SessionScope::OWNED,
             writable, implicit && !session->get_local_autocommit()},
            select_with_udf_writes ? nullptr : writer);
        session->set_reserved_snapshot_version(snapshot.version());
        session->get_raw_audit_record().seq_num_ = ObSequence::get_max_seq_no();
      }
      if (OB_FAIL(ret) && implicit) {
        local.reset();
      }
      return ret;
    }
    const auto consistency = plan_ctx->get_consistency_level();
    const bool strong_read = plan->is_contain_inner_table() || consistency == ObConsistencyLevel::STRONG;
    const bool bounded_read = !strong_read && (consistency == ObConsistencyLevel::FROZEN
        || consistency == ObConsistencyLevel::WEAK);
    const bool local_plan = plan->is_local_plan() || (plan->is_distributed_plan() && plan->is_use_px());
    const bool supported = plan->is_plain_select() && local_plan
        && (!ObSQLUtils::is_nested_sql(&exec_ctx) || inside_pl || (local && !session->has_start_stmt()))
        && (strong_read || bounded_read);
    // Read committed needs only the statement snapshot. A repeatable read
    // keeps its first view in the transaction for subsequent statements.
    const bool start_for_read = supported && !local && !session->get_local_autocommit()
        && session->get_tx_isolation() != transaction::ObTxIsolationLevel::RC;
    if (!supported) {
      return OB_NOT_SUPPORTED;
    }
    if (start_for_read) {
      ret = begin_implicit_local_transaction(*session, deadline);
    }
    auto &snapshot = das_ctx.get_snapshot();
    if (OB_SUCC(ret)) {
      ret = bounded_read
          ? data_plane::open_bounded_local_read(deadline, session->get_ob_max_read_stale_time(), snapshot)
          : data_plane::open_local_read(local.get(), deadline, snapshot);
    }
    // A statement-local locator is consumed with this execution context.
    // Detached cursors and packed or distributed results may outlive it.
    if (OB_SUCC(ret) && snapshot.has_write_state() && snapshot.local_read_view() != nullptr
        && plan->is_local_plan() && !plan->is_packed()
        && !inside_pl && !session->is_inner() && !plan->contain_pl_udf_or_trigger()
        && exec_ctx.get_sql_ctx() != nullptr && !exec_ctx.get_sql_ctx()->is_cursor_) {
      common::ObILobAccessContext *context = nullptr;
      if (OB_FAIL(exec_ctx.get_lob_access_ctx(context))) {
      } else {
        data_plane::bind_lob_read_snapshot(*context, snapshot);
      }
    }
    if (OB_SUCC(ret) && snapshot.local_read_view() != nullptr) {
      if (borrow_session_statement || OB_SUCC(ret = session->set_start_stmt())) {
        das_ctx.admit_local_statement(
            {Role::READ, borrow_session_statement ? SessionScope::BORROWED : SessionScope::OWNED}, nullptr);
        session->set_reserved_snapshot_version(snapshot.version());
        session->get_raw_audit_record().seq_num_ = ObSequence::get_max_seq_no();
        return OB_SUCCESS;
      }
      snapshot.reset();
    }
    if (OB_SUCC(ret)) {
      ret = OB_STATE_NOT_MATCH;
    }
    if (start_for_read) {
      local.reset();
    }
  }
  return ret;
}

int ObSqlTransControl::set_fk_check_snapshot(ObExecContext &exec_ctx)
{
  return DAS_CTX(exec_ctx).get_snapshot().is_valid() ? OB_SUCCESS : OB_ERR_UNEXPECTED;
}

int ObSqlTransControl::get_read_snapshot(ObExecContext &exec_ctx,
                                        transaction::ObTxReadSnapshot &snapshot)
{
  auto *writer = DAS_CTX(exec_ctx).get_local_write();
  return writer == nullptr ? OB_ERR_UNEXPECTED : writer->refresh_statement_read(snapshot);
}

int ObSqlTransControl::create_savepoint(ObExecContext &exec_ctx,
                                        const ObString &sp_name,
                                        const bool user_create, const bool replace)
{
  int ret = OB_SUCCESS;
  ObSQLSessionInfo *session = GET_MY_SESSION(exec_ctx);
  CK (OB_NOT_NULL(session));
  CHECK_SESSION (session);
  if (OB_SUCC(ret)) {
    ObSQLSessionInfo::LockGuard guard(session->get_thread_data_lock());
    const auto &tx = session->local_transaction();
    const bool started = !tx;
    if (started) {
      ret = begin_implicit_local_transaction(*session, get_stmt_expire_ts(nullptr, *session));
    }
    if (OB_SUCC(ret) && OB_SUCC(ret = tx->update_idle_isolation(session->get_tx_isolation()))) {
      ret = tx->savepoint(sp_name, replace);
    }
    if (OB_FAIL(ret) && started) {
      session->local_transaction().reset();
    }
  }
  if (user_create) {
    OX(session->get_raw_audit_record().seq_num_ = ObSequence::get_max_seq_no());
  }
  return ret;
}

int ObSqlTransControl::has_pending_changes(ObSQLSessionInfo &session,
                                         const ObString &since,
                                         bool &has_changes)
{
  ObSQLSessionInfo::LockGuard guard(session.get_thread_data_lock());
  const auto &tx = session.local_transaction();
  has_changes = false;
  return tx ? tx->has_pending_changes(since, has_changes) : OB_SUCCESS;
}

int ObSqlTransControl::rollback_savepoint(ObExecContext &exec_ctx,
                                          const ObString &sp_name)
{
  int ret = OB_SUCCESS;
  ObSQLSessionInfo *session = GET_MY_SESSION(exec_ctx);
  const ObPhysicalPlanCtx *plan_ctx = GET_PHY_PLAN_CTX(exec_ctx);

  CK (OB_NOT_NULL(session), OB_NOT_NULL(plan_ctx));
  CHECK_SESSION (session);
  if (OB_SUCC(ret)) {
    ObSQLSessionInfo::LockGuard guard(session->get_thread_data_lock());
    const auto &tx = session->local_transaction();
    ret = tx ? tx->rollback_to(sp_name) : OB_SAVEPOINT_NOT_EXIST;
  }
  if (0 == session->get_raw_audit_record().seq_num_) {
    OX (session->get_raw_audit_record().seq_num_ = ObSequence::get_max_seq_no());
  }
  return ret;
}

int ObSqlTransControl::begin_savepoint_scope(ObExecContext &exec_ctx, int64_t &owner)
{
  int ret = OB_SUCCESS;
  ObSQLSessionInfo *session = GET_MY_SESSION(exec_ctx);
  CK (OB_NOT_NULL(session));
  CHECK_SESSION (session);
  owner = 0;
  if (OB_SUCC(ret)) {
    ObSQLSessionInfo::LockGuard guard(session->get_thread_data_lock());
    auto &tx = session->local_transaction();
    const bool started = !tx;
    if (started) {
      ret = begin_implicit_local_transaction(*session, get_stmt_expire_ts(nullptr, *session));
    }
    // A read-only transaction has no writes for the routine scope to isolate.
    if (OB_SUCC(ret) && !tx->is_read_only()) {
      auto *writable = tx->writable();
      if (writable == nullptr) {
        ret = OB_NOT_SUPPORTED;
      } else if (OB_FAIL(writable->begin_savepoint_scope())) {
      } else {
        owner = writable->id();
      }
    }
    if (OB_FAIL(ret) && started) {
      tx.reset();
    }
  }
  return ret;
}

int ObSqlTransControl::end_savepoint_scope(ObExecContext &exec_ctx, const int64_t owner)
{
  ObSQLSessionInfo *session = GET_MY_SESSION(exec_ctx);
  if (session == nullptr) {
    return OB_INVALID_ARGUMENT;
  }
  ObSQLSessionInfo::LockGuard guard(session->get_thread_data_lock());
  const auto &tx = session->local_transaction();
  if (!tx || tx->id() != owner) {
    return OB_SUCCESS;
  }
  auto *writable = tx->writable();
  return writable ? writable->end_savepoint_scope() : OB_NOT_SUPPORTED;
}

int ObSqlTransControl::release_savepoint(ObExecContext &exec_ctx,
                                         const ObString &sp_name)
{
  int ret = OB_SUCCESS;
  ObSQLSessionInfo *session = GET_MY_SESSION(exec_ctx);
  CK (OB_NOT_NULL(session));
  CHECK_SESSION (session);
  if (OB_SUCC(ret)) {
    ObSQLSessionInfo::LockGuard guard(session->get_thread_data_lock());
    const auto &tx = session->local_transaction();
    ret = tx ? tx->release_savepoint(sp_name) : OB_SAVEPOINT_NOT_EXIST;
  }
  return ret;
}


int ObSqlTransControl::end_stmt(ObExecContext &exec_ctx, const bool rollback, const bool will_retry)
{
  using Role = LocalStatement::Role;
  int ret = OB_SUCCESS;
  auto &das_ctx = DAS_CTX(exec_ctx);
  if (!das_ctx.has_local_statement()) {
    return OB_SUCCESS;
  }
  const auto statement = das_ctx.take_local_statement();
  auto *session = GET_MY_SESSION(exec_ctx);
  if (auto *local = statement.transaction; local != nullptr) {
    const auto scope = statement.role == Role::NESTED_TRANSACTION
        ? data_plane::LocalWriteStatementScope::NESTED : data_plane::LocalWriteStatementScope::ROOT;
    ret = local->finish_write_statement(rollback, will_retry, scope);
  }
  das_ctx.get_snapshot().reset();
  if (statement.session_scope == LocalStatement::SessionScope::OWNED) {
    const int end_ret = session == nullptr ? OB_INVALID_ARGUMENT : session->set_end_stmt();
    ret = COVER_SUCC(end_ret);
    if (session != nullptr && statement.role == Role::HELD_DDL_READ) {
      session->reset_reserved_snapshot_version();
    }
  }
  // Autocommit ends the transaction after the statement closes.
  if (rollback && statement.abort_implicit_on_statement_failure && session != nullptr
      && decide_stmt_rollback_tx_clean_policy_(exec_ctx.get_errcode(), will_retry) != ObTxCleanPolicy::KEEP) {
    const int abort_ret = finish_local_transaction(*session, true);
    session->reset_reserved_snapshot_version();
    ret = COVER_SUCC(abort_ret);
  }
  return ret;
}

int ObSqlTransControl::inc_session_ref(const ObSQLSessionInfo *session)
{
  int ret = OB_SUCCESS;
  ObSQLSessionMgr *session_mgr =
      OB_ISNULL(session) ? nullptr : session->get_session_manager();
  CK (OB_NOT_NULL(session_mgr));
  OZ (session_mgr->inc_session_ref(session));
  return ret;
}

bool ObSqlTransControl::is_isolation_RR_or_SE(ObTxIsolationLevel isolation)
{
  return (isolation == ObTxIsolationLevel::RR
          || isolation == ObTxIsolationLevel::SERIAL);
}

int ObSqlTransControl::reset_session_tx_state(ObBasicSessionInfo *session, bool reset_trans_variable)
{
  LOG_DEBUG("reset session tx state", "tx_id", session->get_tx_id(), K(lbt()));
  {
    ObSQLSessionInfo::LockGuard guard(session->get_thread_data_lock());
    session->local_transaction().reset();
  }
  session->set_task_cleanup_incomplete(false);
  session->reset_tx_variable(reset_trans_variable);
  return OB_SUCCESS;
}

int ObSqlTransControl::reset_trans_for_autocommit_lock_conflict(ObExecContext &exec_ctx)
{
  int ret = OB_SUCCESS;
  ObSQLSessionInfo *session = GET_MY_SESSION(exec_ctx);
  if (OB_ISNULL(session)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObSQLSessionInfo::LockGuard guard(session->get_thread_data_lock());
    const auto &local = session->local_transaction();
    auto *writable = local ? local->writable() : nullptr;
    ret = writable ? writable->refresh_retry_snapshot() : OB_ERR_UNEXPECTED;
  }
  return ret;
}

transaction::ObTxCleanPolicy
ObSqlTransControl::decide_stmt_rollback_tx_clean_policy_(const int error_code, const bool will_retry)
{
  transaction::ObTxCleanPolicy policy = transaction::ObTxCleanPolicy::FAST_ROLLBACK;
  switch (error_code) {
  case OB_TRANSACTION_SET_VIOLATION:
  case OB_TRY_LOCK_ROW_CONFLICT:
    // do not rollback transaction
    policy = transaction::ObTxCleanPolicy::KEEP;
    break;
  default:
    if (will_retry) {
      // rolblack transaction, also rollback write-set
      policy = transaction::ObTxCleanPolicy::ROLLBACK;
    }
    break;
  }
  return policy;
}

int ObSqlTransControl::set_audit_tx_id_(ObSQLSessionInfo *session)
{
  int ret = OB_SUCCESS;
  if (session->is_in_transaction()) {
    session->get_raw_audit_record().trans_id_ = session->get_tx_id();
  }
  return ret;
}

}/* ns sql*/
}/* ns oceanbase */
