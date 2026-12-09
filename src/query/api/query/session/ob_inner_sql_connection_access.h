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

#ifndef OCEANBASE_QUERY_API_SESSION_OB_INNER_SQL_CONNECTION_ACCESS_H_
#define OCEANBASE_QUERY_API_SESSION_OB_INNER_SQL_CONNECTION_ACCESS_H_

#include <stdint.h>
#include "common/mysqlclient/ob_isql_connection.h"

namespace oceanbase
{
namespace common
{
class ObTabletID;
template <typename T> class ObIArray;
namespace sqlclient
{
class ObISQLConnection;
}
}
namespace sql
{
class ObSQLSessionInfo;
}
namespace data_plane { class ILocalTransaction; }
namespace transaction
{
enum class ObTxDataSourceType : int64_t;
struct ObRegisterMdsFlag;
namespace tablelock
{
class ObLockObjRequest;
}
}
namespace query
{

// Rejection boundary for legacy callers whose connection provider was retired.
class ObInnerSQLConnectionAccess
{
public:
  static int create_connection_with_external_session(
      sql::ObSQLSessionInfo *session,
      common::sqlclient::ObISQLConnectionGuard &connection)
  {
    if (session == nullptr) {
      return common::OB_INVALID_ARGUMENT;
    }
    connection.reset();
    return common::OB_NOT_SUPPORTED;
  }

  static int create_spi_connection_with_external_session(
      sql::ObSQLSessionInfo *session,
      common::sqlclient::ObISQLConnectionGuard &connection)
  {
    return create_connection_with_external_session(session, connection);
  }

  static int catalog_transaction(common::sqlclient::ObISQLConnection &,
      data_plane::ILocalTransaction *&transaction)
  {
    transaction = nullptr;
    return common::OB_NOT_SUPPORTED;
  }

  static int stage_write_schema(
      common::sqlclient::ObISQLConnection *connection,
      const common::ObIArray<common::ObTabletID> &tablets,
      int64_t version);

  static int stage_write_reservation(
      common::sqlclient::ObISQLConnection *connection,
      uint64_t owner,
      const common::ObIArray<common::ObTabletID> &tablets);
  static int stage_snapshot_hold(common::sqlclient::ObISQLConnection *connection,
                                 uint64_t id, bool retain);

  static int register_multi_data_source(
      common::sqlclient::ObISQLConnection *connection,
      transaction::ObTxDataSourceType,
      const char *,
      int64_t)
  {
    return connection == nullptr ? common::OB_INVALID_ARGUMENT : common::OB_NOT_SUPPORTED;
  }

  static int register_multi_data_source(
      common::sqlclient::ObISQLConnection *connection,
      transaction::ObTxDataSourceType type,
      const char *buffer,
      int64_t buffer_size,
      const transaction::ObRegisterMdsFlag &)
  {
    return register_multi_data_source(connection, type, buffer, buffer_size);
  }
};

} // namespace query
} // namespace oceanbase

#endif // OCEANBASE_QUERY_API_SESSION_OB_INNER_SQL_CONNECTION_ACCESS_H_
