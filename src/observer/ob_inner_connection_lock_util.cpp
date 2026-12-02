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

#define USING_LOG_PREFIX TABLELOCK

#include "data_plane/transaction/ob_tx_control.h"
#include "storage/tablelock/ob_lock_inner_connection_util.h"
#include "share/rc/ob_server_runtime.h"
#include "observer/ob_server.h"
#include "observer/ob_inner_sql_connection.h"
#include "storage/tablelock/ob_table_lock_rpc_struct.h"


using namespace oceanbase::observer;
using namespace oceanbase::obcall;
namespace oceanbase
{
namespace transaction
{
namespace tablelock
{

class ObInnerConnectionLockRuntime final : public ObIInnerConnectionLockRuntime
{
public:
  int lock_table(
      uint64_t table_id,
      ObTableLockMode lock_mode,
      int64_t timeout_us,
      common::sqlclient::ObISQLConnection *conn,
      ObTableLockOwnerID owner_id,
      ObTableLockPriority lock_priority) override;
  int lock_table(
      const ObLockTableRequest &arg,
      common::sqlclient::ObISQLConnection *conn) override;
  int unlock_table(
      const ObUnLockTableRequest &arg,
      common::sqlclient::ObISQLConnection *conn) override;
  int lock_tablet(
      uint64_t table_id,
      ObTabletID tablet_id,
      ObTableLockMode lock_mode,
      int64_t timeout_us,
      common::sqlclient::ObISQLConnection *conn) override;
  int lock_tablet(
      uint64_t table_id,
      const ObIArray<ObTabletID> &tablet_ids,
      ObTableLockMode lock_mode,
      int64_t timeout_us,
      common::sqlclient::ObISQLConnection *conn) override;
  int lock_tablet(
      const ObLockAloneTabletRequest &arg,
      common::sqlclient::ObISQLConnection *conn) override;
  int unlock_tablet(
      const ObUnLockAloneTabletRequest &arg,
      common::sqlclient::ObISQLConnection *conn) override;
  int lock_obj(
      const ObLockObjRequest &arg,
      common::sqlclient::ObISQLConnection *conn) override;
  int unlock_obj(
      const ObUnLockObjRequest &arg,
      common::sqlclient::ObISQLConnection *conn) override;
  int lock_obj(
      const ObLockObjsRequest &arg,
      common::sqlclient::ObISQLConnection *conn) override;
  int unlock_obj(
      const ObUnLockObjsRequest &arg,
      common::sqlclient::ObISQLConnection *conn) override;
  int execute_write_sql(
      common::sqlclient::ObISQLConnection *conn,
      const ObSqlString &sql,
      int64_t &affected_rows) override;
  int execute_read_sql(
      common::sqlclient::ObISQLConnection *conn,
      const ObSqlString &sql,
      ObISQLClient::ReadResult &res) override;

private:
  int request_lock_(
      const ObLockRequest &arg,
      obcall::ObInnerSQLTransmitArg::InnerSQLOperationType operation_type,
      observer::ObInnerSQLConnection *conn);
};

int ObInnerConnectionLockRuntime::lock_table(
    const uint64_t table_id,
    const ObTableLockMode lock_mode,
    const int64_t timeout_us,
    common::sqlclient::ObISQLConnection *conn,
    const ObTableLockOwnerID owner_id,
    const ObTableLockPriority lock_priority)
{
  int ret = OB_SUCCESS;
  observer::ObInnerSQLConnection *inner_conn =
      static_cast<observer::ObInnerSQLConnection *>(conn);
  ObLockTableRequest lock_arg;
  lock_arg.owner_id_ = owner_id;
  lock_arg.lock_mode_ = lock_mode;
  lock_arg.op_type_ = IN_TRANS_COMMON_LOCK;
  lock_arg.timeout_us_ = timeout_us;
  lock_arg.table_id_ = table_id;
  lock_arg.lock_priority_ = lock_priority;

  ret = request_lock_(lock_arg,
                      ObInnerSQLTransmitArg::OPERATION_TYPE_LOCK_TABLE,
                      inner_conn);
  return ret;
}

int ObInnerConnectionLockRuntime::lock_table(
    const ObLockTableRequest &arg,
    common::sqlclient::ObISQLConnection *conn)
{
  return request_lock_(arg,
                       ObInnerSQLTransmitArg::OPERATION_TYPE_LOCK_TABLE,
                       static_cast<observer::ObInnerSQLConnection *>(conn));
}

int ObInnerConnectionLockRuntime::unlock_table(
    const ObUnLockTableRequest &arg,
    common::sqlclient::ObISQLConnection *conn)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(ObTableLockOpType::OUT_TRANS_UNLOCK != arg.op_type_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = request_lock_(arg,
                        ObInnerSQLTransmitArg::OPERATION_TYPE_UNLOCK_TABLE,
                        static_cast<observer::ObInnerSQLConnection *>(conn));
  }
  return ret;
}





int ObInnerConnectionLockRuntime::lock_tablet(
    const uint64_t table_id,
    const ObTabletID tablet_id,
    const ObTableLockMode lock_mode,
    const int64_t timeout_us,
    common::sqlclient::ObISQLConnection *conn)
{
  int ret = OB_SUCCESS;
  observer::ObInnerSQLConnection *inner_conn =
      static_cast<observer::ObInnerSQLConnection *>(conn);
  ObLockTabletsRequest lock_arg;
  lock_arg.owner_id_.set_default();
  lock_arg.lock_mode_ = lock_mode;
  lock_arg.op_type_ = IN_TRANS_COMMON_LOCK;
  lock_arg.timeout_us_ = timeout_us;
  lock_arg.table_id_ = table_id;
  if (OB_FAIL(lock_arg.tablet_ids_.push_back(tablet_id))) {
  } else if (OB_FAIL(request_lock_(lock_arg,
                                   ObInnerSQLTransmitArg::OPERATION_TYPE_LOCK_TABLET,
                                   inner_conn))) {
  }
  return ret;
}

int ObInnerConnectionLockRuntime::lock_tablet(
    const uint64_t table_id,
    const ObIArray<ObTabletID> &tablet_ids,
    const ObTableLockMode lock_mode,
    const int64_t timeout_us,
    common::sqlclient::ObISQLConnection *conn)
{
  int ret = OB_SUCCESS;
  observer::ObInnerSQLConnection *inner_conn =
      static_cast<observer::ObInnerSQLConnection *>(conn);
  if (inner_conn != nullptr && inner_conn->is_in_trans()
      && inner_conn->get_session().local_transaction()
      && lock_mode == EXCLUSIVE && timeout_us == 0) {
    auto *tx = inner_conn->get_session().local_transaction()->writable();
    ret = tx ? tx->reserve_tablet_writes(tablet_ids) : OB_ERR_CANT_EXECUTE_IN_READ_ONLY_TRANSACTION;
    return ret == OB_TRY_LOCK_ROW_CONFLICT ? OB_EAGAIN : ret;
  }
  ObLockTabletsRequest lock_arg;
  lock_arg.owner_id_.set_default();
  lock_arg.lock_mode_ = lock_mode;
  lock_arg.op_type_ = IN_TRANS_COMMON_LOCK;
  lock_arg.timeout_us_ = timeout_us;
  lock_arg.table_id_ = table_id;

  if (OB_FAIL(lock_arg.tablet_ids_.assign(tablet_ids))) {
  } else if (OB_FAIL(request_lock_(lock_arg,
                                   ObInnerSQLTransmitArg::OPERATION_TYPE_LOCK_TABLET,
                                   inner_conn))) {
  }
  return ret;
}



int ObInnerConnectionLockRuntime::lock_tablet(
    const ObLockAloneTabletRequest &arg,
    common::sqlclient::ObISQLConnection *conn)
{
  return request_lock_(arg,
                       ObInnerSQLTransmitArg::OPERATION_TYPE_LOCK_ALONE_TABLET,
                       static_cast<observer::ObInnerSQLConnection *>(conn));
}

int ObInnerConnectionLockRuntime::unlock_tablet(
    const ObUnLockAloneTabletRequest &arg,
    common::sqlclient::ObISQLConnection *conn)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(ObTableLockOpType::OUT_TRANS_UNLOCK != arg.op_type_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = request_lock_(arg,
                        ObInnerSQLTransmitArg::OPERATION_TYPE_UNLOCK_ALONE_TABLET,
                        static_cast<observer::ObInnerSQLConnection *>(conn));
  }
  return ret;
}

int ObInnerConnectionLockRuntime::lock_obj(
    const ObLockObjRequest &arg,
    common::sqlclient::ObISQLConnection *conn)
{
  auto *inner = static_cast<observer::ObInnerSQLConnection *>(conn);
  if (inner != nullptr && inner->is_in_trans()
      && inner->get_session().local_transaction()
      && ((arg.obj_type_ == ObLockOBJType::OBJ_TYPE_RUNTIME
           && arg.obj_id_ == ObInnerConnectionLockUtil::SCHEMA_LOCK_OBJECT_ID)
          || arg.obj_type_ == ObLockOBJType::OBJ_TYPE_DATABASE_NAME
          || arg.obj_type_ == ObLockOBJType::OBJ_TYPE_OBJECT_NAME
          || arg.obj_type_ == ObLockOBJType::OBJ_TYPE_COMMON_OBJ)
      && arg.op_type_ == ObTableLockOpType::IN_TRANS_COMMON_LOCK
      && (arg.lock_mode_ == SHARE || arg.lock_mode_ == EXCLUSIVE)) {
    auto *tx = inner->get_session().local_transaction()->writable();
    if (tx == nullptr) {
      return OB_ERR_CANT_EXECUTE_IN_READ_ONLY_TRANSACTION;
    }
    const int64_t start = ObTimeUtility::current_monotonic_time();
    int ret = OB_SUCCESS;
    while (OB_TRY_LOCK_ROW_CONFLICT == (ret = tx->try_lock_schema(
        arg.obj_type_, arg.obj_id_, arg.lock_mode_ == EXCLUSIVE))) {
      const int64_t elapsed = ObTimeUtility::current_monotonic_time() - start;
      if (elapsed >= arg.timeout_us_) {
        return arg.is_from_sql_ ? OB_ERR_EXCLUSIVE_LOCK_CONFLICT : OB_EAGAIN;
      }
      ob_usleep(MIN(arg.timeout_us_ - elapsed, 1000));
    }
    return ret;
  }
  return request_lock_(arg, ObInnerSQLTransmitArg::OPERATION_TYPE_LOCK_OBJ, inner);
}

int ObInnerConnectionLockRuntime::unlock_obj(
    const ObUnLockObjRequest &arg,
    common::sqlclient::ObISQLConnection *conn)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(ObTableLockOpType::OUT_TRANS_UNLOCK != arg.op_type_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = request_lock_(arg,
                        ObInnerSQLTransmitArg::OPERATION_TYPE_UNLOCK_OBJ,
                        static_cast<observer::ObInnerSQLConnection *>(conn));
  }
  return ret;
}

