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

#ifndef OCEANBASE_SQL_TRANS_CONTROL_
#define OCEANBASE_SQL_TRANS_CONTROL_
#include "share/ob_define.h"
#include "data_plane/tablelock/ob_table_lock_mode.h"
#include "sql/session/ob_sql_session_info.h"
#include "sql/session/ob_sql_session_mgr.h"
#include "sql/engine/ob_physical_plan_ctx.h"

namespace oceanbase
{
namespace share
{
namespace schema
{
class ObTableSchema;
}
}
namespace sql
{
class ObExecContext;
class ObPhysicalPlan;
class ObPhyOperator;
class ObStmt;
class ObSQLSessionInfo;
class ObIEndTransCallback;
class ObEndTransAsyncCallback;
class ObIDASTaskOp;

class TransState
{
private:
  /* Two bits represent an action: the low bit indicates whether to execute, the high bit indicates whether it was successful */
  static const uint32_t START_TRANS_EXECUTED_BIT   = (1 << 0);
  static const uint32_t END_TRANS_EXECUTED_BIT     = (1 << 2);
  static const uint32_t START_STMT_EXECUTED_BIT    = (1 << 4);
  static const uint32_t END_STMT_EXECUTED_BIT      = (1 << 6);
  static const uint32_t START_TRANS_SUCC_BIT       = (1 << 1);
  static const uint32_t END_TRANS_SUCC_BIT         = (1 << 3);
  static const uint32_t START_STMT_SUCC_BIT        = (1 << 5);
  static const uint32_t END_STMT_SUCC_BIT          = (1 << 7);
  static const uint32_t START_TRANS_EXECUTED_SHIFT = 1;
  static const uint32_t END_TRANS_EXECUTED_SHIFT   = 3;
  static const uint32_t START_STMT_EXECUTED_SHIFT  = 5;
  static const uint32_t END_STMT_EXECUTED_SHIFT    = 7;
  static const uint32_t START_TRANS_EXECUTED_MASK = (0xFFFFFFFF ^ (0x3 << 0));
  static const uint32_t END_TRANS_EXECUTED_MASK   = (0xFFFFFFFF ^ (0x3 << 2));
  static const uint32_t START_STMT_EXECUTED_MASK  = (0xFFFFFFFF ^ (0x3 << 4));
  static const uint32_t END_STMT_EXECUTED_MASK    = (0xFFFFFFFF ^ (0x3 << 6));
public:
  TransState() : state_(0) {}
  ~TransState() {}
  void set_start_trans_executed(bool is_succ)
  { state_ = ((state_ | START_TRANS_EXECUTED_BIT) | (is_succ << START_TRANS_EXECUTED_SHIFT)); }
  void set_end_trans_executed(bool is_succ)
  { state_ = ((state_ | END_TRANS_EXECUTED_BIT) | (is_succ << END_TRANS_EXECUTED_SHIFT)); }
  void set_start_stmt_executed(bool is_succ)
  { state_ = ((state_ | START_STMT_EXECUTED_BIT) | (is_succ << START_STMT_EXECUTED_SHIFT)); }
  void set_end_stmt_executed(bool is_succ)
  { state_ = ((state_ | END_STMT_EXECUTED_BIT) | (is_succ << END_STMT_EXECUTED_SHIFT)); }

  void clear_start_trans_executed()
  { state_ = (state_ & START_TRANS_EXECUTED_MASK); }
  void clear_start_stmt_executed()
  { state_ = (state_ & START_STMT_EXECUTED_MASK); }
  void clear_end_trans_executed()
  { state_ = (state_ & END_TRANS_EXECUTED_MASK); }
  void clear_end_stmt_executed()
  { state_ = (state_ & END_STMT_EXECUTED_MASK); }

  bool is_start_trans_executed() const
  { return state_ & START_TRANS_EXECUTED_BIT; }
  bool is_end_trans_executed() const
  { return state_ & END_TRANS_EXECUTED_BIT; }
  bool is_start_stmt_executed() const
  { return state_ & START_STMT_EXECUTED_BIT; }
  bool is_end_stmt_executed() const
  { return state_ & END_STMT_EXECUTED_BIT; }
  bool is_start_trans_success() const
  { return state_ & START_TRANS_SUCC_BIT; }
  bool is_end_trans_success() const
  { return state_ & END_TRANS_SUCC_BIT; }
  bool is_start_stmt_success() const
  { return state_ & START_STMT_SUCC_BIT; }
  bool is_end_stmt_success() const
  { return state_ & END_STMT_SUCC_BIT; }

