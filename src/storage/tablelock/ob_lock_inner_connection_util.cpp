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

#include "storage/tablelock/ob_lock_inner_connection_util.h"

namespace oceanbase::transaction::tablelock
{
namespace
{
int unavailable(common::sqlclient::ObISQLConnection *conn)
{
  return conn == nullptr ? common::OB_INVALID_ARGUMENT : common::OB_NOT_SUPPORTED;
}
} // namespace

int ObInnerConnectionLockUtil::lock_table(
    uint64_t, ObTableLockMode, int64_t, common::sqlclient::ObISQLConnection *conn,
    ObTableLockOwnerID, ObTableLockPriority)
{
  return unavailable(conn);
}

int ObInnerConnectionLockUtil::lock_table(
    const ObLockTableRequest &, common::sqlclient::ObISQLConnection *conn)
{
  return unavailable(conn);
}

int ObInnerConnectionLockUtil::unlock_table(
    const ObUnLockTableRequest &request, common::sqlclient::ObISQLConnection *conn)
{
  return request.op_type_ == ObTableLockOpType::OUT_TRANS_UNLOCK
      ? unavailable(conn) : common::OB_INVALID_ARGUMENT;
}

int ObInnerConnectionLockUtil::lock_tablet(
    uint64_t, ObTabletID, ObTableLockMode, int64_t, common::sqlclient::ObISQLConnection *conn)
{
  return unavailable(conn);
}

int ObInnerConnectionLockUtil::lock_tablet(
    uint64_t, const ObIArray<ObTabletID> &, ObTableLockMode, int64_t,
    common::sqlclient::ObISQLConnection *conn)
{
  return unavailable(conn);
}

int ObInnerConnectionLockUtil::lock_tablet(
    const ObLockAloneTabletRequest &, common::sqlclient::ObISQLConnection *conn)
{
  return unavailable(conn);
}

int ObInnerConnectionLockUtil::unlock_tablet(
    const ObUnLockAloneTabletRequest &request, common::sqlclient::ObISQLConnection *conn)
{
  return request.op_type_ == ObTableLockOpType::OUT_TRANS_UNLOCK
      ? unavailable(conn) : common::OB_INVALID_ARGUMENT;
}

int ObInnerConnectionLockUtil::lock_schema(
    common::sqlclient::ObISQLConnection *conn, ObTableLockMode mode, int64_t timeout_us)
{
  if (conn == nullptr) {
    return common::OB_INVALID_ARGUMENT;
  }
  ObLockObjRequest arg;
  arg.obj_type_ = ObLockOBJType::OBJ_TYPE_RUNTIME;
  arg.obj_id_ = SCHEMA_LOCK_OBJECT_ID;
  arg.lock_mode_ = mode;
  arg.op_type_ = ObTableLockOpType::IN_TRANS_COMMON_LOCK;
  arg.timeout_us_ = timeout_us;
  return lock_obj(arg, conn);
}

int ObInnerConnectionLockUtil::lock_obj(
    const ObLockObjRequest &, common::sqlclient::ObISQLConnection *conn)
{
  return unavailable(conn);
}

int ObInnerConnectionLockUtil::unlock_obj(
    const ObUnLockObjRequest &request, common::sqlclient::ObISQLConnection *conn)
{
  return request.op_type_ == ObTableLockOpType::OUT_TRANS_UNLOCK
      ? unavailable(conn) : common::OB_INVALID_ARGUMENT;
}

int ObInnerConnectionLockUtil::lock_obj(
    const ObLockObjsRequest &, common::sqlclient::ObISQLConnection *conn)
{
  return unavailable(conn);
}

int ObInnerConnectionLockUtil::unlock_obj(
    const ObUnLockObjsRequest &request, common::sqlclient::ObISQLConnection *conn)
{
  return request.op_type_ == ObTableLockOpType::OUT_TRANS_UNLOCK
      ? unavailable(conn) : common::OB_INVALID_ARGUMENT;
}

int ObInnerConnectionLockUtil::execute_read_sql(
    common::sqlclient::ObISQLConnection *conn, const ObSqlString &, ObISQLClient::ReadResult &)
{
  return conn == nullptr ? common::OB_ERR_UNEXPECTED : common::OB_NOT_SUPPORTED;
}

} // namespace oceanbase::transaction::tablelock