int ObInnerConnectionLockRuntime::lock_obj(
    const ObLockObjsRequest &arg,
    common::sqlclient::ObISQLConnection *conn)
{
  return request_lock_(arg,
                       ObInnerSQLTransmitArg::OPERATION_TYPE_LOCK_OBJS,
                       static_cast<observer::ObInnerSQLConnection *>(conn));
}

int ObInnerConnectionLockRuntime::unlock_obj(
    const ObUnLockObjsRequest &arg,
    common::sqlclient::ObISQLConnection *conn)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(ObTableLockOpType::OUT_TRANS_UNLOCK != arg.op_type_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = request_lock_(arg,
                        ObInnerSQLTransmitArg::OPERATION_TYPE_UNLOCK_OBJS,
                        static_cast<observer::ObInnerSQLConnection *>(conn));
  }
  return ret;
}

int ObInnerConnectionLockRuntime::execute_write_sql(common::sqlclient::ObISQLConnection *conn,
                                                 const ObSqlString &sql,
                                                 int64_t &affected_rows)
{
  int ret = OB_SUCCESS;
  observer::ObInnerSQLConnection *inner_conn =
      static_cast<observer::ObInnerSQLConnection *>(conn);

  if (OB_ISNULL(inner_conn)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("inner_conn is nullptr", K(ret), K(sql));
  } else if (OB_FAIL(inner_conn->execute_write(sql.ptr(), affected_rows))) {
  }
  return ret;
}