  void reset()
  { state_ = 0; }

private:
  uint32_t state_;
  // cached for transaction and statement lifecycle
};

class ObSqlTransControl
{
public:
  // Derive the data-plane transaction options from query session state.  This
  // keeps session-variable knowledge in query-owned code.
  static int build_tx_param(ObSQLSessionInfo *session,
                            transaction::ObTxParam &tx_param,
                            const bool *readonly = nullptr);
  static int reset_session_tx_state(ObBasicSessionInfo *session, bool reset_trans_variable = true);
  static int begin_savepoint_scope(ObExecContext &exec_ctx, int64_t &owner);
  static int end_savepoint_scope(ObExecContext &exec_ctx, int64_t owner);
  static int explicit_start_trans(ObExecContext &exec_ctx, const bool read_only, const ObString hint = ObString());
  static int explicit_start_trans(ObSQLSessionInfo *session,
                                  transaction::ObTxParam &tx_param,
                                  bool &need_disconnect,
                                  const bool read_only,
                                  const ObString hint = ObString());
  static int explicit_end_trans(ObExecContext &exec_ctx, const bool is_rollback, const ObString hint = ObString());
  static int implicit_end_trans(ObExecContext &exec_ctx,
                                const bool is_rollback,
                                ObEndTransAsyncCallback *callback = NULL,
                                bool reset_trans_variable = true);
  static int end_trans(ObSQLSessionInfo *session,
                       bool &need_disconnect,
                       TransState &trans_state,
                       const bool is_rollback,
                       const bool is_explicit,
                       ObEndTransAsyncCallback *callback = NULL,
                       bool reset_trans_variable = true,
                       const ObString hint = ObString());
  static int end_trans_before_cmd_execute(ObSQLSessionInfo &session,
                                          bool &need_disconnect,
                                          TransState &trans_state,
                                          const int cmd_type);
  static int rollback_trans(ObSQLSessionInfo *session,
                            bool &need_disconnect);
  static int do_end_trans_(ObSQLSessionInfo *session,
                           const bool is_rollback,
                           const bool is_explicit,
                           const int64_t expire_ts,
                           ObEndTransAsyncCallback *callback,
                           bool *rollback_rejected = nullptr);
  static int start_stmt(ObExecContext &ctx);
  static int get_read_snapshot(ObExecContext &exec_ctx,
                               transaction::ObTxReadSnapshot &snapshot);
  static int set_fk_check_snapshot(ObExecContext &exec_ctx);
  static int end_stmt(ObExecContext &exec_ctx, const bool is_rollback, const bool will_retry);
  static int kill_idle_timeout_tx(ObSQLSessionInfo *session);
  static int kill_deadlock_tx(ObSQLSessionInfo *session);
  static int kill_tx_on_session_killed(ObSQLSessionInfo *session);
  static int kill_tx_on_session_disconnect(ObSQLSessionInfo *session);
  static int create_savepoint(ObExecContext &exec_ctx, const common::ObString &sp_name,
                              bool user_create = false, bool replace = true);
  static int rollback_savepoint(ObExecContext &exec_ctx, const common::ObString &sp_name);
  static int has_pending_changes(ObSQLSessionInfo &session, const common::ObString &since, bool &has_changes);
  static int release_savepoint(ObExecContext &exec_ctx, const common::ObString &sp_name);
public:
  static int decide_trans_read_interface_specs(
    const common::ObConsistencyLevel &sql_consistency_level,
    transaction::ObTxConsistencyType &trans_consistency_type);
  static bool is_isolation_RR_or_SE(transaction::ObTxIsolationLevel isolation);
private:
  DISALLOW_COPY_AND_ASSIGN(ObSqlTransControl);
  static int64_t get_stmt_expire_ts(const ObPhysicalPlanCtx *plan_ctx,
                                           const ObSQLSessionInfo &session);
  static int inc_session_ref(const ObSQLSessionInfo *session);
public:
  // when lock conflict, stmt will do retry, we do not rollback current transaction
  // but clean the transaction level snapshot it exist
  static int reset_trans_for_autocommit_lock_conflict(ObExecContext &exec_ctx);
  static transaction::ObTxCleanPolicy
  decide_stmt_rollback_tx_clean_policy_(const int error_code, const bool will_retry);
  static int set_audit_tx_id_(ObSQLSessionInfo *session);
};

inline int64_t ObSqlTransControl::get_stmt_expire_ts(const ObPhysicalPlanCtx *plan_ctx,
                                                     const ObSQLSessionInfo &session)
{
  // NOTE: this is QUERY's timeout setting(not TRANSACTION's timeout),
  // either from Hint 'query_timeout' or from session's query_timeout setting.
  if (OB_NOT_NULL(plan_ctx) && OB_NOT_NULL(plan_ctx->get_phy_plan())) {
    // if plan not null, it is a Query, otherwise it is a Command
    return plan_ctx->get_trans_timeout_timestamp();
  }
  int ret = common::OB_SUCCESS;
  int64_t query_timeout = 0;
  if (OB_FAIL(session.get_query_timeout(query_timeout))) {
    SQL_LOG(ERROR, "fail to get query timeout", K(ret));
    query_timeout = 1000 * 1000; // default timeout 1s
  }
  return session.get_query_start_time() + query_timeout;
}

}
}
#endif /* OCEANBASE_SQL_TRANS_CONTROL_ */
//// end of header file
