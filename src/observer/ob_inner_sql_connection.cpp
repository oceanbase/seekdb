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

#define USING_LOG_PREFIX SERVER

#include "rust/config.h"
#include "lib/utility/ob_defer.h"
#include "common/mysqlclient/ob_mysql_proxy.h"
#include "ob_inner_sql_connection.h"
#include "query/session/ob_inner_sql_connection_access.h"
#include "lib/stat/ob_diagnostic_info_guard.h"
#include "share/rc/ob_server_runtime.h"
#include "sql/ob_sql_trans_control.h"
#include "storage/tx/ob_trans_service.h"
#include "observer/ob_server.h"
#include "omt/ob_server_runtime.h"
#include "omt/ob_server_runtime_controller.h"
#include "storage/tablelock/ob_lock_inner_connection_util.h"

namespace oceanbase
{
using namespace common;
using namespace sql;
using namespace share;
using namespace share::schema;
using namespace transaction::tablelock;

namespace observer
{

ObInnerSQLConnection::TimeoutGuard::TimeoutGuard(ObInnerSQLConnection &conn)
  : conn_(conn)
{
  int ret = OB_SUCCESS;
  worker_timeout_ = THIS_WORKER.get_timeout_ts();
  if (OB_FAIL(conn_.get_session().get_query_timeout(query_timeout_))
      || OB_FAIL(conn_.get_session().get_tx_timeout(trx_timeout_))) {
    LOG_ERROR("get timeout failed", KR(ret), K(query_timeout_), K(trx_timeout_));
  }
}

ObInnerSQLConnection::TimeoutGuard::~TimeoutGuard()
{
  int ret = OB_SUCCESS;
  if (THIS_WORKER.get_timeout_ts() != worker_timeout_) {
    THIS_WORKER.set_timeout_ts(worker_timeout_);
  }

  int64_t query_timeout = 0;
  int64_t trx_timeout = 0;
  if (OB_FAIL(conn_.get_session().get_query_timeout(query_timeout))
      || OB_FAIL(conn_.get_session().get_tx_timeout(trx_timeout))) {
    LOG_ERROR("get timeout failed", KR(ret), K(query_timeout), K(trx_timeout));
  } else {
    if (query_timeout != query_timeout_ || trx_timeout != trx_timeout_) {
      if (OB_FAIL(conn_.set_session_timeout(query_timeout_, trx_timeout_))) {
      }
    }
  }
}

int ObInnerSQLConnection::create_connection_with_owned_session(
    const bool, const int32_t, sqlclient::ObISQLConnectionGuard &conn)
{
  conn.reset();
  return OB_NOT_SUPPORTED;
}

int ObInnerSQLConnection::create_connection_with_external_session(
    ObSQLSessionInfo *session_info, sqlclient::ObISQLConnectionGuard &conn)
{
  if (OB_ISNULL(session_info)) {
    return OB_INVALID_ARGUMENT;
  }
  conn.reset();
  return OB_NOT_SUPPORTED;
}

int ObInnerSQLConnection::create_spi_connection_with_external_session(
    ObSQLSessionInfo *session_info, sqlclient::ObISQLConnectionGuard &conn)
{
  return create_connection_with_external_session(session_info, conn);
}

int ObInnerSQLConnection::set_ddl_info(const void *ddl_info)
{
  int ret = OB_SUCCESS;
  sql::ObSQLSessionInfo &session = get_session();
  if (OB_ISNULL(ddl_info)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const ObSessionDDLInfo *tmp_ddl_info = reinterpret_cast<const ObSessionDDLInfo *>(ddl_info);
    session.set_ddl_info(*tmp_ddl_info);
  }
  return ret;
}

int ObInnerSQLConnection::set_tz_info_wrap(const ObTimeZoneInfoWrap &tz_info_wrap)
{
  int ret = OB_SUCCESS;
  sql::ObSQLSessionInfo &session = get_session();
  if (OB_FAIL(session.set_tz_info_wrap(tz_info_wrap))) {
  }
  return ret;
}

void ObInnerSQLConnection::set_is_load_data_exec(bool v)
{
  get_session().set_load_data_exec_session(v);
}

void ObInnerSQLConnection::set_ob_enable_pl_cache(bool v)
{
  get_session().set_local_ob_enable_pl_cache(v);
}
ERRSIM_POINT_DEF(NOT_SPEED_UP_INIT_SESSION_INFO);
template <typename T>
int ObInnerSQLConnection::execute_with_timeout(T function)
{
  int ret = OB_SUCCESS;
  int64_t abs_timeout_us = 0;
  get_session().set_query_start_time(ObTimeUtility::current_time());
  TimeoutGuard timeout_guard(*this);

  if (OB_FAIL(set_timeout(abs_timeout_us))) {
  } else if (OB_FAIL(function())) {
  }
  return ret;
}

namespace
{
template <typename Operation>
int with_transaction_runtime(Operation operation)
{
  auto *controller = server_service<omt::ObServerRuntimeController>();
  if (controller == nullptr) {
    return OB_SERVER_RUNTIME_NOT_READY;
  }
  omt::ObServerRuntime *runtime = nullptr;
  const int ret = controller->lock_runtime(runtime);
  if (ret != OB_SUCCESS) {
    return ret == OB_IN_STOP_STATE ? OB_SERVER_RUNTIME_NOT_READY : ret;
  }
  DEFER(runtime->unlock());
  return operation();
}
} // namespace

template <typename T>
int ObInnerSQLConnection::execute_transaction(T function)
{
  if (!inited_) {
    return OB_NOT_INIT;
  }
  return with_transaction_runtime([&]() {
    ObSQLSessionInfo &session = get_session();
    session.set_trans_type(transaction::ObTxClass::SYS);
    ObInnerSQLSessionGuard session_guard(&session);
    ObInnerSqlWaitGuard wait_guard(is_inner_session(), &session);
    ObInterruptChecker checker;
    ObInterruptCheckerGuard interrupt_guard(checker);
    return execute_with_timeout([&]() {
      if (session.is_inner() && !session.is_user_session()) {
        return function(session);
      }
      ObSchemaGetterGuard schema_guard(ObSchemaMgrItem::MOD_INNER_SQL_RESULT);
      int status = GCTX.schema_service_->get_runtime_schema_guard(schema_guard);
      if (status == OB_SUCCESS) {
        status = session.update_query_sensitive_system_variable(schema_guard);
      }
      return status == OB_SUCCESS ? function(session) : status;
    });
  });
}

int ObInnerSQLConnection::start_transaction(bool)
{
  if (is_in_trans()) {
    return OB_ERR_UNEXPECTED;
  }
  const int ret = execute_transaction([&](ObSQLSessionInfo &session) {
    bool need_disconnect = false;
    TransState state;
    const bool read_only = session.get_tx_read_only();
    int status = ObSqlTransControl::end_trans_before_cmd_execute(
        session, need_disconnect, state, stmt::T_START_TRANS);
    if (status == OB_SUCCESS) {
      transaction::ObTxParam options;
      status = ObSqlTransControl::explicit_start_trans(&session, options, need_disconnect, read_only);
    }
    return status;
  });
  if (ret == OB_SUCCESS) {
    set_is_in_trans(true);
  }
  return ret;
}

int ObInnerSQLConnection::register_multi_data_source(const transaction::ObTxDataSourceType type,
    const char *buf, const int64_t buf_len, const transaction::ObRegisterMdsFlag &register_flag)
{
  if (!inited_) {
    return OB_NOT_INIT;
  } else if (!is_in_trans()) {
    return OB_ERR_UNEXPECTED;
  }
  const int ret = with_transaction_runtime([&]() {
    auto *tx = get_session().get_tx_desc();
    if (tx == nullptr) {
      return OB_ERR_UNEXPECTED;
    }
    int status = OB_SUCCESS;
    SERVER_MODULE_SCOPE {
      auto *service = server_service<transaction::ObTransService>();
      status = service == nullptr ? OB_NOT_INIT : service->register_mds_into_tx(*tx, type, buf, buf_len, register_flag);
    }
    return status;
  });
  LOG_INFO("register mds in inner_sql_connection",
           KR(ret),
           KP(this),
           K(get_session().get_server_sid()),
           KPC(get_session().get_tx_desc()));
  return ret;
}

int ObInnerSQLConnection::rollback()
{
  return end_transaction(true);
}

int ObInnerSQLConnection::commit()
{
  DEBUG_SYNC(BEFORE_INNER_SQL_COMMIT);
  return end_transaction(false);
}

int ObInnerSQLConnection::end_transaction(bool rollback)
{
  if (!is_in_trans()) {
    return OB_ERR_UNEXPECTED;
  }
  const int ret = execute_transaction([&](ObSQLSessionInfo &session) {
    bool need_disconnect = false;
    TransState state;
    return ObSqlTransControl::end_trans(&session, need_disconnect, state, rollback, true);
  });
  set_is_in_trans(false);
  return ret;
}

int ObInnerSQLConnection::set_timeout(int64_t &abs_timeout_us)
{
  int ret = OB_SUCCESS;
  const ObTimeoutCtx &ctx = ObTimeoutCtx::get_ctx();
  const int64_t now = ObTimeUtility::current_time();
  int64_t timeout = 0;
  int64_t trx_timeout = 0;
  abs_timeout_us = 0;
  if (!inited_) {
    ret = OB_NOT_INIT;
  }

  if (OB_SUCC(ret)) {
    if (THIS_WORKER.is_timeout()) {
      ret = OB_TIMEOUT;
    } else {
      if (THIS_WORKER.get_timeout_remain() < OB_MAX_USER_SPECIFIED_TIMEOUT) {
        timeout = THIS_WORKER.get_timeout_remain();
        abs_timeout_us = THIS_WORKER.get_timeout_ts();
        trx_timeout = timeout;
      }
    }
  }

  if (OB_SUCC(ret)) {
    if (ctx.is_timeout_set()) {
      if (ctx.get_abs_timeout() < abs_timeout_us || 0 == abs_timeout_us) {
        abs_timeout_us = ctx.get_abs_timeout();
        timeout = ctx.get_timeout();
        trx_timeout = timeout;
      }
      if (ctx.is_trx_timeout_set()) {
        trx_timeout = ctx.get_trx_timeout_us();
      }
      if (timeout <= 0) {
        ret = OB_TIMEOUT;
      }
    }
#if !defined(NDEBUG)
    LOG_DEBUG("set timeout according to time_ctx", K(timeout), K(trx_timeout), K(abs_timeout_us));
#endif
  }

  if (OB_SUCC(ret)) {
    if (0 == abs_timeout_us) {
      timeout = (user_timeout_ > 0) ? user_timeout_ : config::internal_sql_execute_timeout();
      trx_timeout = timeout;
      abs_timeout_us = now + timeout;
    }
  }

  // no need to set session timeout for outer session if no timeout ctx
  if (OB_SUCC(ret)
      && (is_inner_session() || ctx.is_timeout_set() || ctx.is_trx_timeout_set())) {
    if (OB_FAIL(set_session_timeout(timeout, trx_timeout))) {
    } else {
      THIS_WORKER.set_timeout_ts(get_session().get_query_start_time() + timeout);
    }
  }
  return ret;
}

int ObInnerSQLConnection::set_session_timeout(int64_t query_timeout, int64_t trx_timeout)
{
  int ret = OB_SUCCESS;
  if (OB_SUCC(ret)) {
    ObObj val;
    val.set_int(query_timeout);
    if (OB_FAIL(get_session().update_sys_variable(SYS_VAR_OB_QUERY_TIMEOUT, val))) {
    }
  }
  if (OB_SUCC(ret)) {
    ObObj val;
    val.set_int(trx_timeout);
    if (OB_FAIL(get_session().update_sys_variable(SYS_VAR_OB_TRX_TIMEOUT, val))) {
    }
  }

  return ret;
}

int ObInnerSQLConnection::get_session_variable(const ObString &name, int64_t &val)
{
  int ret = OB_SUCCESS;
  if (!inited_) {
    ret = OB_NOT_INIT;
  } else if (0 == name.case_compare("tx_isolation")) {
    // Isolation level is a varchar value
    ObObj obj;
    if (OB_FAIL(get_session().get_sys_variable_by_name(name, obj))) {
    } else {
      // varchar conversion to int
      val = transaction::ObTransIsolation::get_level(obj.get_string());
    }
  } else {
    ret = get_session().get_sys_variable_by_name(name, val);
  }
  return ret;
}

int ObInnerSQLConnection::set_session_variable(const ObString &name, int64_t val)
{
  int ret = OB_SUCCESS;
  if (!inited_) {
    ret = OB_NOT_INIT;
  } else if (0 == name.case_compare("tx_isolation")) {
    // Isolation level is a string
    ObObj obj;
    obj.set_varchar(transaction::ObTransIsolation::get_name(val));
    obj.set_collation_type(ObCharset::get_system_collation());
    if (OB_FAIL(get_session().update_sys_variable_by_name(name, obj))) {
    }
  } else if (OB_FAIL(get_session().update_sys_variable_by_name(name, val))) {
  } else if (0 == name.case_compare("ob_read_consistency")) {
    LOG_INFO("inner session use weak consitency", K(val), "inner_connection_p", this);
  }
  return ret;
}

int ObInnerSQLConnection::set_session_variable(const ObString &name, const ObString &val)
{
  int ret = OB_SUCCESS;
  if (!inited_) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(get_session().update_sys_variable(name, val))) {
  }
  return ret;
}

// nested session and sql execute for foreign key.

int ObInnerSQLConnection::begin_nested_session(ObSQLSessionInfo::StmtSavedValue &saved_session,
                                               SavedValue &saved_conn, bool skip_cur_stmt_tables)
{
  int ret = OB_SUCCESS;
  if (!is_extern_session()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(extern_session_->begin_nested_session(saved_session, skip_cur_stmt_tables))) {
  } else {
    saved_conn.read_context_ = nullptr;
    saved_conn.execute_start_timestamp_ = execute_start_timestamp_;
    saved_conn.execute_end_timestamp_ = execute_end_timestamp_;
  }
  return ret;
}

int ObInnerSQLConnection::end_nested_session(ObSQLSessionInfo::StmtSavedValue &saved_session,
                                             SavedValue &saved_conn)
{
  int ret = OB_SUCCESS;
  if (!is_extern_session()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(extern_session_->end_nested_session(saved_session))) {
  } else {
    execute_start_timestamp_ = saved_conn.execute_start_timestamp_;
    execute_end_timestamp_ = saved_conn.execute_end_timestamp_;
    saved_conn.reset();
  }
  return ret;
}

ObInnerSqlWaitGuard::ObInnerSqlWaitGuard(const bool is_inner_session,
    sql::ObSQLSessionInfo *inner_session)
    : wait_guard_(is_inner_session ? ObWaitEventIds::INNER_SQL_EXEC_WAIT : -1,
          0 /* timeout_ms */,
          ObLocalDiagnosticInfo::get_inner_sql_wait_type(),
          OB_ISNULL(inner_session) ? 0 : inner_session->get_server_sid())
{
}

ObInnerSQLSessionGuard::ObInnerSQLSessionGuard(sql::ObSQLSessionInfo *session)
  : last_session_(NULL)
{
  last_session_ = THIS_WORKER.get_session();
  THIS_WORKER.set_session(session);
}

ObInnerSQLSessionGuard::~ObInnerSQLSessionGuard()
{
  THIS_WORKER.set_session(last_session_);
}

} // end of namespace observer

