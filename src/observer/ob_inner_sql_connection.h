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

#ifndef OCEANBASE_OBSERVER_OB_INNER_SQL_CONNECTION_H_
#define OCEANBASE_OBSERVER_OB_INNER_SQL_CONNECTION_H_

#include "common/mysqlclient/ob_isql_connection.h"
#include "storage/tx/ob_multi_data_source.h"  // ObRegisterMdsFlag complete type(previously hidden behind the rpc_struct include chain)
#include "lib/container/ob_2d_array.h"
#include "sql/session/ob_inner_sql_connection.h"
#include "sql/session/ob_sql_session_info.h"
#include "common/mysqlclient/ob_isql_client.h"
#include "storage/tablelock/ob_table_lock_common.h"   //ObTableLockMode
#include "sql/session/ob_sql_session_mgr.h"
#include "lib/stat/ob_diagnose_info.h"

namespace oceanbase
{
namespace common
{
class ObString;
namespace sqlclient
{
class ObISQLResultHandler;
}
}

namespace share
{
namespace schema
{
class ObMultiVersionSchemaService;
class ObSchemaGetterGuard;
}
}
namespace transaction
{
enum class ObTxDataSourceType : int64_t;
struct ObRegisterMdsFlag;
namespace tablelock
{
class ObLockRequest;
class ObLockObjRequest;
class ObLockTableRequest;
class ObLockTabletRequest;
class ObLockPartitionRequest;
class ObUnLockObjRequest;
class ObUnLockTableRequest;
class ObUnLockPartitionRequest;
class ObUnLockTabletRequest;
}
}
namespace observer
{
class ObInnerSQLConnection
    : public sql::ObIInnerSQLConnection
{
public:
  using SavedValue = sql::ObIInnerSQLConnection::SavedValue;

  // Worker and session timeout may be altered in sql execution, restore to origin value after execution.
  class TimeoutGuard
  {
  public:
    TimeoutGuard(ObInnerSQLConnection &conn);
    ~TimeoutGuard();
  private:
    ObInnerSQLConnection &conn_;
    int64_t worker_timeout_;
    int64_t query_timeout_;
    int64_t trx_timeout_;
  };

public:
  ObInnerSQLConnection() = delete;

  static int create_connection_with_owned_session(
      const bool use_static_engine,
      const int32_t group_id,
      common::sqlclient::ObISQLConnectionGuard &conn);
  static int create_connection_with_external_session(
      sql::ObSQLSessionInfo *session_info,
      common::sqlclient::ObISQLConnectionGuard &conn);
  static int create_spi_connection_with_external_session(
      sql::ObSQLSessionInfo *session_info,
      common::sqlclient::ObISQLConnectionGuard &conn);

  virtual int start_transaction(bool with_snap_shot = false) override;
  virtual int rollback() override;
  virtual int commit() override;
  sql::ObSQLSessionInfo &get_session() { return NULL == extern_session_ ? *inner_session_ : *extern_session_; }
  const sql::ObSQLSessionInfo &get_session() const { return NULL == extern_session_ ? *inner_session_ : *extern_session_; }
  // session environment
  virtual int get_session_variable(const ObString &name, int64_t &val) override;
  virtual int set_session_variable(const ObString &name, int64_t val) override;
  virtual int set_session_variable(const ObString &name, const ObString &val) override;

  virtual int set_ddl_info(const void *ddl_info);
  virtual int set_tz_info_wrap(const ObTimeZoneInfoWrap &tz_info_wrap);
  virtual void set_is_load_data_exec(bool v);
  virtual void set_ob_enable_pl_cache(bool v) override;
  virtual void set_user_timeout(int64_t timeout) { user_timeout_ = timeout; }
  virtual int64_t get_user_timeout() const { return user_timeout_; }
public:
  int64_t get_send_timestamp() const { return get_session().get_query_start_time(); }
  int64_t get_receive_timestamp() const { return get_session().get_query_start_time(); }
  int64_t get_enqueue_timestamp() const { return get_session().get_query_start_time(); }
  int64_t get_run_timestamp() const { return get_session().get_query_start_time(); }
  int64_t get_process_timestamp() const { return get_session().get_query_start_time(); }
  int64_t get_single_process_timestamp() const { return get_session().get_query_start_time(); }
  int64_t get_exec_start_timestamp() const { return execute_start_timestamp_; }
  int64_t get_exec_end_timestamp() const { return execute_end_timestamp_; }
  bool is_in_trans() const { return is_in_trans_; }
  void set_is_in_trans(const bool is_in_trans) { is_in_trans_ = is_in_trans; }

public:
  // nested session and sql execute for foreign key.
  int begin_nested_session(sql::ObSQLSessionInfo::StmtSavedValue &saved_session,
                           SavedValue &saved_conn, bool skip_cur_stmt_tables) override;
  int end_nested_session(sql::ObSQLSessionInfo::StmtSavedValue &saved_session,
                         SavedValue &saved_conn) override;
  bool is_extern_session() const { return NULL != extern_session_; }
  bool is_inner_session() const { return NULL == extern_session_; }
  // set timeout to session variable
  int set_session_timeout(int64_t query_timeout, int64_t trx_timeout);

public:// for mds
  int register_multi_data_source(
                                 const transaction::ObTxDataSourceType type,
                                 const char *buf,
                                 const int64_t buf_len,
                                 const transaction::ObRegisterMdsFlag &register_flag = transaction::ObRegisterMdsFlag());

private:
  // set timeout to session variable
  int set_timeout(int64_t &abs_timeout_us);

  int end_transaction(bool rollback);
  template <typename T>
  int execute_transaction(T function);
  template <typename T>
  int execute_with_timeout(T function);

private:
  bool inited_;
  sql::ObSQLSessionInfo *extern_session_;   // nested sql and spi both use it, rename to extern.
  sql::ObSQLSessionInfo *inner_session_;
  int64_t execute_start_timestamp_;
  int64_t execute_end_timestamp_;

  // The inner SQL connection always executes in the local server runtime.
  bool is_in_trans_;

  // ask the inner sql connection to use external session instead of internal one
  // this enables show session / kill session using sql query command
  bool use_external_session_;
  int32_t group_id_;
  //support set user timeout of stream rpc but not depend on internal_sql_execute_timeout
  int64_t user_timeout_;
  DISABLE_COPY_ASSIGN(ObInnerSQLConnection);
};

class ObInnerSqlWaitGuard
{
public:
  explicit ObInnerSqlWaitGuard(const bool is_inner_session,
      sql::ObSQLSessionInfo *inner_session);
  ~ObInnerSqlWaitGuard() = default;
private:
  common::ObWaitEventGuard wait_guard_;
};

class ObInnerSQLSessionGuard
{
public:
  ObInnerSQLSessionGuard(sql::ObSQLSessionInfo *session);
  ~ObInnerSQLSessionGuard();
private:
  sql::ObSQLSessionInfo *last_session_;
};

} // end of namespace observer
} // end of namespace oceanbase

#endif // OCEANBASE_OBSERVER_OB_INNER_SQL_CONNECTION_H_