int ObInnerConnectionLockRuntime::execute_read_sql(common::sqlclient::ObISQLConnection *conn,
                                                const ObSqlString &sql,
                                                ObISQLClient::ReadResult &res)
{
  int ret = OB_SUCCESS;
  observer::ObInnerSQLConnection *inner_conn =
      static_cast<observer::ObInnerSQLConnection *>(conn);

  if (OB_ISNULL(inner_conn)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("inner_conn is nullptr", K(ret), K(sql));
  } else if (OB_FAIL(inner_conn->execute_read(sql.ptr(), res))) {
  }
  return ret;
}

static int request_local_object_lock(data_plane::ILocalTransaction &tx, const ObLockRequest &arg,
    const ObInnerSQLTransmitArg::InnerSQLOperationType operation_type)
{
  using Operation = ObInnerSQLTransmitArg;
  int ret = OB_SUCCESS;
  uint64_t intent_table = OB_INVALID_ID;
  ObSEArray<ObLockID, 4> objects;
  const auto add = [&](ObLockOBJType kind, uint64_t id) {
    ObLockID lock;
    int status = lock.set(kind, id);
    return status == OB_SUCCESS ? objects.push_back(lock) : status;
  };
  switch (operation_type) {
    case Operation::OPERATION_TYPE_LOCK_TABLE:
    case Operation::OPERATION_TYPE_UNLOCK_TABLE:
      ret = add(ObLockOBJType::OBJ_TYPE_TABLE, static_cast<const ObLockTableRequest &>(arg).table_id_);
      break;
    case Operation::OPERATION_TYPE_LOCK_TABLET:
    case Operation::OPERATION_TYPE_UNLOCK_TABLET:
    case Operation::OPERATION_TYPE_LOCK_ALONE_TABLET:
    case Operation::OPERATION_TYPE_UNLOCK_ALONE_TABLET: {
      const auto &tablet_request = static_cast<const ObLockTabletsRequest &>(arg);
      if (operation_type == Operation::OPERATION_TYPE_LOCK_TABLET
          || operation_type == Operation::OPERATION_TYPE_UNLOCK_TABLET) {
        intent_table = tablet_request.table_id_;
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < tablet_request.tablet_ids_.count(); ++i) {
        ret = add(ObLockOBJType::OBJ_TYPE_TABLET, tablet_request.tablet_ids_.at(i).id());
      }
      break;
    }
    case Operation::OPERATION_TYPE_LOCK_OBJ:
    case Operation::OPERATION_TYPE_UNLOCK_OBJ: {
      const auto &object = static_cast<const ObLockObjRequest &>(arg);
      ret = add(object.obj_type_, object.obj_id_);
      break;
    }
    case Operation::OPERATION_TYPE_LOCK_OBJS:
    case Operation::OPERATION_TYPE_UNLOCK_OBJS:
      ret = objects.assign(static_cast<const ObLockObjsRequest &>(arg).objs_);
      break;
    default:
      ret = OB_NOT_SUPPORTED;
  }
  if (ret == OB_SUCCESS) {
    auto *writable = tx.writable();
    ret = writable ? writable->lock_objects(objects, arg, intent_table) : OB_NOT_SUPPORTED;
  }
  return ret;
}

int ObInnerConnectionLockRuntime::request_lock_(const ObLockRequest &arg,
    const obcall::ObInnerSQLTransmitArg::InnerSQLOperationType operation_type,
    observer::ObInnerSQLConnection *conn)
{
  observer::ObReqTimeGuard req_timeinfo_guard;
  if (conn == nullptr || !conn->is_in_trans()) {
    return OB_ERR_UNEXPECTED;
  }
  auto &tx = conn->get_session().local_transaction();
  return tx ? request_local_object_lock(*tx, arg, operation_type) : OB_STATE_NOT_MATCH;
}

ObIInnerConnectionLockRuntime *inner_connection_lock_runtime_instance()
{
  static ObInnerConnectionLockRuntime runtime;
  return &runtime;
}

} // tablelock
} // transaction

namespace observer
{
transaction::tablelock::ObIInnerConnectionLockRuntime *
ObServer::inner_connection_lock_runtime()
{
  return transaction::tablelock::inner_connection_lock_runtime_instance();
}
} // namespace observer

} // oceanbase