namespace common
{

int create_inner_sql_connection_for_proxy(
    bool is_ddl,
    int32_t group_id,
    sqlclient::ObISQLConnectionGuard &conn)
{
  int ret = OB_SUCCESS;
  conn.reset();
  if (OB_FAIL(observer::ObInnerSQLConnection::create_connection_with_owned_session(
          is_ddl, group_id, conn))) {
  }
  return ret;
}

} // end of namespace common

namespace query
{

int ObInnerSQLConnectionAccess::create_connection_with_external_session(
    sql::ObSQLSessionInfo *session,
    common::sqlclient::ObISQLConnectionGuard &connection)
{
  return observer::ObInnerSQLConnection::create_connection_with_external_session(
      session, connection);
}

int ObInnerSQLConnectionAccess::create_spi_connection_with_external_session(
    sql::ObSQLSessionInfo *session,
    common::sqlclient::ObISQLConnectionGuard &connection)
{
  return observer::ObInnerSQLConnection::
      create_spi_connection_with_external_session(session, connection);
}

sql::ObSQLSessionInfo *ObInnerSQLConnectionAccess::get_session(
    common::sqlclient::ObISQLConnection *connection)
{
  observer::ObInnerSQLConnection *native_connection =
      static_cast<observer::ObInnerSQLConnection *>(connection);
  return nullptr == native_connection ? nullptr
                                      : &native_connection->get_session();
}

int ObInnerSQLConnectionAccess::catalog_transaction(common::sqlclient::ObISQLConnection &connection,
    transaction::ObTxDesc *&transaction)
{
  transaction = nullptr;
  auto *native = dynamic_cast<observer::ObInnerSQLConnection *>(&connection);
  if (native == nullptr) {
    return common::OB_NOT_SUPPORTED;
  }
  if (native->is_in_trans()) {
    transaction = native->get_session().get_tx_desc();
  }
  return common::OB_SUCCESS;
}

int ObInnerSQLConnectionAccess::lock_obj(
    const transaction::tablelock::ObLockObjRequest &request,
    common::sqlclient::ObISQLConnection *connection)
{
  return nullptr == connection
      ? common::OB_INVALID_ARGUMENT
      : transaction::tablelock::ObInnerConnectionLockUtil::lock_obj(
            request, connection);
}

int ObInnerSQLConnectionAccess::register_multi_data_source(
    common::sqlclient::ObISQLConnection *connection,
    const transaction::ObTxDataSourceType type,
    const char *buffer,
    const int64_t buffer_size)
{
  return register_multi_data_source(
      connection,
      type,
      buffer,
      buffer_size,
      transaction::ObRegisterMdsFlag());
}

int ObInnerSQLConnectionAccess::register_multi_data_source(
    common::sqlclient::ObISQLConnection *connection,
    const transaction::ObTxDataSourceType type,
    const char *buffer,
    const int64_t buffer_size,
    const transaction::ObRegisterMdsFlag &flag)
{
  return nullptr == connection
      ? common::OB_INVALID_ARGUMENT
      : static_cast<observer::ObInnerSQLConnection *>(connection)
            ->register_multi_data_source(type, buffer, buffer_size, flag);
}

} // end of namespace query
} // end of namespace oceanbase
